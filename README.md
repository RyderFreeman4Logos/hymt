[中文版](README.zh-cn.md)

# hymt

[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
![Model](https://img.shields.io/badge/model-Hy--MT3-orange)
![Platform](https://img.shields.io/badge/platform-Linux-lightgrey)

Rust CLI for Hy-MT3 translation with tokenizer-aware segmentation, per-segment cache reuse, pipe-safe token streaming, Markdown-aware document translation, batch translation, command-output translation, and hot-reloadable config.

`hymt` is designed for people who translate real terminal and Markdown workflows, not just one-off strings. It keeps progress on `stderr`, translation payloads on `stdout`, records history for ETA estimation, and can auto-file timing-divergence issues when the model behaves far outside historical expectations.

## Why hymt

- Translate positional text, stdin, or files with one command.
- Segment long inputs against the selected model's tokenizer.
- Opt in to application translation caches when you want segment and whole-output reuse.
- Stream tokens from every chunk in source order by default, which keeps `| less`, `| bat`, and `| tee` workflows responsive. Atomic JSON and CLI help/usage/options-like input remain fully buffered.
- Segment Markdown with structure-aware boundaries; see the mixed-language limitation below.
- Batch entire directory trees and preview cache status plus ETA before writing.
- Wrap arbitrary shell commands with `hymt exec`, or browse translated `man` and `info` pages.
- Recall previous outputs and inspect translation history with throughput statistics.
- Keep bilingual Markdown in sync with `hymt translate-doc`.
- Optional Telegram bot (`hymt telegram`) for private multi-owner claim and group Chinese↔English translation, including `.txt` and `.md` documents.

## Install

[Agent installation guide](skills/install-hymt/SKILL.md) for client setup, small local models, and automatic startup.

### Install

```bash
just install
```

The binary enables the `telegram` cargo feature by default. To build without Telegram Bot API dependencies:

```bash
just install-no-telegram
```

The documented and tested installation path is the Rust workspace on Linux x86_64.

## Configure the endpoint

On first use, `hymt` creates `~/.config/hymt/config.toml` for Hy-MT3 quality on `127.0.0.1:8401`. The supplied systemd unit binds to its configured Tailnet address. For a client using the shared cache, start with the [Hy-MT3 quality template](config.hy-mt3.example.toml). Merge the template fields into an existing config to retain its URL, credentials and other preferences.

```toml
[endpoint]
url = "http://100.78.159.38:8402/v1"
api_key = ""
model = "hy-mt3-7b-q6_k-90aa8361"
profile = "hy_mt3_7b"
# Choose the adapter from the server implementation, not its URL.
backend = "llama_cpp" # "llama_cpp" | "vllm" | "openai_compatible"

[backend]
# `llama-server -c` is the service-wide allocation. The quality unit reserves
# 8,192 tokens for each of its three slots.
total_context = 24576
parallel_slots = 3
# Optional: omit to derive total_context / parallel_slots. Set this explicitly
# when the backend guarantees a lower per-request limit.
per_request_context = 8192

[translation]
max_output_tokens = 4096
max_source_tokens_per_segment = 384
concurrency = 3
stream = true
config_version = 1
timeout = 600
max_retries = 100 # Additional network attempts; 0 disables retries.
# first_chunk_priority = false
# debug_chunk_timing = false
# Refuse planning when the final chat template cannot be tokenized locally.
# Otherwise hymt emits a warning and uses a conservative approximate budget.
strict_token_budget = false
# Except for verified local replay, refuse live work before segment-cache lookup
# or model invocation when the backend runtime is unverified or incompatible.
strict_backend_preflight = false
# For Chinese-family targets, preserve confidently target-language paragraphs.
language_detection = true
# Override detection and submit every non-code paragraph.
force_translate_all = false

[inference]
# The inference service owns sampler defaults. With no explicit override, hymt
# omits every sampler field from the JSON request.
# Profiles remain tokenizer/model metadata and service-deployment guidance.

[inference.override]
# A number is an explicit semantic value; "disabled" is mapped by the selected
# adapter to that backend's documented wire value.
# temperature = 0.7
# top_p = 0.6
# top_k = "disabled"
# repetition_penalty = 1.05
# min_p = 0.1
# repeat_last_n = 64 # llama.cpp only

[completeness]
max_retries = 2
# Buffered output retains marked original paragraphs after completion retries fail.
# Set false for strict failure instead. Runtime errors and atomic JSON remain strict.
warn_only = true

[timing]
divergence_threshold = 2.0
```

The config is hot-reloadable except for `[endpoint].profile`, which is pinned at startup (see [Model profile](#model-profile-endpointprofile)). Long-running workflows pick up other edits without restarting the process.

### Backend-specific sampling (`[endpoint].backend`)

Choose `backend` explicitly from the server implementation; hymt never infers it from the endpoint URL. The generated config selects `llama_cpp`. If the key is omitted, hymt uses conservative `openai_compatible` mode and sends no nonstandard sampling extension.

| Backend | Supported override fields | Backend-specific wire behavior |
|---|---|---|
| `llama_cpp` | `temperature`, `top_p`, `top_k`, `repetition_penalty`, `min_p`, `repeat_last_n` | `repetition_penalty` is sent as `repeat_penalty`; disabled `top_k` and `repeat_last_n` are sent as `0`. |
| `vllm` | `temperature`, `top_p`, `top_k`, `repetition_penalty`, `min_p` | `repetition_penalty` is sent as `repetition_penalty`; disabled `top_k` is sent as `-1`. `repeat_last_n` is rejected. |
| `openai_compatible` | `temperature`, `top_p` | Only common chat-completions fields are sent; every nonstandard explicit override is rejected rather than guessed. |

An omitted `[inference.override]` key is always `Setting::ServerDefault`, so it is absent from the JSON request and the service applies its own configured value. This is also true for every Hy-MT2 profile: profile sampling values are service-deployment guidance and are never automatically injected into a request payload. Set a numeric override only when the client must deliberately replace the service default; `"disabled"` and numeric values are semantic configuration states, and adapters choose documented wire values rather than converting `0` and `-1` indiscriminately. Explicit overrides are included in diagnostics and the inference/cache fingerprint. Legacy scalar sampler values directly under `[inference]` remain accepted as explicit overrides for one release and emit the startup migration warning; move them under `[inference.override]`. Validation errors name the semantic value and say when no backend wire representation exists. Streaming and non-streaming requests use the same adapter policy.

The supported extension names above are limited to the documented llama.cpp server controls and vLLM OpenAI-server sampling parameters: [llama.cpp server API](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md) and [vLLM OpenAI-compatible server](https://docs.vllm.ai/en/latest/serving/openai_compatible_server/). An old `[inference].backend` key is rejected; move it to `[endpoint].backend`.

### Runtime backend preflight and inspection

Translation paths preflight the configured backend before live planning or segment-cache lookup; an explicitly enabled, validated local complete-output replay can return first. llama.cpp uses `GET /props`; vLLM and other OpenAI-compatible services use `GET /v1/models` when available. The normalized runtime state includes service build/model identity, context and slot limits, sampler defaults, and only explicitly advertised capabilities. Missing fields remain unknown rather than being inferred.

When llama.cpp `/props` reports a single ASCII punctuation `eos_token` *and* the chat template contains a `<|...|>` control marker, hymt detects a contradiction: the template's marker is the real EOS, while the metadata token is false. It resolves the false token through `/tokenize` during preflight and sends llama.cpp-only `logit_bias` `{ "<token_id>": -100 }`, preventing the false stop without suppressing the actual chat-template EOS token (such as `<|eos|>`). A single-character EOS that the chat template itself uses is left untouched.

Run `hymt backend inspect` to print configured and service-resolved values side by side. It never prints API keys, endpoint credentials, or request headers. Warnings identify context/model/profile mismatches, unexpected service sampler state, and a llama.cpp/vLLM repeat-penalty wire-key mismatch.

Normal preflight is fail-open: it warns, marks the inference fingerprint/cache identity unverified, and plans with conservative context/output limits. Set `[translation].strict_backend_preflight = true` to refuse live work before segment-cache lookup or model invocation when identity cannot be verified or a material mismatch is found. Runtime state is TTL-cached for 60 seconds and refreshed when the endpoint/backend/profile changes; a changed service identity replaces the old resolved state and fingerprint.

## Model profile (`[endpoint].profile`)

Set `[endpoint].profile` to match the deployed model. The recognized values and their coverage are:

| Value | Coverage |
|---|---|
| `hy_mt2_1_8b` | Tested Hy-MT2 1.8B profile with a pinned upstream tokenizer source and service-deployment sampling guidance. |
| `hy_mt2_7b` | Tested Hy-MT2 7B profile with a pinned upstream tokenizer source and service-deployment sampling guidance. |
| `hy_mt3_7b` | Hy-MT3 7B profile with a pinned tokenizer and verified chat framing. |
| `hy_mt2_30b_a3b` | Tested Hy-MT2 30B-A3B profile with a pinned upstream tokenizer source and service-deployment sampling guidance. |
| `generic` (or omitted) | Unprofiled mode: no tested Hy-MT2 tokenizer or sampling guidance. |

The profile is read and **pinned at process startup**. Other config values remain hot-reloadable, but changing `[endpoint].profile` on disk is ignored by the running session; restart `hymt` to use a different profile. Segment-cache keys and translation-history records retain the canonical profile ID, so results are not shared between profiles.

### Named translation profiles

Add profiles to `~/.config/hymt/config.toml` once, then select one with `--profile NAME` on each run. Each profile has its own endpoint, backend and translation settings. Language and cache preferences come from the usual configuration. For a named HY-MT deployment, set its existing `endpoint.profile` and local endpoint under `profiles.NAME`.

```toml
[profiles.gb10.endpoint]
backend = "openai_compatible"
url = "http://100.105.4.92:18010/v1"
model = "nokeepai/Inkling-2-Mini-Unbound"

[profiles.gb10.backend]
per_request_context = 16384

[profiles.gb10.translation]
max_output_tokens = 4096

[profiles.sol.endpoint]
backend = "openai"
model = "gpt-6.2-sol" # Use gpt-6.2-astra in another profile if desired.

[profiles.sol.backend]
per_request_context = 32768

[profiles.sol.translation]
max_output_tokens = 8192
reasoning_reserve_tokens = 4096

[profiles.sol.inference]
reasoning_effort = "medium"
```

```bash
hymt --profile gb10 language resolve --json --file transcript.txt
hymt --profile gb10 --plan-json -l zh transcript.txt
hymt --profile gb10 -l zh --context 'Previous turn, for context only' --term 'Example=示例' transcript.txt
hymt --profile sol -l zh transcript.txt
```

- Local URLs take a loopback, private or Tailscale-range IP, an explicit port, and the `/v1` path. The official profile sends `OPENAI_API_KEY` to the fixed OpenAI HTTPS API. Named requests disable redirects and environment proxies. Selecting `sol` for translation uses the paid service. Both Sol and Astra use Chat Completions with `max_completion_tokens` and `reasoning_effort` (`low`, `medium`, or `high`). [OpenAI GPT-6.2 migration guide](https://developers.openai.com/api/docs/guides/latest-model#update-api-and-model-parameters)
- For Sol and Astra, `--no-cache` and protocol-completeness retries use explicit prompt-cache mode with no cache breakpoints. Normal Sol and Astra requests use the provider's implicit mode. Both profiles always send `store: false`. [OpenAI Chat Completions reference](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create)
- General profiles buffer each response, accept plain translation text and validate the API finish status. Context and glossary travel in separate data fields. `max_output_tokens` is the total completion cap. For OpenAI, `reasoning_reserve_tokens` (default half the cap) reduces the planner's estimate of available visible output. The provider controls the actual split. General profiles default to no additional source cap and estimate input from the UTF-8 byte count plus chat framing. `strict_token_budget = true` requires exact counts.
- `--plan-json` emits schema version 1 to stdout without network access. It includes the configured model, prompt schema, budgets, and hashes of the source, prompt options and ordered request plan. `runtime: null` means this offline invocation has no runtime evidence. `hymt --profile NAME backend inspect` queries model metadata explicitly. A named general profile's cache requires a matching model advertisement for live reuse and scopes entries to the profile, model, prompt and settings. Clear the application cache after an in-place model replacement under the same advertised ID.
- The GB10 URL and model ID were observed independently. The service manifest identified modelopt NVFP4. The example budgets are operator settings and the upstream tokenizer and deployed context capacity remain unverified. The implementation tests used offline and loopback fixtures. Live translation and quality measurements belong to [#253](https://github.com/RyderFreeman4Logos/hymt/issues/253).

### Telegram bot (`[telegram]`)

Default config includes a disabled Telegram section:

```toml
[telegram]
enabled = false
stream = true              # progressively edit one response for multi-segment text translations
accept_documents = true      # accept .txt/.md documents
max_document_size = 1048576  # bytes; default 1 MiB
bot_token = ""          # or set HYMT_TELEGRAM_BOT_TOKEN
claim_password = ""     # auto-generated on first `hymt telegram` if empty
owners = []             # private chat ids after claim
groups = []             # group chat ids when mode = "groups"
mode = "owners"         # "owners" | "groups"
```

1. Create a bot with [@BotFather](https://t.me/BotFather), set `bot_token` (or `HYMT_TELEGRAM_BOT_TOKEN`).
2. Set `enabled = true`.
3. Run `hymt telegram` (long-poll until SIGINT or SIGTERM). On first run, hymt generates a claim password, stores it in config, and prints it once. A systemd user service is `services/hymt-telegram.service`; `services/hymt-telegram-reload.path` restarts it when `~/.local/bin/hymt` is replaced. SIGTERM finishes the current update before the process exits.
4. In a private chat with the bot, send the claim password (or `/claim <password>`) to become an owner. Multiple owners are supported.
5. Authorized owners (and configured groups when `mode = "groups"`) get automatic Chinese↔English translation for text messages and UTF-8 `.txt`/`.md` documents. Documents over `max_document_size` or non-text documents are rejected; short translations are replied inline and longer translations are returned as a document with the original extension.
6. Set `accept_documents = false` to opt out of document handling.
7. Regenerate the claim password with `hymt telegram --regenerate-claim-password` (prints the new value once).

Secrets (`bot_token`, `claim_password`) are not re-printed on every run.

## Quick start

### Translate text, stdin, or a file

```bash
hymt "Hello world" -l zh
printf 'Release notes go here.\n' | hymt -l ja
hymt CHANGELOG.md -l fr -o CHANGELOG.fr.md
```

File output from text, stdin, file, `batch`, and `translate-doc` uses an exclusively created temporary in the destination directory, writes and flushes all bytes, closes it, then renames it into place. Failed or cancelled writes preserve the previous file and its hard-link aliases; successful replacement leaves old aliases unchanged. Valid leaf symlinks to regular files and directory symlinks remain links. Dangling links, nonregular targets, and permission errors are rejected. Existing ordinary permission bits are retained; new files follow the process umask. ACLs, extended attributes, ownership, special mode bits, power-loss durability, and concurrent path replacement are outside this guarantee. Validated cache/history written before an output error is not rolled back.

### Target language codes

All prompt construction, validation, detection, output filenames, CLI estimates, and Telegram routing use one canonical registry. Supported canonical codes are:

`zh`, `zh-Hant`, `en`, `fr`, `pt`, `es`, `ja`, `tr`, `ru`, `ar`, `ko`, `th`, `it`, `de`, `vi`, `ms`, `id`, `tl`, `hi`, `pl`, `cs`, `nl`, `km`, `my`, `fa`, `gu`, `ur`, `te`, `mr`, `he`, `bn`, `ta`, `uk`, `bo`, `kk`, `mn`, `ug`, and `yue`.

Codes are case-insensitive and normalize `_` to `-`: `zh-CN`/`zh_CN` resolve to `zh`, while `zh-TW`/`zh_Hant` resolve to `zh-Hant`. `zh`, `zh-Hant`, and `yue` share Chinese-family CJK handling; Hy-MT2 and Generic accept the original 38 targets. Hy-MT3 7B adds the 64 languages in Tencent’s model card. The upstream spelling `zh-TR` resolves to the internal `zh-Hant` code and `zh-hant` filename suffix.

### Resolve target languages offline

```bash
printf '%s\n' 'Episode transcript' | hymt language resolve --json
hymt language resolve --json --file episode.txt
hymt language resolve --json -l zh_TW 'Episode transcript'
hymt language list --json
```

Use `resolve` once on a complete transcript to choose a target for all its turns. It reads UTF-8 from `--file`, positional words joined by spaces, or stdin when neither is supplied. Pass `--` before positional text that starts with a hyphen. Both commands read the usual config at startup and run without a backend, credentials, or a tokenizer.

Successful responses contain `schema_version: 1` and the active `profile` ID. `list` returns `languages` in registry order. `resolve` returns the configured `primary` and `secondary` strings plus the selected `target`. Each language entry has a canonical `code`, a `file_suffix` without a leading dot, and an English `display_name`. Use `target.code` as the value of `-l` on subsequent translation calls.

The `reason` is `explicit` for a valid `-l` override, `cjk_secondary` when estimated Chinese prose exceeds 60% for a Chinese-family primary, or `default_primary` otherwise. With the default `zh` and `en`, English input selects Chinese and predominantly Chinese input selects English. Automatic results set `uncertain` for empty or sparse samples, a Chinese character ratio strictly between zero and one after paragraph filtering, or a primary outside the Chinese family. The detector counts Han characters in visible prose. Kana, Hangul and a few distinctive Japanese spellings flag a paragraph for translation. A single letter between paired quotation marks can appear in Chinese prose. For ambiguous shared Han text, use `-l zh --force-translate-all`.

Consumers should check for `schema_version: 1` and tolerate added fields within that version. On a command error, stdout contains one JSON object with `schema_version` and `error` (`code` and `message`). The exit status is nonzero and stderr carries the diagnostic. Stable codes are `invalid_arguments`, `invalid_utf8`, `input_read_failed`, `config_error`, and `unsupported_language`.

### Keep streaming friendly

Streaming is enabled by default. That means you can keep normal shell pipes:

```bash
hymt article.md -l zh | less
hymt notes.txt -l ja | bat -l markdown
hymt report.md -l zh | tee report.zh.preview.md
```

Use `--no-stream` if you need a fully buffered response. Ordinary stdout streams each chunk in source order, including through `tee`; later chunks wait for earlier chunks. Atomic JSON, CLI help and source framing that requires buffered assembly remain buffered. All output modes, including Telegram documents and `--output`, send the same SSE inference requests, so identical source bytes and options can share the server cache.

Force concurrency for one run with `--concurrency N` (overrides `[translation].concurrency`). Use `--debug-chunk-timing` (or `HYMT_DEBUG_CHUNK_TIMING=1`) to print per-chunk queue/request/first-token/complete timings on stderr while diagnosing multi-segment stalls.

### Mixed-language document planning

For Chinese-family targets (`zh`, `zh-Hant`, and `yue`), hymt plans a document paragraph by paragraph before it segments requests. With the default `[translation].language_detection = true`, a paragraph is preserved when its estimated Chinese ratio exceeds 60% across at least four visible non-whitespace characters and it passes the short-code check. Markdown link labels contribute to the estimate. Destinations, embedded image payloads and inline code are excluded. Reconstruction preserves the original UTF-8 bytes of skipped paragraphs. Token estimation still uses the original input.

Markdown headings, list items, blockquotes, and table rows use the same paragraph rule. Fenced code blocks and leading YAML frontmatter are always preserved. Very short, code-like, or otherwise ambiguous snippets are translated rather than classified as already-target-language. `--plan` for text, stdin, and file input prints each paragraph's detection metadata, including `is_target_language` and `should_translate`.

Global `--plan` supports text, stdin, file input, and `batch`; other subcommands, including `translate-doc`, reject it before config, backend, or output access. Supported planners may read backend metadata and compatible cache/history data, but do not translate or publish outputs.

Use either a one-run override or configuration to translate every non-code paragraph:

```bash
hymt --force-translate-all -l zh "English text\n\n已有中文段落"
hymt --no-language-detection -l zh article.md
```

```toml
[translation]
language_detection = true      # default: use CJK detection for Chinese-family targets
force_translate_all = false    # default: false; set true to translate all non-code paragraphs
```

`--force-translate-all`, `--no-language-detection`, `force_translate_all = true`, and `language_detection = false` all select the translate-all policy. An explicit `-l/--lang` chooses the target but does **not** disable preservation. Detection is intentionally CJK-only: for non-Chinese targets, hymt translates all non-code paragraphs rather than claiming general multilingual detection.

## Smart segmentation and cache reuse

To enable forward reuse and local reverse translation memory, merge these keys into your config.

```toml
[cache]
enabled = true
reverse = true
```

Both options default to off. With `reverse`, HYMT saves the exact input and completed output of default-template translations as **plaintext** in the local history database. It assumes the other member of your configured primary/secondary language pair is the source. A unique exact match in the opposite direction returns the original before backend preflight, even after changing models. Full outputs and aligned, contiguous complete paragraphs qualify. Preserve the translated separators. Edits, ambiguous originals, partial sentences and incomplete jobs cannot establish a reverse match. Historical hashes alone cannot recover originals. Use `-o original.md` to avoid the terminal's extra newline. Telegram memory is separate from local commands and scoped to bot, chat and sender. `hymt history --clear` removes this memory along with history. Turning off caching preserves existing data.

| This translation only | CLI | Telegram |
| --- | --- | --- |
| Skip cache reads and writes, retain ordinary history | `hymt --no-cache input.md` | `/nocache` |
| Generate again and replace eligible entries on success | `hymt --refresh-cache input.md` | `/refreshcache` |
| Refresh the application caches, allow service hits | `hymt --refresh-app-cache input.md` | — |

Use a Telegram command before text, as the document caption, or as a reply to your own original message. Send the next request normally. A bot started with `--no-cache` always bypasses caching. The three CLI overrides are mutually exclusive. Full refresh requires an updated HYMT inference cache service (`just install-inference-cache`) or a direct model endpoint. A third-party proxy may ignore cache headers. Refresh can produce identical text. It never erases prior translation pairs or opts you into storing originals.

The flags apply to text, files, batch, man/info, exec and Telegram. Both refresh flags enable eligible application cache writes for that run even when `enabled = false`. Protocol-completeness retries bypass service caching without changing sibling requests. Network retries preserve the original request and cache headers. `hymt exec precache` explicitly populates application caches even with the default setting and rejects cache overrides.

With `[cache].enabled = true`, eligible completed runs also retain a bounded proof alongside the task output. Matching source, target, current rendered prompts and adapter request bytes, tokenizer, ordered ownership plan, limits and transport policy can replay locally before remote preflight, including strict preflight, when the service is unreachable. Historical runtime evidence stays inside replay validation and never authorizes new requests or cold timing samples. Missing, legacy, corrupt or changed evidence falls through to normal live behavior without emitting a tentative prefix. Complete runs with Verified identity qualify when every segment succeeds with its original logical prompt. Successful network retries resend the identical request and may populate proofs; protocol-completeness retries use a revised prompt and do not. Degraded results and legacy segment-cache hits do not populate proofs. Network retries and offline replays never calibrate cold timing. Stream and buffered request contracts remain separate. `hymt history --clear` deletes these proofs with their tasks. Replay checks request and transport evidence, without judging model text or attesting to the current backend.


`hymt` plans each translation against the selected model tokenizer and the selected prompt template. When application caching is enabled, translated segments are keyed by:

- segment content hash
- target language
- template type
- template options
- `profile_id` (canonical profile ID)
- verified inference fingerprint

The fingerprint includes the configured endpoint, backend and model, profile model/tokenizer sources, explicit sampling settings, and observed runtime metadata when available. Segment-cache reuse requires caching to be enabled and the inference identity to be verified; translation can continue without segment caching when identity is unverified. The fingerprint cannot attest to model bytes or quantization absent from observed metadata. After an invisible in-place model replacement, run `hymt history --clear` to remove segment entries and task history before reuse. `config_version` is recorded in task history, not the segment-cache key.

That enables:

- fast retries after interrupted runs
- near-instant rewrites when only a few paragraphs changed
- cache reuse across normal translation, batch translation, doc translation, and translated manual pages

Progress is always reported on `stderr` in the same format:

```text
[done/total] XX.XX% | elapsed Xm Ys | eta Xm Ys | NN.NN tok/s
```

## Translate Markdown docs

`translate-doc` is the workflow-oriented command for bilingual Markdown trees.

```bash
hymt translate-doc README.md
hymt translate-doc README.md -l ja
hymt translate-doc README.md -l zh --output README.zh-cn.md
hymt translate-doc docs/ --recursive
```

Behavior:

- Default target is `zh`, and Markdown outputs normalize to `.zh-cn.md`.
- Directory mode translates Markdown files and preserves relative paths when `--output-dir` is used.
- The harness preserves complete ordered source coverage, source-owned literal sections, request budgets and reply routing. Completed model text is published unchanged, including empty strings, changed Markdown, omitted URLs/placeholders or non-JSON text for JSON input. Translation omissions and semantic mistakes belong to the model; they do not trigger retries or original-source replacement. Cache hits replay stored text without content judging.
- Ordinary inline Markdown paragraphs use one complete request when source planning and the final request budget permit it. Long paragraphs with only italics can travel in whole-sentence chunks when every request fits and the emphasis spans stay intact. The model controls formatting in these chunks. Other split Markdown keeps its literal sections. For default Hy-MT3 7B translation into Simplified Chinese with exact token counts, isolated short italic text can use nearby sentence context within the request budget. The assembler preserves segment order and leaves model output unchanged.
- Transient connection failures, timeouts, HTTP 408/429/500/502/503/504, and interrupted response bodies retry up to `[translation].max_retries` (default `100` additional attempts; `0` still sends the initial request). One budget covers connection and body failures per request, with backoff of 0.5, 1, 2, 4, then at most 8 seconds. `translation.timeout` applies to each inference attempt. Required backend metadata/tokenization requests also retry, with a 3-second timeout per attempt; optional diagnostics remain single-attempt. Buffered output discards interrupted drafts and retries the same complete source chunk. On each chunk's initial progressive attempt, Optimistic streaming retries body interruptions only before any content token; after content arrives, an interruption fails without replaying that draft, even if an earlier chunk still delays its publication. Authentication/configuration errors and complete malformed JSON fail promptly. Exhaustion returns a segment-context error and never saves a partial chunk as a successful translation. Cancellation stops retrying. A 50-second outage can recover within the budget, but no finite budget guarantees recovery from a longer outage.
- Protocol truncation (`length`) and missing stream termination retry up to `[completeness].max_retries`. For buffered output, exhaustion with `warn_only=true` retains the complete original paragraph with a visible notice; strict mode and atomic JSON input return errors. Optimistic streaming fails if the initial progressive attempt is incomplete after any content token, preserving any visible prefix without reporting success. If that initial attempt is incomplete without content, completeness retries remain fully buffered: unpublished drafts may recover under the configured retry budgets, and only a completed replacement is published once. Exhausted retries still fail in Optimistic mode. Retained results never populate successful caches, offline replay proofs or cold timing samples. Explicit library Paragraph mode retains failed source paragraphs before publication and appends its notice after the body; fully buffered output keeps the notice before the body. Exhausted network retries and permanent runtime/authentication/configuration/cancellation failures remain errors. A completed empty string is distinct from a missing response.
- Source segments are bounded by the expansion/context budget and `[translation].max_source_tokens_per_segment` (default `384`, `0` disables). The conservative default avoids 7B models ending a long translation before their requested output limit; raise it only after validating complete output on the deployed endpoint. For a pinned profile with its tokenizer available, the planner renders and counts the complete chat request (role framing, prompt/context, assistant marker, and the completeness-retry reservation) before reserving output tokens. `--plan` reports the counting source, profile/tokenizer/template identity, per-slot capacity, input/output breakdown, and any segment revisions.
- If the active profile/template or tokenizer is unavailable, hymt prints an explicit stderr warning and applies a conservative `2x` input estimate plus a `64`-token chat-framing allowance. Set `[translation].strict_token_budget = true` to reject that approximate path instead; configure `[endpoint].profile` to match the service. Hy-MT3 downloads its tokenizer automatically.
- Fenced code is preserved as source. When the planner excludes an oversized protected Markdown block, including a table, it warns and preserves the source bytes instead of splitting them for the model; surrounding prose can still translate. Atomic JSON that exceeds its budget is rejected before any translation request.

## Batch translate directory trees

Use `batch` for `.md` and `.txt` files. Add `--dry-run` to preview without writing; otherwise it previews and writes the selected outputs:

```bash
hymt batch docs -l zh --dry-run
hymt batch docs -l zh --yes
hymt batch docs -l zh --output-dir translated-docs
```

Batch preview reports:

- selected vs skipped files
- per-file cache status: `full`, `partial`, or `none`
- cached segment counts
- per-file ETA
- total ETA

## Translate command output and manuals

### Wrap terminal commands

```bash
hymt exec -- cargo test
hymt exec -- git status
hymt exec precache
```

`hymt exec` preserves the original command output while adding translated output afterward. It is useful for unfamiliar CLIs, build failures, and long help text.

### Read translated `man` and `info`

```bash
hymt man git-rebase
hymt man --original git-rebase
hymt info coreutils
hymt info bash
```

## Recall, history, and ETA estimation

Translation history is stored in SQLite at `~/.local/share/hymt/history.db`.

Useful commands:

```bash
hymt history
hymt history stats
hymt recall
hymt estimate 10000 -l zh
```

History powers:

- recent-output recall
- throughput statistics
- median / percentile ETA estimation
- progress bars that reflect observed token throughput

## Telegram bot

```bash
# after configuring [telegram] and enabling it
hymt telegram
hymt telegram --regenerate-claim-password
```

See the `[telegram]` config section above for claim ownership and group mode.

## Timing divergence auto-issue filing

After an interactive translation, `hymt` compares actual runtime with historical estimates. When the run diverges beyond `[timing].divergence_threshold`, it can prompt to file a GitHub issue containing:

- token counts
- segment counts
- throughput stats
- config version
- model metadata

That makes it easier to track regressions in server settings, concurrency, or prompt behavior.

## Hy-MT3 7B deployment

These [systemd user units](services/) use Xylolabs’ unmodified Tencent Hy-MT3 7B weights, Apache-2.0. The default deployment is Q6_K with three 8,192-token slots, a logical batch of 2048 and a physical batch of 128.

| Unit | GGUF | KV cache | Total context | Slots | Per slot |
|---|---|---|---:|---:|---:|
| `hy-mt3-quality.service` | Q6_K | q8_0 | 24,576 | 3 | 8,192 |
| `hy-mt3-balanced.service` | Q5_K_M | q8_0 | 16,384 | 2 | 8,192 |
| `hy-mt3-throughput.service` | Q4_K_M | q4_0 | 32,768 | 4 | 8,192 |

The units pin [llama.cpp v1.1.0](https://github.com/ggml-org/llama.cpp/tree/074f1f3f730c1d17f34645d62c1859c74bedbdd8). Build CUDA for the target driver and GPU, and provision the versioned executable and libraries at the paths in the units. Verify `llama-server --version` and `--help` against that build. The 8 GiB capacity depends on actual CUDA buffers and other GPU users. Sample NVML and inspect server logs for full GPU offload, per-slot context, cancellation recovery and OOM under concurrent near-limit workloads.

The Hy-MT3 units set `LLAMA_ARG_CACHE_RAM=0` to disable the separate host-RAM prompt cache. Active per-slot KV stays on the GPU. The shared SQLite inference cache is managed by its own service.

Download from [Xylolabs revision `5e67887f`](https://huggingface.co/Xylolabs/Hy-MT3-7B-GGUF/tree/5e67887fe9732e6fd47f90101b5631482b3f2c91). Verify the entire file with `sha256sum` before placing it at the pinned model path in its unit.

| Filename | SHA-256 |
|---|---|
| `Hy-MT3-7B-Q6_K.gguf` | `90aa836140f0bacf326f6d6f2ff768ea1fac395330f43dff7f2f20083c87d530` |
| `Hy-MT3-7B-Q5_K_M.gguf` | `7e484d81df7837bc8b3a5f8422b300b94b11d28d0d6820253390a2f4adbe7449` |
| `Hy-MT3-7B-Q4_K_M.gguf` | `67d31e8e4de2eb89a30af8515ee38be4ddf3b9db56d12f809bd85e1637ee68b8` |

`just install-hy-mt3-services` stages the unit files and reloads systemd. All model services conflict with one another, including the Hy-MT2 units below. Start `hy-mt3-quality.service` and enable it once healthy. Disable the previous model's boot unit after switching. Where a cached-entry socket owns port 8401, bind Hy-MT3 to a loopback origin such as `127.0.0.1:8404` with a systemd drop-in, and point the cache at that origin. Use the model's own listener for uncached measurements.

Use the [client TOML template](config.hy-mt3.example.toml) with the [quality service unit](services/hy-mt3-quality.service). The server defaults to temperature `0.7`, top-k `20`, top-p `0.6`, and repetition penalty `1.05`. It uses an output budget of `4096` tokens when the request leaves it unset. Remove duplicate client sampler settings to inherit the server defaults. [Tencent's Hy-MT3 7B recommendations](https://huggingface.co/tencent/Hy-MT3-7B#inference-and-deployment)

Use the alias, total context, slots and concurrency from the chosen unit for either alternative. The service owns sampler defaults unless `[inference.override]` is present. The profile caps requests at 8,192 context and 4,096 output tokens. CLI and Telegram automatically fetch the tokenizer from [Tencent revision `769b1a2c`](https://huggingface.co/tencent/Hy-MT3-7B/tree/769b1a2c00af445807aa1b623a43f21549b9feae) when the Hy-MT3 tokenizer is missing. `hymt tokenizer download` can prefetch it. Exact budgeting requires the pinned tokenizer bytes and matching llama.cpp metadata for the advertised alias, GGUF basename, supported build `b1-074f1f3`, chat template and EOS. `strict_token_budget = true` rejects a plan when exact evidence is missing.

Tencent's generation configuration lists `<|eos|>` (127960) and `<|extra_5|>` (127967) as stop tokens. The supplied units set `--override-kv tokenizer.ggml.eot_token_id=int:127967` at load time so llama.cpp recognizes both. Verify that forcing each token separately stops after one token. The GGUF files retain their published checksums. [Pinned generation configuration](https://huggingface.co/tencent/Hy-MT3-7B/blob/769b1a2c00af445807aa1b623a43f21549b9feae/generation_config.json)

Keep the scoped alias and versioned model path tied to the verified file. They identify the expected artifact, and the server's metadata cannot detect a same-path, same-alias byte replacement. Rotate the service identity or explicitly invalidate the relevant caches before any such replacement. The legacy exec whole-output cache is bypassed for Hy-MT3 because those rows have no model identity.

At cutover, restart the cache with a database dedicated to the new model alias. Keep the previous cache database and its guard file with the previous origin and configuration for rollback. Restart long-lived clients such as the Telegram process after changing the startup-pinned profile. To roll back, restore the previous model unit, client configuration and cache origin/database. Use the [benchmark harness](benchmarks/README.md) to retain raw validation and comparison evidence.

## Legacy Hy-MT2 over Tailscale

This repo includes two mutually exclusive sample systemd user services under [`services/`](services). `-c` is the service-wide context pool; `--parallel` divides it across concurrent requests:

| Service | Model quantization | KV cache | Total context | Parallel slots | Approx. context per slot |
|---|---|---|---:|---:|---:|
| `hy-mt2-quality.service` | Q6_K | Q8 (`q8_0`) | 24,576 | 3 | 8,192 |
| `hy-mt2-throughput.service` | Q4_K_M | Q4 (`q4_0`) | 65,536 | 8 | 8,192 |

Both bind only to `100.78.159.38:8401` on Tailscale, not `0.0.0.0`. They use CUDA `llama-server`; both units use the persistent local build at `/home/obj/.local/share/llama-cpp-cuda/llama-server` and its matching library directory. Those absolute executable and model paths are host-specific, but a replacement backend must support the shown `llama-server` context, parallel-slot, and KV-cache flags.

Both service profiles explicitly set `--temp 0.7`, `--top-k 20`, `--top-p 0.6`, and `--repeat-penalty 1.05`, the Hy-MT2 deployment recommendation. They also explicitly set `--min-p 0` (disable this llama.cpp-only extension) and `--repeat-last-n 64` (a deliberate llama.cpp compatibility choice for the 1.05 repeat penalty, not an upstream Hy-MT2 recommendation). The units therefore do not inherit an accidental sampler profile from the installed llama.cpp version. hymt omits sampling fields unless `[inference.override]` explicitly replaces a value, so changing a service default changes default translations. Ordinary translation preflights llama.cpp with `GET /props` and prints relevant warnings; `hymt backend inspect` shows normalized configured and resolved sampler fields. An unavailable or older `/props` leaves identity unverified and conservative planning continues unless strict backend preflight is enabled.

### Optional shared inference cache

The separate plaintext cache stores complete raw inference responses, including usage, across clients and API/VK credentials. Its identity uses observed upstream model, build, defaults, template, and context metadata; it probes the upstream before lookup. During a classified transport outage or HTTP 502/503/504, exact populated requests can reuse the last verified same-origin active identity and epoch from the existing SQLite store. It does not replace hymt's transport handling or segment cache.

Restrict direct cache access to trusted Tailnet callers, or place it behind the existing authenticating gateway. API/VK credentials do not partition cache hits.

`just install-inference-cache` copies the script and user unit to stable paths, reloads systemd, enables the cache for future logins, and starts it. Running the installer again restarts an active cache with the installed code. The supplied unit is host-specific: it listens on Tailscale `100.78.159.38:8402` and forwards to the model at `100.78.159.38:8401`.

Ordinary compatible clients using the shared route cache automatically, without a hymt opt-in header. For hymt, set `[endpoint].url = "http://100.78.159.38:8402/v1"`, keep `backend = "llama_cpp"`, and set `[endpoint].model` to an ID or alias advertised by the upstream `/v1/models`. Browser clients should use the existing authenticating gateway. Application caches default to off.

Run `python3 "$HOME/.local/share/hymt/inference-cache.py" clear --database "$active_database"` using the active unit's database path after replacing model bytes without changing the observed metadata; clear invalidates persisted entries and in-flight admission. Clear also removes retained planning evidence. When the cache HTTP service remains reachable, it can return exact populated JSON/SSE responses while the model backend is unavailable, including after a cache-service restart. Retained `/props` and `/v1/models` carry `X-Hymt-Planning: historical` and `X-Hymt-Observed-At`; the CLI uses those historical planning limits without claiming fresh verification. One bounded exact tokenization response preserves false-EOS request bias. Strict preflight continues to require live verification. Misses and explicit bypass still need the backend. Authentication rejection, malformed metadata, TLS verification errors, and local capacity/database failures never authorize replay. Origin/model changes invalidate old evidence. Each database has a private one-byte `.guard` file and permits one cache process. Interrupted identity probes or failed invalidation block historical replay until complete online recovery; keep the guard with its database. Explicit bypass remains transparent and does not observe cache identity. The cache remains independent of hymt's translation history; this does not make an unreachable cache service available offline.

## Architecture

- `crates/hymt-core`: hot-reloadable TOML configuration, prompt templates, CJK language utilities, and input coverage/transport checks.
- `crates/hymt-segment`: pinned Hy-MT tokenizer integration plus hierarchical and Markdown-aware segmentation.
- `crates/hymt-client`: asynchronous OpenAI-compatible HTTP client, retry handling, concurrency limiting, and SSE streaming.
- `crates/hymt-cache`: SQLite segment and exec caches, task history, recall, and ETA statistics.
- `crates/hymt-translate`: translation orchestration, transport completion retries, batch/document workflows, and translated docs.
- `crates/hymt-cli`: the Clap `hymt` binary, command dispatch, shell-facing behavior, and optional Telegram subcommand.

## Development

Install the repository hooks once, then run the local quality gate with:

```bash
just install-hooks
just pre-commit
```

After committing, run the complete local acceptance gate once on the clean HEAD:

```bash
just pre-push-gate head
```

The fast commit hook checks formatting and locked workspace Clippy. The full gate adds locked workspace tests/checks, the inference cache's Python contract tests, the CLI check and tests without Telegram, every tracked shell script's syntax and ShellCheck checks, the systemd units' static validation, and every tracked TOML file's parsing. All diagnostics remain visible; only a missing canonical persistent executable for a listed model service unit is allowed on unprovisioned hosts.

Then obtain an independent whole `main...HEAD` native review with PASS and zero actionable findings. Set `HYMT_LOCAL_GATE_RECEIPT` to the gate's printed private receipt path and `HYMT_NATIVE_REVIEW_RECEIPT` to the independent review receipt described in [native review receipt format](#native-review-receipt-format). Lefthook validates their exact HEAD/tree, range, and log/report contents against the actual outgoing feature-branch update; pushing does not rerun unchanged checks. Source changes require fresh receipts. Artifacts use the private SSD task root `/mnt/ssd/mirror-rootfs/home/obj/tmp/hymt-stop-ai-20261012`; there is no hosted GitHub Actions workflow.

After the pull request is merged, `just sync-main` fast-forwards the local `main` to the fetched `origin/main` and installs that exact revision at `~/.local/bin/hymt`. It requires a clean checkout. A rebuild needs the managed `target` link and private `~/tmp` staging directory on the mounted SSD, plus a systemd user manager with the delegated cgroup v2 memory controller. The build verifies its memory limits before launching Cargo: reclaim and throttling above 768 MiB, with a 3 GiB hard cap. A scope, build, or revision-check failure leaves the previous executable in place. The command also repairs a stale installation when `main` is already up to date. The source installation commands above install the checkout explicitly selected by the user.

### Native review receipt format

The independent reviewer must perform the strongest available review of the entire `main...HEAD` range, confirm a clean checkout before and after, and write the actual report and receipt under the private SSD root above (directories `0700`, regular non-symlink files `0600`). The source author must not manufacture a PASS verdict or copy synthetic fixture evidence. Keep the checkout frozen at the reviewed HEAD through push. The gate producer writes the genuine gate receipt; it is not assembled from this example.

The following JSON is a schematic field layout, not a usable receipt. The native receipt has exactly these 13 fields, without extras or duplicates. Use actual `git symbolic-ref --short HEAD`, `git rev-parse HEAD`, `git rev-parse 'HEAD^{tree}'`, and `git merge-base main HEAD` values; `outgoing_oid` is the same HEAD. `report_sha256` is the SHA256 of the actual report bytes, for example from `sha256sum -- "$report"`. The `command` field is the exact metadata literal shown, not a receipt-generating command.

```json
{
  "version": 1,
  "status": "PASS",
  "branch": "<checked-out-feature-branch>",
  "head": "<actual-HEAD>",
  "tree": "<actual-HEAD-tree>",
  "base": "<actual-main-HEAD-merge-base>",
  "range": "main...HEAD",
  "outgoing_oid": "<same-actual-HEAD>",
  "clean_before": true,
  "clean_after": true,
  "command": "native review main...HEAD",
  "report": "<absolute-private-SSD-report-path>",
  "report_sha256": "<SHA256-of-that-actual-report>"
}
```

The actual report must have exactly one matching `HEAD`, `TREE`, `BASE`, and `RANGE` metadata row. Its first two and last two nonblank rows must be `VERDICT: PASS` and `ACTIONABLE_COUNT: 0`; every verdict/count row must agree. This schematic report is valid evidence only when replaced by the independent reviewer's real whole-range findings and actual Git identity:

```text
VERDICT: PASS
ACTIONABLE_COUNT: 0
HEAD: <actual-HEAD>
TREE: <actual-HEAD-tree>
BASE: <actual-main-HEAD-merge-base>
RANGE: main...HEAD
<independent whole-range review evidence>
VERDICT: PASS
ACTIONABLE_COUNT: 0
```

Replace the quoted path placeholders below with the real receipts. Push exactly one nondeletion update from the checked-out feature branch to the same remote branch name; this explicit refspec carries its current HEAD. Multiple updates, tags, deletes, protected branches, mismatched refs/OIDs, detached HEAD, dirty state, and stale or tampered receipts are rejected.

```bash
export HYMT_LOCAL_GATE_RECEIPT="<gate producer's actual printed receipt path>"
export HYMT_NATIVE_REVIEW_RECEIPT="<independent reviewer's actual receipt path>"
branch="$(git symbolic-ref --short HEAD)" &&
    git push origin "refs/heads/$branch:refs/heads/$branch"
```
