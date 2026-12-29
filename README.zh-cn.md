[中文版](README.zh-cn.md)

# hymt

[![许可证：Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
![模型](https://img.shields.io/badge/model-Hy--MT3-orange)
![平台](https://img.shields.io/badge/platform-Linux-lightgrey)

面向 Hy-MT3 的 Rust 命令行工具，支持按分词器分段、分段缓存复用、管道流式输出、Markdown 文档翻译、批量翻译、命令输出翻译和配置热重载。

`hymt` 是为那些需要处理真实终端界面及 Markdown 工作流程的翻译任务而设计的，而不仅仅是处理零散的文本字符串。它会将进度信息输出到 `stderr`，翻译内容则输出到 `stdout`，还会记录历史数据以帮助估算完成时间；当模型表现与历史预期相差较大时，它还能自动记录时间偏差问题。

## 为什么唱圣歌

- 使用一个命令即可翻译定位文本、标准输入内容或文件。
- 按选定模型的分词器切分长文本。
- 当您希望重用片段和完整输出时，请启用应用程序翻译缓存。
- 默认按原文顺序逐 token 输出每个 chunk，使 `| less`、`| bat` 和 `| tee` 工作流程及时显示进度。原子 JSON 和 CLI 帮助、用法、选项类输入仍完全缓冲。
- 使用具备结构感知边界的段落标记语法；请参见下文的混合语言限制。
- 批量处理整个目录树，并在写入前预览缓存状态及预计完成时间。
- 用……包裹任意的shell命令 `hymt exec`，或浏览译文 `man` 和 `info` 页面。
- 回顾之前的输出，并通过吞吐量统计查看翻译历史。
- 保持双语Markdown同步 `hymt translate-doc`.
- 可选的Telegram机器人（`hymt telegram`）用于私人多所有者索赔，以及中英互译，包括 `.txt` 和 `.md` 文件。

## 安装

[Agent 安装指南](skills/install-hymt/SKILL.md)涵盖客户端配置、小型本地模型和自动启动。

### 安装

```bash
just install
```

该二进制文件默认会启用`telegram` cargo功能。如需在不依赖Telegram Bot API的情况下构建：

```bash
just install-no-telegram
```

经过记录和测试的安装路径是Linux x86上的Rust工作区。_64.

## 配置端点

首次使用时，`hymt` 会生成 `~/.config/hymt/config.toml`，默认连接 `127.0.0.1:8401` 上的 Hy-MT3 质量服务。随附的 systemd 单元监听配置中的 Tailnet 地址。通过共享缓存访问时，可参考 [Hy-MT3 质量模式模板](config.hy-mt3.example.toml)。已有配置时请合并模板字段，保留原有地址、密钥和其他偏好。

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

除`[endpoint].profile`在启动时会被固定外，其他配置均可热加载（详见[模型配置](#model-profile-endpointprofile)）。长时间运行的工作流无需重启即可应用其他更改。

### 后端特定采样（`[endpoint].backend`)

请从服务器实现中明确选择`backend`；hymt绝不会从端点URL中推断它。生成的配置会选择`llama_cpp`。如果省略该键，hymt会采用保守的`openai_compatible`模式，并不发送任何非标准的采样扩展。

| 后端 | 支持的覆盖字段 | 后端特定的线路行为 |
|---|---|---|
| `llama_cpp` | `temperature`, `top_p`, `top_k`, `repetition_penalty`, `min_p`, `repeat_last_n` | 以 `repeat_penalty` 发送 `repetition_penalty`。禁用 `top_k` 或 `repeat_last_n` 时发送 `0`。 |
| `vllm` | `temperature`, `top_p`, `top_k`, `repetition_penalty`, `min_p` | 以 `repetition_penalty` 发送重复惩罚值。禁用 `top_k` 时发送 `-1`。拒绝 `repeat_last_n`。 |
| `openai_compatible` | `temperature`, `top_p` | 只发送通用聊天补全字段。拒绝非标准字段的显式覆盖值。 |

若省略了`[inference.override]`键，其值始终为`Setting::ServerDefault`，因此该键不会出现在JSON请求中，服务会使用自身配置的默认值。所有Hy-MT2配置文件也是如此：配置文件中的采样值仅作为服务部署的参考，绝不会自动被注入到请求数据中。只有当客户端需要刻意替换服务默认值时，才应设置数值型覆盖值；“disabled”和数值属于语义配置状态，适配器会选择文档中规定的值，而不会随意将`0`和`-1`进行转换。明确的覆盖值会被包含在诊断信息以及推理/缓存指纹中。直接位于`[inference]`下的旧版标量采样值在某个版本中仍可视为明确覆盖值，但会触发启动迁移警告；建议将其移至`[inference.override]`下。验证错误会指出相应的语义值，并说明何时不存在后端对应的数值表示形式。流式请求与非流式请求均遵循相同的适配器策略。

上述支持的扩展名仅限于文档中记载的llama.cpp服务器控制参数以及vLLM OpenAI服务器采样参数：[llama.cpp服务器API](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md)和[vLLM OpenAI兼容服务器](https://docs.vllm.ai/en/latest/serving/openai_compatible_server/)。旧的 `[inference].backend` 键会被拒绝，请改用 `[endpoint].backend`。

### 运行时后端预检与检查

在正式进行规划或查询分段缓存之前，翻译路径会先检查已配置的后端；如果明确启用了经过验证的本地完整输出回放功能，那么它会优先被使用。llama.cpp使用`GET /props`接口；而vLLM及其他兼容OpenAI的服务在可用时会使用`GET /v1/models`接口。标准化的运行时状态包括服务版本/模型标识、上下文及槽位限制、采样器默认设置，以及明确声明的功能特性。缺失的字段将保持未知状态，不会被自行推断。

当使用llama.cpp时 `/props` 报告一个ASCII标点符号 `eos_token` *和* 聊天模板中包含一个 `<|...|>` 控制标记方面，hymt检测到矛盾：模板中的标记才是真正的结束符号，而元数据标记则是错误的。它通过某种方式解决了这个错误的标记问题。 `/tokenize` 在预飞行阶段，并仅发送 llama.cpp 相关内容 `logit_bias` `{ "<token_id>": -100 }`从而防止错误停止，同时不会抑制真正的聊天模板EOS标记（例如 `<|eos|>`). 聊天模板本身使用的单字符EOS保持不变。

运行 `hymt backend inspect` 可以将配置值与服务解析后的值并列显示。该命令不会输出 API 密钥、端点凭证或请求头信息。警告信息会指出上下文/模型/配置文件不匹配、服务采样器状态异常，以及 llama.cpp/vLLM 的重复惩罚机制相关密钥不匹配的问题。

默认情况下，后端预检失败时会发出警告并继续执行，将推理指纹和缓存标识标为未验证，并使用保守的上下文和输出限制进行规划。设置 `[translation].strict_backend_preflight = true` 后，如果无法验证服务身份或发现重要配置不匹配，翻译会在查询分段缓存或调用模型之前终止。运行时状态缓存 60 秒，端点、后端或配置发生变化时会刷新。服务身份变化后会更新已解析的状态和指纹。

## 模型简介（`[endpoint].profile`)

将 `[endpoint].profile` 设置为与已部署模型相符的值。支持以下配置。

| 价值 | 覆盖范围 |
|---|---|
| `hy_mt2_1_8b` | 已使用固定的上游分词器源以及服务部署采样指导，对Hy-MT2 1.8B模型配置进行了测试。 |
| `hy_mt2_7b` | 已测试带有固定上游分词器源及服务部署采样指导的Hy-MT2 7B模型配置。 |
| `hy_mt3_7b` | Hy-MT3 7B 配置，使用固定版本的分词器和经过校验的聊天模板。 |
| `hy_mt2_30b_a3b` | 已对带有固定上游分词器源及服务部署采样指导的Hy-MT2 30B-A3B模型配置进行了测试。 |
| `generic` （或省略） | 未配置模式：未测试Hy-MT2分词器或采样指导规则。 |

该配置文件会在进程启动时被读取并**固定使用**。其他配置值仍可热加载，但磁盘上对 `[endpoint].profile` 的修改会被正在运行的会话忽略；如需使用不同配置文件，请重启 `hymt`。段缓存键和翻译历史记录会保留标准的配置文件标识，因此不同配置文件之间的结果不会相互共享。

### 命名翻译配置

在 `~/.config/hymt/config.toml` 中一次性设置 `[profiles.NAME.endpoint]`、`[profiles.NAME.backend]` 和 `[profiles.NAME.translation]`。每次运行时用 `--profile NAME` 选择。语言和缓存沿用常规设置。完整的 GB10、OpenAI Sol 及 Astra 配置见[英文示例](README.md#named-translation-profiles)。

```bash
hymt --profile gb10 language resolve --json --file transcript.txt
hymt --profile gb10 --plan-json -l zh transcript.txt
hymt --profile gb10 -l zh --context '只读上下文' --term 'Example=示例' transcript.txt
```

本地配置使用带端口的本地 IP 和 `/v1` 路径。官方配置仅向固定的 OpenAI HTTPS 地址发送 `OPENAI_API_KEY`，实际翻译使用付费 API。两类配置都使用 Chat Completions。官方配置的 `max_output_tokens` 涵盖可见输出与推理 token，`reasoning_reserve_tokens` 用于规划。通用模型在分词器及聊天模板不可用时采用字符的 UTF-8 字节数估算，严格模式可拒绝估算。

对于 Sol 和 Astra，`--no-cache` 和协议完整性重试使用显式提示词缓存模式，且不设置缓存断点。Sol 和 Astra 的常规请求沿用服务端默认的隐式模式。这两个配置始终发送 `store: false`。[OpenAI Chat Completions 参考](https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create)

`--plan-json` 离线输出版本为 1 的配置、提示词和翻译计划指纹。`runtime: null` 表示本次离线运行没有服务证据。`hymt --profile NAME backend inspect` 可查询服务公布的模型。测试仅使用离线和回环模拟。真实翻译质量将由 [#253](https://github.com/RyderFreeman4Logos/hymt/issues/253) 评估。

### Telegram机器人（`[telegram]`)

默认配置中包含一个已禁用的Telegram板块：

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

1. 创建一个机器人，使用 [@BotFather](https://t.me/BotFather), 设置 `bot_token` （或 `HYMT_TELEGRAM_BOT_TOKEN`).
2. 设置 `enabled = true`.
3. 跑 `hymt telegram` （长时间轮询，直到收到SIGINT或SIGTERM信号）。首次运行时，hymt会生成一个临时密码，将其存储在配置文件中，并打印一次。同时还会创建一个systemd用户服务。 `services/hymt-telegram.service`; `services/hymt-telegram-reload.path` 在……时重新启动它 `~/.local/bin/hymt` 会被替换。SIGTERM会在进程退出前完成当前的更新。
4. 在与机器人的私聊中，发送声明密码（或 `/claim <password>`）成为所有者。支持多个所有者。
5. 授权所有者（以及配置的组在 `mode = "groups"`）为短信提供自动的中英互译功能，并支持UTF-8编码。 `.txt`/`.md` 文件。超过的文件 `max_document_size` 非文本文档将被拒绝；简短的译文会以内联形式回复，较长的译文则会以保留原始扩展名的文档形式返回。
6. 设置 `accept_documents = false` 选择不参与文档处理。
7. 使用该方式重新生成声明密码 `hymt telegram --regenerate-claim-password` （仅打印一次新值）。

密钥（`bot_token`、`claim_password`）不会在每次运行时重新显示。

## 快速开始

### 翻译文本、标准输入或文件

```bash
hymt "Hello world" -l zh
printf 'Release notes go here.\n' | hymt -l ja
hymt CHANGELOG.md -l fr -o CHANGELOG.fr.md
```

从文本、标准输入、文件、“batch”以及“translate-doc”生成的输出文件，会在目标目录中创建一个专用的临时文件，将所有字节写入并刷新后关闭该临时文件，然后再将其重命名为原文件名。写入失败或被取消时，原文件及其硬链接别名会保留；成功替换后，旧的别名则保持不变。指向普通文件的有效叶级符号链接以及目录符号链接依然有效。悬空链接、非普通目标以及权限错误的情况将被拒绝。现有文件的普通权限位会保留；新文件的权限则遵循进程的umask设置。ACL、扩展属性、所有权、特殊模式位、断电后的数据持久性以及并发路径替换等功能不在此保证范围内。在输出错误发生之前已写入的缓存/历史记录不会被回滚。

### 目标语言代码

所有的快速构建、验证、检测、输出文件名、CLI估算以及Telegram路由都使用同一个标准注册表。支持的标准代码有：

`zh`、`zh-Hant`、`en`、`fr`、`pt`、`es`、`ja`、`tr`、`ru`、`ar`、`ko`、`th`、`it`、`de`、`vi`、`ms`、`id`、`tl`、`hi`、`pl`、`cs`、`nl`、`km`、`my`、`fa`、`gu`、`ur`、`te`、`mr`、`he`、`bn`、`ta`、`uk`、`bo`、`kk`、`mn`、`ug`以及`yue`。

语言代码不区分大小写，`_` 会归一化为 `-`。`zh-CN` 和 `zh_CN` 对应 `zh`，`zh-TW` 和 `zh_Hant` 对应 `zh-Hant`。`zh`、`zh-Hant` 和 `yue` 共用中文 CJK 处理规则。Hy-MT2 和通用配置支持上面列出的 38 种目标语言。Hy-MT3 7B 增加腾讯模型卡中的 64 种语言，共支持 102 种。上游代码 `zh-TR` 对应内部代码 `zh-Hant` 和文件名后缀 `zh-hant`。

### 离线解析目标语言

```bash
printf '%s\n' 'Episode transcript' | hymt language resolve --json
hymt language resolve --json --file episode.txt
hymt language resolve --json -l zh_TW 'Episode transcript'
hymt language list --json
```

可对整份转录稿运行一次 `resolve`，为所有发言选定同一个目标语言。输入采用 UTF-8，可以来自 `--file` 指定的文件、以空格连接的位置参数，或在两者均省略时来自标准输入。位置参数以连字符开头时，请先加 `--`。两条命令均在启动时读取常规配置，无需后端、凭据或分词器。

成功响应包含 `schema_version: 1` 和当前 `profile` 标识。`list` 按注册表顺序返回 `languages`。`resolve` 返回配置中的 `primary`、`secondary` 字符串，以及选中的 `target`。每个语言条目包含规范语言代码 `code`、不带前导点的文件后缀 `file_suffix`，以及英文显示名称 `display_name`。后续翻译时可将 `target.code` 传给 `-l`。

有效的 `-l` 将 `reason` 设为 `explicit`。主语言属于中文语系且估计的中文占比超过 60% 时，选用次语言并返回 `cjk_secondary`。其余情况选用主语言并返回 `default_primary`。采用默认的 `zh` 和 `en` 时，英文输入选择中文，以中文为主的输入选择英文。自动选择时，若样本为空、过短、按段落筛选后估计的中文字符占比大于零且小于一，或主语言不属于中文语系，`uncertain` 为真。检测器会统计可见正文中的汉字。含日文假名、韩文字母或部分日语特有写法的段落会送去翻译。成对引号中单独引用的一个字母可出现在中文段落中。遇到中日共用汉字难以辨别的情况，可使用 `-l zh --force-translate-all`。

调用方应检查 `schema_version: 1`，并允许该版本增加字段。命令出错时，标准输出包含一个 JSON 对象，其中有 `schema_version` 和 `error`（包含 `code` 和 `message`）。退出状态非零，诊断写入标准错误。稳定的错误代码包括 `invalid_arguments`、`invalid_utf8`、`input_read_failed`、`config_error` 和 `unsupported_language`。

### 保持流畅的流媒体体验

流式传输默认是启用的。这意味着你可以继续使用常规的shell管道。

```bash
hymt article.md -l zh | less
hymt notes.txt -l ja | bat -l markdown
hymt report.md -l zh | tee report.zh.preview.md
```

如果需要完全缓冲的响应，请使用 `--no-stream`。普通 stdout 按原文顺序逐 token 输出每个 chunk，`tee` 同样生效；后面的 chunk 等待前面的 chunk。原子 JSON、CLI 帮助及需要缓冲重组的源结构仍会缓冲。所有输出模式（包括 Telegram 文档和 `--output`）发送相同的 SSE 推理请求，因此相同原文字节和选项可以共享服务端缓存。

使用 `--concurrency N` 强制单次运行时的并发数（会覆盖 `[translation].concurrency` 的设置）。在排查多段处理阻塞问题时，可使用 `--debug-chunk-timing`（或 `HYMT_DEBUG_CHUNK_TIMING=1`）将每个数据块的队列处理时间、请求处理时间、首个令牌处理时间以及完成时间输出到标准错误流中。

### 混合语言文档规划

对于中文系目标语言（`zh`、`zh-Hant`和`yue`），hymt会在对请求进行分块处理之前先逐段处理文档。在默认设置`[translation].language_detection = true`的情况下，如果某段至少有四个可见非空白字符、估计的中文占比超过 60%，且通过短代码检查，则保留该段。分析会计入 Markdown 链接的显示文字，忽略链接地址、内嵌图片数据和行内代码。重建时原样保留跳过段落的 UTF-8 字节。token 估算仍使用原始输入。

Markdown标题、列表项、引文块和表格行都遵循相同的段落规则。带边框的代码块以及开头的YAML前置内容始终会被保留。那些非常简短、类似代码或含义模糊的片段会被翻译，而非直接被视为目标语言内容。对于文本、标准输入和文件输入，使用`--plan`选项时，会输出每个段落的检测元数据，包括`is_target_language`和`should_translate`字段。

全局`--plan`参数支持文本、标准输入、文件输入以及`batch`模式；其他子命令，包括`translate-doc`，在访问配置、后端或输出内容之前就会拒绝该参数。支持的规划器可以读取后端元数据以及兼容的缓存/历史数据，但不会进行翻译或生成输出结果。

使用单次覆盖或配置来翻译所有非代码段落：

```bash
hymt --force-translate-all -l zh "English text\n\n已有中文段落"
hymt --no-language-detection -l zh article.md
```

```toml
[translation]
language_detection = true      # default: use CJK detection for Chinese-family targets
force_translate_all = false    # default: false; set true to translate all non-code paragraphs
```

`--force-translate-all`、`--no-language-detection`、`force_translate_all = true`以及`language_detection = false`都会选择全量翻译模式。明确的 `-l/--lang` 参数可指定目标语言，但**不会**关闭内容保留功能。语言检测功能仅针对中文字体：对于非中文目标语言，hymt会翻译所有非代码段落，而不会尝试进行通用多语言检测。

## 智能分割与缓存重用

要同时开启正向缓存和反向翻译记忆，请把以下两项合并到现有配置。

```toml
[cache]
enabled = true
reverse = true
```

两项默认关闭。开启 `reverse` 后，HYMT 会将默认模板翻译的原文和完整译文以**明文**保存在本机历史数据库，假定源语言是配置中主、次语言里的另一种。反向翻译时，即使换过模型，原样送回的整篇译文或连续完整段落也可以在连接后端前取回原文。段落之间的分隔符要与译文相同。改写、半句话、存在多个不同原文或上次翻译未完成时，不能凭这条记录还原。旧历史只有哈希时无法补出原文。用 `-o original.md` 保存可避免终端额外添加的换行。Telegram 按机器人、会话和发送者隔离，和本地命令分开。`hymt history --clear` 会一起清除历史和反向翻译记忆，关闭缓存会保留已有记录。

| 仅本次翻译 | 命令行 | Telegram |
| --- | --- | --- |
| 跳过缓存读写，仍保留普通历史 | `hymt --no-cache input.md` | `/nocache` |
| 强制重新生成，成功后更新符合条件的缓存 | `hymt --refresh-cache input.md` | `/refreshcache` |
| 只刷新应用缓存，允许推理服务复用结果 | `hymt --refresh-app-cache input.md` | — |

Telegram 命令可写在正文前、文件说明里，或用来回复自己先前发出的原文。下一条请求自动恢复常规行为。若机器人以 `--no-cache` 启动，则始终跳过缓存。三个命令行选项互斥。完整刷新需直连模型或使用已更新的 HYMT 推理缓存服务（`just install-inference-cache`）。第三方代理可能会忽略请求头。重新生成可能产生相同译文，刷新不会删除历史翻译对，也不会擅自开启原文保存。

上述选项适用于文本、文件、批量翻译、man/info、exec 和 Telegram。即使 `enabled = false`，两个刷新选项也会为本次翻译写入符合条件的应用缓存。协议完整性重试会单独跳过服务缓存。网络重试保留请求和缓存头。`hymt exec precache` 默认就会主动写入应用缓存，不能搭配这些选项。

通过设置`[cache].enabled = true`，符合条件的已完成运行任务会在任务输出之外保留有限度的证明信息。当服务不可达时，可通过匹配的源数据、目标数据、当前生成的提示词以及适配器请求字节、分词器、有序所有权规则、限制条件与传输策略，在远程预检之前在本地进行重放操作，包括严格的预检流程。历史运行记录会用于重放验证，但不会用于授权新的请求或生成冷启动计时样本。缺失、过时、损坏或已变更的记录则会按正常实时处理方式运作，而不会生成临时前缀。只有当每个环节都使用原始逻辑提示词且全部成功时，具有经过验证身份的完整运行任务才符合条件。成功的网络重试会重新发送相同的请求，并可能生成证明信息；而遵循协议完整性要求的重试则会使用修改后的提示词，因此不会生成证明。质量下降的结果以及通过旧版分段缓存获取的数据则不会生成证明。网络重试和离线重放操作均不会进行冷启动计时校准。流式请求与缓冲式请求仍保持独立处理。执行`hymt history --clear`命令可同时删除这些证明信息及其对应的任务记录。重放验证会检查请求和传输相关证据，但不会对模型生成的文本进行评判，也不会对当前的后端服务进行认证。


`hymt` 使用选定模型的分词器和提示模板规划翻译。启用应用缓存时，分段缓存键包含以下内容。

- 段落内容哈希值
- 目标语言
- 模板类型
- 模板选项
- `profile_id` （标准配置文件ID）
- 经过验证的推理指纹

该指纹包含配置的端点、后端及模型信息、配置文件模型/分词器来源、明确的采样设置，以及可获取时的运行时元数据。要重用片段缓存，需先启用缓存并验证推理身份；若身份未通过验证，则可在不使用片段缓存的情况下继续翻译。对于未出现在元数据中的模型字节或量化信息，该指纹无法提供证明。在完成不可见的模型就地替换后，需运行`hymt history --clear`以清除片段条目和任务历史记录，然后再进行重用。`config_version`会记录在任务历史中，而非片段缓存键中。

这可以实现：

- 运行中断后快速重试
- 仅修改几段内容时即可实现近乎即时的重写
- 在常规翻译、批量翻译、文档翻译以及已翻译的手册页面中重用缓存

进度始终以相同格式通过`stderr`输出：

```text
[done/total] XX.XX% | elapsed Xm Ys | eta Xm Ys | NN.NN tok/s
```

## 翻译 Markdown 文档

`translate-doc` 是用于双语 Markdown 树的结构化处理命令。

```bash
hymt translate-doc README.md
hymt translate-doc README.md -l ja
hymt translate-doc README.md -l zh --output README.zh-cn.md
hymt translate-doc docs/ --recursive
```

行为：

- 默认目标为 `zh`，并且Markdown输出会进行标准化处理 `.zh-cn.md`.
- 目录模式在转换Markdown文件时会保留相对路径。 `--output-dir` 被使用。
- 该框架能够保持完整的有序源代码覆盖、源代码特有的文字片段、请求预算以及回复路由。生成的模型文本会原样输出，包括空字符串、经过修改的Markdown格式、被省略的URL/占位符，以及作为JSON输入的非JSON文本。翻译遗漏或语义错误属于模型本身的问题，不会触发重试或原始源代码的替换。缓存命中时，会直接回放存储的文本，而不会对其进行内容判断。
- 普通行内 Markdown 段落在预算允许时整段翻译。仅含斜体的长段落可以按完整句子分组，前提是每组都满足请求预算，且不会拆开斜体标记。这些分组的格式由模型生成。其他需要拆分的 Markdown 保留原有的固定片段。Hy-MT3 7B 使用默认模板译为简体中文且能精确计算 token 数时，单独拆出的短斜体文本可在预算内附带所在句的上下文。组装时保持片段顺序，原样使用模型返回的译文。
- 短暂的连接故障、超时、HTTP 408/429/500/502/503/504错误以及响应内容被中断的情况，可重新尝试最多 `[translation].max_retries` （默认） `100` 再次尝试； `0` 仍然会发送初始请求）。一个预算用于处理每次请求中的连接故障和请求体故障，退避时间分别为0.5秒、1秒、2秒、4秒，最多为8秒。 `translation.timeout` 适用于每次推理尝试。必需的后端元数据/分词请求也会重试，每次尝试的超时时间为3秒；可选的诊断功能仍为单次尝试。缓冲输出会丢弃中断草稿并重试同一个完整原文 chunk。在每个 chunk 的初次渐进尝试中，Optimistic 流式输出只在尚未收到内容 token 时重试响应中断；收到内容后发生中断便报错，不会重复该草稿，即使该 chunk 尚在等待前面的 chunk 输出。认证/配置错误以及格式完全错误的JSON数据会立即导致处理失败。资源耗尽时则会出现分段上下文错误，且不会将部分数据视为成功的翻译结果保存下来。取消操作会停止重试。50秒内的中断仍在可承受范围内，但无论预算多充足，都无法保证能从更长时间的中断中恢复过来。
- 协议截断（`length`) 以及缺失的流终止重试最多次数 `[completeness].max_retries`. 缓冲输出在重试耗尽且 `warn_only=true` 时保留完整原文段落并标记；严格模式和原子 JSON 输入仍会报错。Optimistic 流式输出若在初次渐进尝试中收到内容 token 后发现响应不完整，便报错并保留已有可见前缀，不报告成功。若初次尝试没有内容且未通过完整性检查，后续完整性重试仍完全缓冲：尚未发布的草稿可在配置的重试预算内恢复，最终只发布一次完整替代结果。Optimistic 模式下重试耗尽仍然报错。被保留的结果不会被存入成功的缓存中，也不会用于离线回放验证或定时采样。库的显式 Paragraph 模式在发布前恢复失败段落的完整原文，并在正文末尾追加提示；完全缓冲的输出仍在正文前放置提示。网络重试次数耗尽，以及运行时、认证、配置或取消方面的永久性故障仍属于错误情况。完整的空字符串与无响应的情况是不同的。
- 源片段受扩展预算、上下文预算和 `[translation].max_source_tokens_per_segment` 限制。默认每段 384 个 token，`0` 表示取消这个额外限制。具备匹配的分词器和模板时，规划器会在预留输出 token 前精确计算整个聊天请求，包括角色、提示词和重试预留。`--plan` 会显示计数来源、模型与分词器身份、单槽容量以及输入输出预算。
- 无法精确计数时，`hymt` 会在 stderr 提示，并使用两倍的输入估算值和额外 64 个聊天模板 token。`[translation].strict_token_budget = true` 会拒绝近似预算。请将 `[endpoint].profile` 设置为与服务相符的值。Hy-MT3 会自动下载分词器。
- 被标记的代码会以源码形式保留。当规划器要排除过大的受保护Markdown块（包括表格）时，它会发出警告并保留原始字节数据，而不会将其拆分以便模型处理；周围的文本仍可被翻译。超出容量限制的原子JSON会在任何翻译请求之前被拒绝。

## 批量翻译目录树

对于`.md`和`.txt`文件，请使用`batch`命令。添加`--dry-run`参数可预览而不进行写入；否则它会同时预览并写入选定的输出内容：

```bash
hymt batch docs -l zh --dry-run
hymt batch docs -l zh --yes
hymt batch docs -l zh --output-dir translated-docs
```

批量预览报告：

- 已选择与已跳过文件
- 每个文件的缓存状态为 `full`、`partial` 或 `none`
- 缓存的分段计数
- 每份文件的预计处理时间
- 预计总到达时间

## 翻译命令输出和手册

### 包裹终端命令

```bash
hymt exec -- cargo test
hymt exec -- git status
hymt exec precache
```

`hymt exec`会保留原始命令的输出，随后再添加翻译后的输出。它对于不熟悉的CLI工具、构建失败情况以及冗长的帮助文本非常有用。

### 阅读译文 `man` 和 `info`

```bash
hymt man git-rebase
hymt man --original git-rebase
hymt info coreutils
hymt info bash
```

## 回忆、历史记录与预计到达时间估算

翻译历史记录存储在 `~/.local/share/hymt/history.db` 的 SQLite 数据库中。

常用命令：

```bash
hymt history
hymt history stats
hymt recall
hymt estimate 10000 -l zh
```

历史力量：

- 近期输出召回
- 吞吐量统计
- 中位数/百分位数预计到达时间估算
- 反映实际令牌吞吐量的进度条

## Telegram机器人

```bash
# after configuring [telegram] and enabling it
hymt telegram
hymt telegram --regenerate-claim-password
```

关于声明所有权和群组模式，请参见上面的`[telegram]`配置部分。

## 时机差异自动提交备案

在完成交互式翻译后，`hymt`会将实际运行时间与历史估算值进行比较。当运行时间偏差超过`[timing].divergence_threshold`时，它会提示用户提交一个包含以下内容的GitHub问题：

- 令牌计数
- 段落数量
- 吞吐量统计
- 配置版本
- 模型元数据

这样就能更轻松地追踪服务器设置、并发性或提示行为方面的退化问题。


## 部署 Hy-MT3 7B

[systemd 用户单元](services/)使用 Xylolabs 发布的腾讯原版 Hy-MT3 7B 量化权重，采用 Apache-2.0 许可。默认部署为 Q6_K，提供三个请求槽，每槽 8,192 token，逻辑 batch 为 2048，物理 batch 为 128。

| 单元 | 量化 | KV 缓存 | 总上下文 | 槽数 | 单槽上下文 |
|---|---|---|---:|---:|---:|
| `hy-mt3-quality.service` | Q6_K | q8_0 | 24,576 | 3 | 8,192 |
| `hy-mt3-balanced.service` | Q5_K_M | q8_0 | 16,384 | 2 | 8,192 |
| `hy-mt3-throughput.service` | Q4_K_M | q4_0 | 32,768 | 4 | 8,192 |

Hy-MT3 单元使用 `LLAMA_ARG_CACHE_RAM=0` 禁用独立的主机内存提示词缓存。各槽处理请求时的 KV 仍在 GPU 上。共享 SQLite 推理缓存由独立服务管理。

按[英文安装说明及 SHA-256 表](README.md#hy-mt3-7b-deployment)获取固定版本的权重并校验，使用该说明中的固定 llama.cpp CUDA 构建。`just install-hy-mt3-services` 安装单元并重新加载 systemd。启动 `hy-mt3-quality.service`，确认健康后启用开机启动，并禁用旧模型的启动单元。如果缓存入口已占用 8401，用 systemd drop-in 让模型监听回环地址，例如 `127.0.0.1:8404`，并让缓存代理使用该上游。

质量模式使用[客户端 TOML 模板](config.hy-mt3.example.toml)和[服务端单元](services/hy-mt3-quality.service)。服务端默认温度为 `0.7`，top-k 为 `20`，top-p 为 `0.6`，重复惩罚为 `1.05`。请求未指定输出上限时，默认最多生成 `4096` token。移除客户端重复的采样设置即可继承服务端默认值。其他量化模式使用各自单元的别名、总上下文和槽数。[腾讯 Hy-MT3 7B 官方建议](https://huggingface.co/tencent/Hy-MT3-7B/blob/main/README_CN.md#推理和部署)

CLI 和 Telegram 缺少 Hy-MT3 分词器时，会自动下载[腾讯固定版本](https://huggingface.co/tencent/Hy-MT3-7B/tree/769b1a2c00af445807aa1b623a43f21549b9feae)。也可以用 `hymt tokenizer download` 提前下载。精确预算要求匹配固定分词器、服务别名、GGUF 文件名、llama.cpp 构建 `b1-074f1f3`、聊天模板和 EOS。`strict_token_budget = true` 会拒绝近似预算。

腾讯的生成配置将 `<|eos|>`（127960）和 `<|extra_5|>`（127967）都列为停止标记。候选服务通过 `--override-kv tokenizer.ggml.eot_token_id=int:127967` 在加载时让 llama.cpp 识别两者。验收时分别强制生成这两个标记，确认都在生成一个 token 后停止。GGUF 文件继续使用发布时的校验和。[固定版本的生成配置](https://huggingface.co/tencent/Hy-MT3-7B/blob/769b1a2c00af445807aa1b623a43f21549b9feae/generation_config.json)

用实际 GPU 卸载情况、接近上限的请求和运行日志确认显存容量。别名必须与校验过的权重匹配。切换时使用新模型别名专用的缓存数据库，保留原数据库和 guard 文件供回滚。切换配置后重启 Telegram 等常驻客户端。回滚时恢复原模型单元、客户端配置和缓存上游及数据库路径。

## 通过 Tailscale 使用旧版 Hy-MT2

该仓库在[`services/`](services)目录下包含两个互斥的systemd用户服务示例。`-c`表示服务级的上下文池；`--parallel`则用于将上下文分配给多个并发请求：

| 服务 | 模型量化 | KV缓存 | 全部上下文 | 并行插槽 | 每个槽位的大致上下文量 |
|---|---|---|---:|---:|---:|
| `hy-mt2-quality.service` | Q6_K | Q8（`q8_0`) | 24,576 | 3 | 8,192 |
| `hy-mt2-throughput.service` | Q4_K_M | Q4（`q4_0`) | 65,536 | 8 | 8,192 |

两者都仅绑定到Tailscale上的`100.78.159.38:8401`，而非`0.0.0.0`。它们使用CUDA版本的`llama-server`；两个版本均使用位于`/home/obj/.local/share/llama-cpp-cuda/llama-server`的本地构建版本及其对应的库目录。这些绝对路径是特定于主机的，但替代的后端必须支持所提到的`llama-server`配置、并行槽数以及KV缓存相关选项。

这两个服务配置文件均明确设置了`--temp 0.7`、`--top-k 20`、`--top-p 0.6`以及`--repeat-penalty 1.05`，这些参数均为Hy-MT2推荐的设置。同时，它们还设置了`--min-p 0`（禁用该仅适用于llama.cpp的扩展功能）和`--repeat-last-n 64`（这是为与llama.cpp的1.05重复惩罚机制兼容而特意选择的设置，并非Hy-MT2的原始推荐）。因此，这些参数不会从已安装的llama.cpp版本中继承任何偶然的采样器配置。除非有`[inference.override]`明确指定替代值，否则hymt会省略采样相关字段，所以更改服务默认设置也会改变默认的翻译结果。普通翻译会在启动前通过`GET /props`查询llama.cpp的状态并输出相关警告；而`hymt backend inspect`则可显示已标准化配置及最终确定的采样器参数。如果 `/props`接口不可用或版本过旧，系统的身份验证将无法进行，除非启用了严格的后端预检功能，否则系统会继续采用保守的处理方式。

### 可选的共享推理缓存

独立的明文缓存存储着完整的原始推理响应，包括各客户端以及API/VK凭据的使用情况。该缓存的标识信息来源于上游模型的版本、构建信息、默认设置、模板以及上下文元数据；在查询之前会先检测上游系统状态。在发生传输故障或HTTP 502/503/504错误时，已填写好的请求可以重新使用现有SQLite缓存中最后验证过的同源有效标识及时间戳。该缓存不会替代hymt的传输处理机制或分段缓存功能。

仅允许受信任的Tailnet调用者直接访问缓存，或将其置于现有的认证网关之后。API/VK凭证无法对缓存命中进行区分。

`just install-inference-cache`会将脚本和用户单元复制到固定路径，重新加载systemd，为后续登录启用缓存并启动该缓存。再次运行安装程序会使用已安装的代码重启正在运行的缓存。所提供的用户单元是针对特定主机的：它在Tailscale的`100.78.159.38:8402`端口上监听，并将请求转发到`100.78.159.38:8401`端的模型。

兼容客户端可直接使用共享推理缓存。将 `[endpoint].url` 设置为 `http://100.78.159.38:8402/v1`，保持 `backend = "llama_cpp"`，并使用上游 `/v1/models` 公布的模型 ID 或别名。浏览器客户端请走现有的认证网关。应用内缓存默认关闭。

如果原地替换模型权重而服务元数据保持不变，请运行 `python3 "$HOME/.local/share/hymt/inference-cache.py" clear --database "$active_database"`，其中 `active_database` 是当前缓存单元配置的数据库路径。清除操作会使旧响应和保留的规划信息失效。上游暂时不可用时，仍可从同一模型、同一上游的历史身份读取已命中的完整响应。鉴权失败、无效元数据和本地缓存错误不会触发离线复用。数据库旁的 guard 文件用于防止并发进程写入。

## 建筑学

- `crates/hymt-core`：热重载TOML配置、提示模板、CJK语言工具，以及输入覆盖度/传输检查功能。
- `crates/hymt-segment`：固定版本的 Hy-MT 分词器、分层分段和 Markdown 感知分段。
- `crates/hymt-client`：异步的OpenAI兼容HTTP客户端，具备重试处理、并发限制以及SSE流式传输功能。
- `crates/hymt-cache`：SQLite段缓存和执行缓存、任务历史记录、召回率以及预计完成时间统计信息。
- `crates/hymt-translate`：翻译编排、传输完成重试、批量/文档工作流以及已翻译文档。
- `crates/hymt-cli`：鼓掌 `hymt` 二进制格式、命令调度、面向shell的交互行为，以及可选的Telegram子命令。

## 发展

只需安装一次仓库钩子，然后运行本地质量检查即可：

```bash
just install-hooks
just pre-commit
```

提交后，在干净的HEAD上运行一次完整的本地验收测试。

```bash
just pre-push-gate head
```

快速提交钩子会检查格式以及锁定工作区的功能。完整验证流程则还包括锁定工作区的测试/检查、推理缓存相关的Python契约测试、无需Telegram的命令行界面相关测试，每个被跟踪的Shell脚本的语法检查及ShellCheck检测，systemd单元的静态验证，以及每个被跟踪的TOML文件的解析检查。所有诊断信息依然可见；仅在未配置好环境的主机上，才允许缺少已知模型服务单元对应的标准持久可执行文件。

随后获取一份独立的完整“main...HEAD”原生审查报告，该报告需显示“通过”状态且无任何可采取行动的问题。将`HYMT_LOCAL_GATE_RECEIPT`设置为该审查环节生成的私有收据路径，将`HYMT_NATIVE_REVIEW_RECEIPT`设置为[原生审查收据格式](#native-review-receipt-format)中规定的独立审查收据路径。Lefthook会将指定的HEAD版本/树结构、范围以及日志/报告内容与实际推送的特征分支更新内容进行比对；对于未发生变化的内容，推送操作不会重新执行相关检查。源代码的更改需要生成新的收据。构建产物存储在私有SSD任务目录`/mnt/ssd/mirror-rootfs/home/obj/tmp/hymt-stop-ai-20261012`中，目前没有基于GitHub Actions的托管工作流。

拉取请求合并后，`just sync-main` 将本地 `main` 快进到刚获取的 `origin/main`，并把该提交对应的版本安装到 `~/.local/bin/hymt`。此命令要求工作区干净。重新构建需要把受管的 `target` 链接和私有的 `~/tmp` 暂存目录放在已挂载的 SSD 上，并要求 systemd 用户管理器已获委派 cgroup v2 内存控制器。启动 Cargo 前会核验内存限制，超过 768 MiB 时触发回收和节流，硬上限为 3 GiB。scope 创建、构建或版本校验失败会保留原可执行文件。本地 `main` 已是最新时，此命令也可更新旧的安装版本。上文的源码安装命令使用用户明确选定的检出版本。

### 原生审核回执格式

独立审查员必须对整个`main...HEAD`范围进行最彻底的审查，确认检查前后代码状态均无问题，并在上述私有SSD根目录下（目录权限为`0700`，普通非符号链接文件权限为`0600`）撰写正式的报告和记录。源代码的创建者不得自行给出“通过”结论，也不得复制伪造的测试用例证据。通过推送操作，应将代码状态固定在被审查的HEAD版本上。关卡生成器会编写真实的关卡记录，该记录并非基于此示例生成。

以下JSON为字段布局示意图，并非可使用的收据。真实收据恰好包含这13个字段，没有多余或重复项。请使用 `git symbolic-ref --short HEAD`、`git rev-parse HEAD`、`git rev-parse 'HEAD^{tree}'` 和 `git merge-base main HEAD` 的实际输出。`outgoing_oid` 使用同一个 HEAD。`report_sha256` 是实际报告字节的 SHA256 值，例如可用 `sha256sum -- "$report"` 计算。`command` 字段使用示例中的固定元数据值，而非生成收据的命令。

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

实际报告必须恰好包含一行匹配的`HEAD`、`TREE`、`BASE`和`RANGE`元数据行。其前两行和后两行非空白内容必须分别为`VERDICT: PASS`和`ACTIONABLE_COUNT: 0`；所有判定/计数行内容必须一致。只有当该概要报告被独立审核员的实际全范围检测结果及真实的Git标识所替代时，才具有有效证据效力：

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

请将下面的占位路径替换为真实的收据信息。从已检出的特性分支向同一个远程分支名称推送恰好一次非删除类型的更新；此明确的引用规范会携带当前的HEAD指针。多次更新、标签操作、删除操作、受保护的分支、不匹配的引用/OID、分离的HEAD状态、脏状态以及过时或被篡改的收据信息都将被拒绝。

```bash
export HYMT_LOCAL_GATE_RECEIPT="<gate producer's actual printed receipt path>"
export HYMT_NATIVE_REVIEW_RECEIPT="<independent reviewer's actual receipt path>"
branch="$(git symbolic-ref --short HEAD)" &&
    git push origin "refs/heads/$branch:refs/heads/$branch"
```
