---
name: translate
description: "Use when translating text or files through hymt, estimating segment count/runtime, recalling previous outputs, or managing hymt config/tokenizer state."
---

# Translate

Use `hymt` when an agent should translate through the configured Hy-MT backend.

## Translate text

- Positional text: `hymt "Hello world" -l zh`
- File input: `hymt input.txt -l ja`
- Stdin pipeline: `cat article.txt | hymt -l fr`
- Force or disable streaming: `hymt input.txt -l ja --stream` / `hymt input.txt -l ja --no-stream`
- Override concurrency for one run (overrides `[translation].concurrency`): `hymt input.txt -l ja --concurrency 4`
- Log per-chunk queue/request/first-token/complete timings on stderr: `hymt input.txt -l ja --debug-chunk-timing` (or set `HYMT_DEBUG_CHUNK_TIMING=1` / `[translation].debug_chunk_timing = true`)
- Show progress indicators: `cat article.txt | hymt -l fr --progress`
- Skip interactive checks: `hymt input.txt -l ja --yes`
- If the source text matches a subcommand name, disambiguate with `--`: `hymt -l zh -- "config"`
- Global `--plan` supports text, stdin, file input, and `batch`. Other subcommands reject it before reading config, contacting the backend, or changing state. Supported planners may read backend metadata and compatible cache/history data but do not translate or publish outputs.
- Without an explicit `-l/--lang`, hymt routes between `[language].primary` (default `zh`) and `[language].secondary` (default `en`): mostly-primary input targets secondary, otherwise it targets primary.
- Mixed-language documents targeting `zh`, `zh-Hant`, or `yue` preserve only high-confidence CJK target-language paragraphs by default; code blocks and frontmatter are always preserved. Use `--force-translate-all` (or `[translation].force_translate_all = true`) to submit every non-code paragraph, or `--no-language-detection` / `[translation].language_detection = false` to disable detection for one run or configuration.

## Batch translate directories

- Preview a directory without writing files: `hymt batch ./docs -l zh --dry-run`
- Include subdirectories in the preview: `hymt batch ./docs -l zh --dry-run --recursive`
- Translate and write outputs: `hymt batch ./docs -l zh`
- Skip confirmation for automation: `hymt batch ./docs -l zh --yes`
- Write to a separate tree while preserving source-relative paths: `hymt batch ./docs -l zh --output-dir translated-docs`
- Batch mode scans the top-level directory by default; add `--recursive` to descend into subdirectories. An explicit root directory symlink is accepted; interior symlinks are not followed or selected. It selects `.txt` and `.md` files.
- Output names are `{stem}.{target}.{ext}` using the effective target; with default routing, English files write `README.zh-cn.md` and mostly-primary files write `README.en.md`.
- Batch target names accept only ASCII letters, digits, and hyphens; dots, path separators, and other characters are rejected.
- Files are planned by translatable segments; a file made entirely of preserved target-language paragraphs has no model segments but is still reconstructed to its normal output path. Mixed-language files preserve high-confidence Chinese-family target paragraphs and translate the remaining paragraphs.
- Batch planning progress is written to stderr before the preview, including scanned file count, per-file analysis, and selected/skipped totals.
- The preview lists every selected file with `full`, `partial`, or `none` segment-cache status, cached segment counts, per-file ETA, and total ETA.
- `--dry-run` (or global `--plan`) shows the plan and exits without writing any files.
- Batch progress and per-file translation progress are written to stderr in the standard `[done/total] XX.XX% | elapsed ... | eta ... | NN.NN tok/s` format.

## Translate Markdown docs

- Translate one Markdown file to Simplified Chinese: `hymt translate-doc README.md`
- Explicit output path: `hymt translate-doc README.md -l zh --output README.zh-cn.md`
- Translate to another language: `hymt translate-doc README.md -l ja`
- Translate a documentation tree: `hymt translate-doc docs/ --recursive`
- `translate-doc` only accepts Markdown input and normalizes effective `zh` outputs to `.zh-cn.md`.

## Translate configuration files

- `hymt translate-config settings.toml -l fr --field /server/message --field /pages/0/title --output settings.fr.toml` translates only the selected string values. Paths use exact JSON Pointer syntax with zero-based array indexes, `~0` for `~` and `~1` for `/`. The target defaults to `[language].primary`.
- `hymt translate-config settings.yaml -l zh --readable --output settings.zh.yaml` produces a reading copy with translated string keys and values. The source extension selects YAML (`.yaml` or `.yml`), TOML, or JSON. The serializer may regenerate formatting or omit comments. Colliding translations are disambiguated with source names. The flags `--readable` and `--field` are mutually exclusive.
- Readable YAML rejects explicit global type tags and integers outside its supported range before inference. JSON preserves exact numeric literals.
- Omit `--output` to emit the complete document to stdout. A valid document with no selected strings passes through byte-for-byte without a backend request. Structured translations must preserve recognized placeholders and URLs before publication. This command bypasses translation caches and rejects `--refresh-app-cache`.

## Template types

`--template` accepts:

- `default`
- `terminology`
- `style`
- `personalization`
- `delimiters`
- `structured`
- `context-aware`

Template-specific options:

- `--term src=tgt` (repeatable) for `terminology`
- `--style TEXT` for `style`
- `--instructions TEXT` for `personalization`
- `--format-type TEXT` for `structured`
- `--context TEXT` for `context-aware`

## Utility commands

- `hymt estimate <SOURCE_CHARS>`
- `hymt batch DIRECTORY [-l <lang>] [--recursive] [--dry-run] [--output-dir <dir>] [--yes]`
- `hymt history`
- `hymt history stats`
- `hymt history --clear`
- `hymt history recent [N]`
- `hymt recall [<position>]`
- `hymt translate-doc <FILE|DIR> [-l <lang>] [--recursive] [--output-dir <dir>]`
- `hymt config show`
- `hymt config path`
- `hymt config edit`
- `hymt language resolve --json [--file <PATH> | TEXT...] [-l <lang>]` — resolve one target offline for a whole input. Reads stdin when input is omitted. Check `schema_version` and use `target.code` for later translations.
- `hymt language list --json` — list canonical codes, file suffixes, and names for the active profile offline
- `hymt --profile NAME --plan-json -l <lang> <FILE|TEXT>` — inspect configured routing, prompt and plan hashes offline. Pass the same `--profile NAME` to language resolution and translation. An official profile requires explicit selection for paid translation.
- `hymt backend inspect` — query the selected service without printing credentials; compare configured and resolved backend state. For an OpenAI-compatible gateway, use `openai_compatible` with the exact advertised model ID. Check the resolved ID and `Verified` status before submitting work. Exit code zero alone does not confirm readiness. Model listings cannot attest to a llama.cpp build, template or tokenizer.
- `hymt tokenizer download [--force]`
- `hymt telegram` — long-poll CN↔EN Telegram bot until SIGINT or SIGTERM (default cargo feature; requires `[telegram].enabled = true` and a bot token). Text and documents use the same default-template translation path as the CLI; replies may be split or truncated at Telegram's message limit.
- `hymt telegram --regenerate-claim-password` — rotate claim password, print once, exit

### Telegram bot

- Config section `[telegram]`: `enabled` (default `false`), `bot_token` or env `HYMT_TELEGRAM_BOT_TOKEN`, `claim_password` (auto-generated once), `owners[]`, `groups[]`, `mode` (`owners`|`groups`).
- Private chat: send the claim password (or `/claim <password>`) to become an owner; multi-owner is supported.
- Authorized chats auto-translate Chinese↔English text with the CLI's default language routing; unauthorized chats get a short denial.
- `services/hymt-telegram.service` runs `hymt telegram`. `services/hymt-telegram-reload.path` restarts that service once when `~/.local/bin/hymt` is replaced. SIGTERM finishes the current update before exit.
- Build without Telegram deps: `just install-no-telegram` / `cargo install --path crates/hymt-cli --no-default-features`.

Related skills cover command/documentation translation:

- `hymt exec -- <command> [args...]`, `hymt exec install`, and `hymt exec precache` are documented in `skills/exec/SKILL.md`.
- `hymt man [--original] <page>` is documented in `skills/man/SKILL.md`.
- `hymt info [--original] <topic>` is documented in `skills/info/SKILL.md`.
- `hymt translate-doc ...` is documented in `skills/translate-doc/SKILL.md`.

## Behavior

- Translation output goes to stdout; progress and status go to stderr.
- Stdout translations of ordinary text end with a trailing newline. `translate-config` emits the complete reconstructed document.
- File output from text, stdin, file, `batch`, `translate-doc` and `translate-config` uses an exclusively created temporary in the destination directory, writes and flushes all bytes, closes it, then renames it into place. Failed or cancelled writes preserve the previous file and its hard-link aliases; successful replacement leaves old aliases unchanged. Valid leaf symlinks to regular files and directory symlinks remain links. Dangling links, nonregular targets, and permission errors are rejected. Existing ordinary permission bits are retained; new files follow the process umask. ACLs, extended attributes, ownership, special mode bits, power-loss durability, and concurrent path replacement are outside this guarantee. Validated cache/history written before an output error is not rolled back.
- With piped stdin, a single positional `.` is treated as a stdin placeholder so commands like `producer | hymt .` translate the pipe instead of the literal dot.
- Explicit `-l/--lang` disables default language routing and uses the requested target for prompts, cache/history keys, and output suffixes.
- Target-language paragraph preservation is CJK-only (`zh`, `zh-Hant`, `yue`): explicit `-l/--lang` selects the target but does not disable it. Detection uses visible prose and recognizes kana, Hangul and some Japanese Han spellings. Single quoted letters are allowed in Chinese prose. For ambiguous Han-only Japanese, use `-l zh --force-translate-all`. High-confidence target paragraphs are reconstructed byte-for-byte; non-Chinese targets translate every non-code paragraph. `--plan` reports each paragraph's detection metadata and translation decision.
- Fenced code blocks and leading YAML frontmatter are excluded from language detection and translation in every mode.
- Markdown source planning preserves ordered coverage and literal sections. Labels remain translatable; shortcut/collapsed references retain the original parser-resolved target. Budget-fitting ordinary inline paragraphs use complete requests. Long paragraphs with only italics can use budget-fitting whole-sentence chunks with unbroken emphasis spans. Other split Markdown keeps its literal sections. With the default template for Simplified Chinese on Hy-MT3 7B, short isolated italic text and literal inline-link labels in oversized top-level paragraphs can receive nearby sentence context when both initial and retry prompts fit. Isolated italics can also receive context inside a heading, quote or list item. Assembly keeps literal sections and reply order without repairing model-authored backticks, spaces or markup.
- Stdout defaults to `--stream`: every chunk publishes tokens in source order, including through `tee`. Future chunks wait for the current frontier. Atomic JSON, CLI help/usage/options-like input and existing source framing cases remain buffered. Uncached segment 0 starts first; its first token or completion releases remaining requests. `--output <path>`, `--no-stream`, and `--no-streaming` buffer output. All paths, including Telegram documents, use the same SSE inference payloads, so identical bytes/options/config can share server cache entries.
- `--concurrency N` overrides the client semaphore. `--concurrency 1` serializes provider work. Optimistic mode streams the current chunk while buffering future chunks; completed future chunks flush in order. Explicit library Paragraph mode publishes complete source paragraphs; Validated mode withholds the complete document.
- `--debug-chunk-timing` (also `translation.debug_chunk_timing` or `HYMT_DEBUG_CHUNK_TIMING=1`) prints per-segment `queue_enter` / `request_start` / `first_token` / `complete` / completeness-retry markers on stderr only.
- Fresh streaming cache entries wait for transport completion and assembly and bounded delivery. An open receiver and reserved terminal slot admit cache/history writes before `AllDone`. Closing after `AllDone` does not cancel success; store failures remain warnings, without rollback.
- Progress is written to stderr as `[done/total] XX.XX% | elapsed 2m47s | eta 1m23s | NN.NN tok/s`.
- Identical source segments, target language, template type, and template-specific options reuse cached segment translations only with the same profile and verified inference fingerprint while segment caching is enabled. An isolated span with sentence context uses its complete rendered prompt as its segment identity. The fingerprint includes configured endpoint/model/backend, profile model/tokenizer sources, explicit sampling and observed runtime metadata. It cannot attest to an invisible in-place model-byte replacement; `hymt history --clear` removes segment entries and task history before reuse.
- With `[cache].enabled = true`, matching completed task proofs can replay locally before live preflight, including strict preflight, while the service is unreachable. Proofs bind current rendered prompts, adapter request bytes, source/target, tokenizer, ordered plan, limits and policy; runtime evidence remains historical and isolated. Complete runs with Verified identity qualify when every segment succeeds with its original logical prompt. Successful network retries resend the identical request and may populate proofs; protocol-completeness retries use a revised prompt and do not. Degraded results and legacy segment hits do not populate proofs. Changed/corrupt/legacy proofs and explicit bypass use normal live behavior. Network retries and offline replays never calibrate cold timing. Streaming and buffered contracts match separately; `hymt history --clear` deletes proofs with tasks.
- Opt in to local plaintext reverse memory with `[cache].reverse = true` only for the configured language pair. Exact, unambiguous whole outputs or contiguous complete paragraphs can restore the original before preflight, even after a model change. Use `-o` to preserve exact file bytes. Telegram scopes memory to the bot, chat and sender. Clear it with `hymt history --clear`.
- For one fresh generation and cache replacement use `--refresh-cache` (updated HYMT proxy required), for one uncached translation use `--no-cache`. Telegram supports `/refreshcache` and `/nocache` before text, in document captions or in replies to your own messages.
- Application segment and whole-output caches default to off; this leaves service inference caching active. `--refresh-app-cache` skips application-cache reads and writes eligible current results even when `[cache].enabled = false`, without changing that default or bypassing service inference caching. Explicit `--no-cache` (alias `--disable-cache`) bypasses both application and service cache reads and writes and conflicts with refresh. Protocol-completeness retries bypass service caching on their own client clone without changing sibling requests; network retries retain identical payload and cache headers. The optional shared plaintext inference cache is a separate service: `just install-inference-cache` installs its script and user unit at stable paths, reloads systemd, enables and starts the service, and refreshes active code on repeated installation. The supplied unit listens at `100.78.159.38:8402`, forwards to `100.78.159.38:8401`, and shares complete raw responses across API/VK credentials. Restrict direct access to trusted Tailnet callers or place it behind the existing authenticating gateway; credentials do not partition hits. Ordinary compatible clients using this route cache automatically without a hymt opt-in header. Configure hymt with `[endpoint].url = "http://100.78.159.38:8402/v1"`, `backend = "llama_cpp"`, and `[endpoint].model` set to an actual upstream `/v1/models` ID or alias; the example config's empty model cannot produce cache hits. Direct port `8401` deliberately bypasses the shared cache; browser clients should use the existing authenticating gateway. The generic CLI endpoint default is unchanged. After replacing model bytes without changing observed upstream metadata, run `python3 "$HOME/.local/share/hymt/inference-cache.py" clear --database "$HOME/.local/state/hymt/inference-cache.sqlite3"`; this also invalidates in-flight admission. The service probes upstream identity first. If its HTTP endpoint remains reachable during a classified model-backend outage, exact populated JSON/SSE responses can replay using retained same-origin active identity/epoch and historical planning evidence, including one bounded exact false-EOS tokenization result. The CLI labels this planning historical; strict preflight still requires live verification. Misses and explicit bypass need the backend. Authentication rejection, malformed metadata, TLS verification errors, and local failures do not permit replay. Origin/model changes and clear invalidate old planning. Each database has a private one-byte `.guard` file and permits one cache process. Interrupted identity probes or failed invalidation block historical replay until complete online recovery; keep the guard with its database. Explicit bypass remains transparent and does not observe cache identity. This is separate from transport handling, history, and segment caching; it does not cover an unreachable cache service.
- `[translation].max_retries` defaults to `100` additional network attempts (`0` keeps only the initial request). Connection failures, timeouts, HTTP 408/429/500/502/503/504 and interrupted bodies share one budget per request, with 0.5/1/2/4/8-second capped backoff. `translation.timeout` applies per inference attempt; required preflight and false-EOS tokenization use 3 seconds per attempt. Optional diagnostics do not retry. Buffered modes discard interrupted drafts and retry the identical complete chunk. During each chunk's initial progressive attempt, Optimistic mode retries interrupted bodies only before any content token; once content arrives it fails instead of replaying, including drafts waiting behind earlier chunks. Permanent auth/configuration errors and complete malformed JSON fail promptly; exhausted network retries return a segment-context error without saving partial success. Cancellation stops retrying. This is separate from `[completeness].max_retries`.
- Model text is not judged: completed empty strings, changed Markdown, missing URLs/placeholders and non-JSON translated bodies are accepted unchanged. Model omissions and semantic mistakes belong to Hy-MT2. Valid API envelopes, response routing, terminal metadata, source coverage/order and final request budgets remain harness responsibilities. Buffered `length` and missing stream termination retry within `[completeness].max_retries`. Optimistic output fails if the initial progressive attempt is incomplete after any content token. If that attempt is incomplete without content, completeness retries remain fully buffered: unpublished drafts may recover under the configured retry budgets, and only a completed replacement is published once. Exhausted retries still fail in Optimistic mode. Exhausted network retries and permanent runtime/configuration/cancellation errors remain errors. Buffered protocol retry exhaustion follows the existing original-retention policy, while strict mode and atomic JSON input fail. Retained results never populate successful caches, replay proofs or cold timing samples.
- Source segments are bounded by the final request/context budget and by `[translation].max_source_tokens_per_segment` (default `384`, `0` disables). This conservative 7B-safe default prevents repeated retries of a segment that a deployed model ends early; raise it only after validating complete output. Profiled local-tokenizer plans include chat framing, prompt/context, assistant marker, completeness-retry reservation, and output reservation. When retries are enabled, planning reserves the exact retry prompt, including every distinct source URL in stable order; buffered and streaming retries use that same prompt. Fenced code is preserved as source. When the planner excludes an oversized protected Markdown block, including a table, it warns and preserves the source bytes instead of splitting them for the model; surrounding prose can still translate. Atomic JSON that exceeds its budget is rejected before any translation request.
- `translate-doc` buffers results; fresh segment-cache writes wait for transport completion and ordered assembly. Cached model text is returned without content validation. Completed empty strings are cacheable; missing response slots and incomplete attempts remain failures.
- Timing forecasts freeze before requests and require three cold observations with matching inference identity, prompt/config version and token counting units. They scale with pending model-visible source tokens. Each translation invocation uses one detached config snapshot for planning, requests, and history. Application-cache hits, shared-cache `HIT`/unknown provenance, legacy rows, transport retries, and completeness retries do not calibrate or trigger cold-generation divergence warnings. Explicit shared-cache `MISS`/`BYPASS` responses qualify only on the first transport attempt; ordinary history and recall remain available. Calibrated runs retain `[timing].divergence_threshold` (default `2.0`) warnings.
- Config lives at `~/.config/hymt/config.toml`; `[language].primary` and `[language].secondary` configure default routing, `[translation].max_source_tokens_per_segment` caps per-segment source size, and `[completeness]` configures transport completion retries and `warn_only`. `[telegram]` configures the optional bot (disabled until `enabled = true`).
- The tokenizer is cached at `~/.cache/hymt/tokenizer/<profile>/tokenizer.json`.
- CLI translation and Telegram fetch the pinned Hy-MT3 tokenizer automatically when missing. Use `hymt tokenizer download` to prefetch it or to fetch other profiles explicitly. Exact budgeting requires a known chat template and, for Hy-MT3, the pinned tokenizer digest and matching llama.cpp alias, GGUF basename, build `b1-074f1f3`, template and EOS. The permissive fallback warns and uses a `2x` input estimate with `64` framing tokens.
- Rendered translation prompts are versioned as `hy-mt2-prompts/v2`. This ID is recorded in inference fingerprints, task history, `--plan` token-budget diagnostics, and any benchmark metadata; increment it whenever model-visible prompt text changes so old cache entries and benchmark runs remain distinguishable.
- Set `[translation].strict_token_budget = true` to reject approximate planning (including generic/unprofiled endpoints or builds without the tokenizer feature).
