# gemini-web-acp

将 **Gemini Web (`https://gemini.google.com`)** 封装为标准的 **ACP v1 (Agent Client Protocol) stdio JSON-RPC 2.0 Agent**（Rust 编写），让 **Orca** 可以通过内置的 `Gemini` Agent 槽位直接启动和使用 Gemini Web，就像使用 Codex 或 Antigravity 一样自然。

## 架构概览

```text
Orca (ACP v1 stdio JSON-RPC 2.0)
  │  --acp --approval-mode default
  ▼
gemini-web-acp.exe (Rust)
  ├─ ACP v1 Server        : initialize / session/new / session/set_config_option / session/load / session/prompt / session/cancel / session/delete
  ├─ Persistent Store     : %LOCALAPPDATA%\gemini-web-acp\sessions\<sessionId>.json (保存会话 URL、模型选择与历史回放)
  ├─ Two-Phase Capture    :
  │    Phase 1 (Thinking) : 监听思考时间线与工具徽章（如 Http Only Sandbox Bridge）→ 增量输出 agent_thought_chunk
  │    Phase 2 (Answer)   : DOM HTML → Clean Markdown，支持流式增量 (stream) 或完结输出 (final) → agent_message_chunk
  └─ Direct CDP Client    : 通过 HTTP /json + WebSocket 直连用户持久化 Chrome，按 sessionId 隔离独立标签页
```

### 核心特性

- **原生兼容 Orca `GEMINI_LAUNCH_SPEC`**：`--version` 返回 `0.68.0 (gemini-web-acp 0.9.4)`，满足版本探测要求；严格保持 `stdout` 仅输出换行分隔的 JSON-RPC 2.0 消息（所有诊断日志仅输出到 `stderr`）。
- **持久化删除审计日志与 `--history` 查询（v0.9.4）**：为 ACP `session/delete`、手动 `sync-deletes` 与后台 `auto_sync_deletes` 增加 UTF-8 NDJSON 持久化审计日志（`%LOCALAPPDATA%\gemini-web-acp\sync-deletes.jsonl`，支持跨进程写锁、超过 1 MiB 自动轮转至 `.1` 及 fail-open 保护，`--dry-run` 与 0 候选空跑不写入），并新增只读 `sync-deletes --history [--limit <N>] [--json]` CLI 查询入口。
- **Orca Bridge 会话凭证按命令注入指引（v0.9.3）**：在 OrcaHostEnv 严格白名单中新增非敏感 ORCA_TERMINAL_HANDLE（继续严禁透出 ORCA_AGENT_SESSION_SPAWN_TOKEN 等敏感 Token），Turn-1 上下文明确输出 ORCA_AGENT_SESSION_ID 及 PowerShell/bash 按命令注入示例与防误用 ORCA_SESSION_ID/防写死全局环境的提示，修复通过 Http Only Sandbox Bridge 执行 orca orchestration reply 失败的问题。
- **防后台节流与流式尾块截断保护（v0.9.2）**：将隐藏标签页稳定轮询窗口提升至跨越 Chromium 1000ms 后台节流周期（DEFAULT_STABLE_POLLS = 10），新增有界尾部半截特征宽限保护（未闭合括号/反引号/加粗或末尾连接符），并在专属 Chrome 启动参数中加入 --disable-background-timer-throttling、--disable-backgrounding-occluded-windows、--disable-renderer-backgrounding，避免长回复末尾被提前截断。
- **MCP 3 按钮确认卡片 `allow_always` 透传与跨轮同卡去重修复（v0.9.1）**：完整支持 Gemini Web 3 按钮 MCP 确认卡片（`Cancel` / `Allow once` / `Always allow`）的 ACP `allow_always` 选项透传与网页端按钮点击，同时修复同一会话跨轮弹出相同确认卡片被误判重复跳过的问题。
- **Gemini Web 侧边栏同步删除与 Orca 存储对账（v0.9.0）**：支持 ACP `session/delete` 反向同步删除对应 Gemini Web 对话（3 步侧边栏操作：打开菜单 → 点击删除 → 确认对话框），并提供 `gemini-web-acp sync-deletes [--dry-run] [--json] [--grace-secs <SECS>]` 子命令对 Orca 已删除会话进行安全对账清理；默认开启 `auto_sync_deletes`（可通过 `--no-auto-sync-deletes`、`GEMINI_WEB_ACP_AUTO_SYNC_DELETES=0` 或 `config.json` 中 `auto_sync_deletes: false` 关闭）。
- **多图上传按量就绪等待与提交后防重校验重试（v0.8.6）**：针对多图附件上传，按图片数量动态扩展附件就绪等待窗口；点击发送后执行提交状态验证与防双重提交（double-submit guard）的安全重试机制，防止图片尚未就绪或首次点击丢失导致消息未发出。
- **Windows ACP 确定性 EOF / 断管退出与防僵尸进程加固（v0.8.5）**：在 Windows 上实现 `stdin` EOF 及 `stdout` 管道断开时的确定性退出（立即取消进行中的 prompt 并进行有界清理），防止父进程关闭后残留僵尸 `gemini-web-acp.exe` 进程；同步加固 `scripts/test-acp-mock.ps1` 的进程清理逻辑。
- **Phase 2 确认卡片排除与回答后迟到思考块抑制（v0.8.4）**：在 Phase 2 DOM-to-Markdown 提取中自动排除交互式确认操作卡片，防止工具确认文本泄漏到最终回答；在最终回答开始输出后抑制迟到的 `agent_thought_chunk` 切分，同时在确认后新一轮工具调用时自动解除抑制，不阻塞后续思考周期。
- **ACP 错误码语义修正、活动感知空闲超时与 UTF-8 边界加固（v0.8.3）**：将内部/超时错误规范映射为 `-32603`（保留 `-32000` 仅用于 `AUTH_REQUIRED`、`-32002` 用于 CDP 不可达）；引入基于流式活动（思考步骤/回答文本/权限卡片变化）的空闲超时（默认 `600s`）与总时长硬上限（默认 `3600s`），避免长任务被误判超时；同时加固 Markdown 链接解包器对多字节 UTF-8 转义字符的边界处理。
- **Google Search / 重定向链接自动解包（v0.8.2）**：在 DOM-to-Markdown 转换及 `session/load` 历史回放时，自动剥离 Gemini Web 为内部自定义协议链接（如 `orca://`、`vscode://`）及嵌套 HTTP(S) 链接附加的 Google Search / 重定向前缀（如 `https://www.google.com/search?q=...`、`/url?q=...`），还原原始可点击链接。
- **Task 模式实时思考与工具步骤流式输出（v0.8.1）**：针对 Gemini Web Task 模式（`[data-testid="spark-thinking-step"]` / `data-step-type`），在回复生成完成前实时增量流式推送中间推理与工具调用 `agent_thought_chunk`，并同步完善 v0.8.0 审批桥接细节（确认按钮标签优先匹配、确认后同行块替换与新增同时发生时的基线对齐、审批等待 10 分钟安全超时与防误取消、以及多张确认卡片附加说明的正序拼接）。
- **交互式确认卡片 ↔ Orca 原生审批桥接（v0.8）**：当 Gemini Web（尤其是 `Task` 模式）弹出操作确认卡片（`[ Cancel ] [ Confirm ]`，如写入文件、发送消息、运行工具等）时，自动拦截并通过标准 ACP 反向 RPC `session/request_permission` 推送到 Orca 原生审批卡片，支持 **Confirm（自动点击网页确认并继续流式输出）**、**Cancel（自动点击取消）** 或 **Show Chrome（立即唤出专属 Chrome 窗口供人工审阅）**，带卡片指纹防重复、超时安全保护与 `session/cancel` 实时中断。
- **默认开启 Gemini Web `Task` 模式（v0.7）**：新建会话默认在 `https://gemini.google.com/app` 自动切换到 **`Task`** 模式（支持在 `Chat | Task` 切换器无焦点点击校验），同时可通过 `--session-mode <task|chat>`、`GEMINI_WEB_ACP_SESSION_MODE`、`config.json`（`default_session_mode`）或 ACP `configOptions`（`session_mode`）随时切换回 `Chat` 模式；历史 `/app/<id>` 会话无缝续聊且保持向后兼容。
- **Gemini Web 用量监控与 Orca 状态栏插件（v0.6）**：内置 `gemini-web-acp usage [--json] [--cached]` 子命令，通过后台临时标签抓取 `https://gemini.google.com/usage`（支持 5 小时当前用量、每周限额、重置时间与 `Extra usage`，自动原子缓存到 `%LOCALAPPDATA%\gemini-web-acp\usage.json` 且永不自动拉起 Chrome 或残留临时标签）；附带官方 Orca Manifest v2 插件 [orca-plugin/](orca-plugin/)，在 Orca 左下角状态栏与内置用量并排显示实时百分比，悬停查看详情、点击展开侧栏面板并触发刷新。
- **零手动启动与免防火墙弹窗（v0.2 / v0.5）**：若开启会话时 Chrome CDP 未运行，默认自动通过跨进程锁 (`chrome-launch.lock`) 在后台无任务栏拉起专属 Chrome（端口探测通过只读 Windows `GetExtendedTcpTable` + 仅回环检测完成，绝不绑定 `0.0.0.0`，彻底消除 Windows Defender 防火墙弹窗；冲突时自动从 `9223` 起递增并写入 `config.json`）；如遇 `-32000` (`AUTH_REQUIRED`) 需登录自动唤出窗口。可通过 `--no-auto-launch` 或 `GEMINI_WEB_ACP_AUTO_LAUNCH=0` 关闭。
- **图片附件与 `@file` 资源透传（v0.2 / v0.3）**：声明 `promptCapabilities.image = true` 与 `embeddedContext = true`，支持将 Orca 粘贴的 `image`（base64）或本地图片文件通过 CDP `DOM.setFileInputFiles` 上传到 Gemini Web；非图片 `resource_link`（`@file`）自动解码 Windows `file:///` 路径与百分号编码，嵌入式文本 `resource` 自动以安全反引号围栏透传。
- **Orca 宿主上下文纠偏与每轮 Bridge 唤醒**：支持 `%LOCALAPPDATA%\gemini-web-acp\workspace-contexts.json`（参考仓库根目录 [workspace-contexts.example.json](workspace-contexts.example.json)）配置全局 `default` 兜底与按目录最长前缀覆盖：
  - **首轮动态宿主纠偏**：新建会话首轮自动注入极简 `## Orca host environment` 块（包含 `bridge_node`、`cwd`、严格白名单采集的非敏感 Orca 运行时变量，以及可选的本地 `.agents/skills` frontmatter 精简索引），引导云端模型通过 `Http Only Sandbox Bridge` 操作本地项目文件与 `[Referenced file: ...]`；
  - **每轮轻量唤醒（`per_turn_prefix`）**：每轮自动前置 `@Http Only Sandbox Bridge`（内置防重复、`/` 斜杠命令跳过与纯图片消息保护）；
  - **历史零污染与 Secrets 隔离**：落盘的 `sessions.json` 与 `session/load` 回放仅保存用户原文，且绝不采集 `ORCA_AGENT_SESSION_SPAWN_TOKEN` 或任何项目密钥。
- **复杂开发输出高保真转换（v0.3）**：针对 2026 React/StyleX Gemini Web 校准，支持 `[data-testid="code-block"]` 提取真实语言标签（`rust`、`powershell` 等）并剥离复制/下载按钮文字、符合 CommonMark 缩进规范的多级嵌套 `<ul>`/`<ol>`、以及 KaTeX/MathML 行内/块级 LaTeX（`$...$` / `$$...$$`）干净提取。
- **模型选择器集成**：通过 `configOptions` 暴露 `helium`（`Helium - Everyday help`）、`neon`（`Neon - Deeper analysis`，默认）、`carbon`（`Carbon - Code and complex work`），支持在 `config.json` 中持久化 `default_model`，并在发送前可靠切换与校验网页端模型。
- **并发安全与标签页 LRU 回收（v0.2）**：使用跨进程文件锁维护 `sessions.json` 与 `managed-tabs.json`，支持并发 Orca 会话隔离与安全合并；超过 `max_open_tabs`（默认 `6`）时仅回收最久未用的空闲受管标签页，绝不关闭忙碌中或用户手动打开的标签页，后续会话自动按保存的 `/app/<chat_id>` 无缝恢复。
- **安全鉴权处理**：若检测到跳转至 Google 登录页或人机验证（CAPTCHA / Verify it's you），**绝不绕过**，而是自动唤出专属 Chrome 并返回 ACP v1 JSON-RPC 错误码 `-32000`（`AUTH_REQUIRED`；内部/超时错误返回 `-32603`，CDP 不可达返回 `-32002`）。
- **内置 `--mock` 自测模式**：无需启动 Chrome 即可端到端验证两阶段输出、流式增量、`session/cancel` 与 `session/load` 历史回放。

## 编译构建

需要 Rust 工具链（Windows 推荐使用轻量级 GNU 工具链 `x86_64-pc-windows-gnu`）：

```powershell
cargo test
cargo build --release
```

编译产物位于：

```text
target\release\gemini-web-acp.exe
```

## 一键启动持久化 Chrome 并登录

使用自带脚本或子命令启动带独立持久化配置目录（`%LOCALAPPDATA%\gemini-web-acp\chrome-profile`）和远程调试端口（默认 `9222`）的 Chrome：

```powershell
# 方式一：PowerShell 脚本（若系统默认禁用 ps1 脚本执行，可加 -ExecutionPolicy Bypass）
powershell -ExecutionPolicy Bypass -File .\scripts\launch-chrome.ps1
# 若 9222 端口已被占用，可指定其他端口（自动写入 %LOCALAPPDATA%\gemini-web-acp\config.json）：
# powershell -ExecutionPolicy Bypass -File .\scripts\launch-chrome.ps1 -Port 9223
# 已登录过账号后，可加 -Background 在 CDP 就绪后自动隐身到任务栏与 Alt+Tab 之外运行：
# powershell -ExecutionPolicy Bypass -File .\scripts\launch-chrome.ps1 -Port 9223 -Background

# 方式二：使用二进制子命令（同样支持 --background）
.\target\release\gemini-web-acp.exe launch-chrome
.\target\release\gemini-web-acp.exe launch-chrome --cdp-url http://127.0.0.1:9223 --background
```

首次启动时，在弹出的 Chrome 窗口中正常登录你的 Google 账号并确认能打开 `https://gemini.google.com/app` 即可（后续复用同一 profile，无需重复登录）。

### 后台隐身与随时唤出（Windows）

登录完成后，可将专属 Chrome 移出任务栏与 Alt+Tab，同时保持真实桌面尺寸、不降频、不抢焦点：

```powershell
# 隐藏专属 Chrome（绝不会影响你的个人 Chrome 窗口）
.\target\release\gemini-web-acp.exe hide-chrome
# 或：powershell -ExecutionPolicy Bypass -File .\scripts\hide-chrome.ps1

# 随时恢复到桌面查看或重新登录
.\target\release\gemini-web-acp.exe show-chrome
# 或：powershell -ExecutionPolicy Bypass -File .\scripts\show-chrome.ps1
```

> 若 Gemini Web 会话失效或触发人机验证返回 `-32000`（`AUTH_REQUIRED`），`gemini-web-acp` 会自动调用 `show-chrome` 将专属窗口恢复到前台，方便你直接完成登录。

## 接入 Orca

1. 打开 Orca：`Settings -> Agents -> Gemini`。
2. 将 `Command` 指向编译好的可执行文件绝对路径，例如：
   ```text
   D:\Other\projects\gemini-web-acp\target\release\gemini-web-acp.exe
   ```
3. 将 Gemini 会话切换为 **Chat** 模式。
4. 即可在 Orca 中直接新建 Gemini 对话、切换 `Helium / Neon / Carbon` 模型、查看思考过程与流式回答、取消生成以及重新加载历史会话。

### 常用环境变量与启动参数

| 参数 | 环境变量 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `--cdp-url <URL>` | `GEMINI_WEB_ACP_CDP_URL` | 优先级：`--cdp-url` > 环境变量 > `%LOCALAPPDATA%\gemini-web-acp\config.json` > `http://127.0.0.1:9222` | Chrome CDP 监听地址（`launch-chrome` 会自动写入 `config.json`） |
| `--delivery-mode <stream\|final>` | `GEMINI_WEB_ACP_DELIVERY_MODE` | `stream` | `stream` 实时增量流式输出；`final` 等待生成稳定后一次性输出 |
| `--default-model <helium\|neon\|carbon>` | `GEMINI_WEB_ACP_DEFAULT_MODEL` | 优先级：`--default-model` > 环境变量 > `config.json` (`default_model`) > `neon` | 新建会话默认模型 |
| `--session-mode <task\|chat>` | `GEMINI_WEB_ACP_SESSION_MODE` | 优先级：`--session-mode` > 环境变量 > `config.json` (`default_session_mode`) > `task` | 新建会话默认对话模式（`Task` 或 `Chat`），同时暴露为 ACP `configOptions` 中的 `session_mode` |
| `--selectors <PATH>` | — | 优先读取 `%LOCALAPPDATA%\gemini-web-acp\selectors.json` | 自定义 DOM 选择器配置 |
| `--workspace-contexts <PATH>` | `GEMINI_WEB_ACP_WORKSPACE_CONTEXTS` | 可选 `%LOCALAPPDATA%\gemini-web-acp\workspace-contexts.json` | 全局 `default` 兜底 + 按 `cwd` 最长前缀覆盖的宿主纠偏与每轮前缀配置（不存在且未设快捷环境变量时严格 NO-OP） |
| `--no-workspace-context` | — | 关闭 | 禁用全部工作区上下文与每轮前缀注入 |
| — | `GEMINI_WEB_ACP_BRIDGE_NODE` / `GEMINI_WEB_ACP_PER_TURN_PREFIX` | 未设置 | 无 `workspace-contexts.json` 时的轻量默认基线（文件内 `default` 与 `rules` 优先级更高） |
| `--data-dir <PATH>` | — | `%LOCALAPPDATA%\gemini-web-acp` | 会话（`sessions.json`）、受管标签（`managed-tabs.json`）、配置与浏览器 profile 目录 |
| `--no-auto-launch` | `GEMINI_WEB_ACP_AUTO_LAUNCH=0` | 默认启用自动拉起 | 关闭 CDP 不可达时的后台自动拉起 Chrome |
| `--turn-timeout-secs <N>` | `GEMINI_WEB_ACP_TURN_TIMEOUT_SECS` | `3600`（60 分钟，也可在 `config.json` 设置 `turn_timeout_secs`） | 单轮硬性总时长上限，适配超长 Task 模式多步编码 / 构建 / E2E 工作流 |
| `--turn-idle-timeout-secs <N>` | `GEMINI_WEB_ACP_TURN_IDLE_TIMEOUT_SECS` | `600`（10 分钟，`0` 禁用，也可在 `config.json` 设置 `turn_idle_timeout_secs`） | 基于活跃度的空闲超时：只要网页持续产生新思考/工具/正文或等待用户确认即自动续期，无新进展达上限则中止并返回 `-32603` |
| `--max-open-tabs <N>` | `GEMINI_WEB_ACP_MAX_OPEN_TABS` | `6`（也可在 `config.json` 设置 `max_open_tabs`） | 受管标签页 LRU 上限，超出时仅关闭最旧空闲受管标签 |
| `--auto-sync-deletes` / `--no-auto-sync-deletes` | `GEMINI_WEB_ACP_AUTO_SYNC_DELETES` | 默认启用（也可在 `config.json` 设置 `auto_sync_deletes`） | 在 `session/new` 与每轮 `session/prompt` 完成后按 5 分钟跨进程节流在后台异步对账，将 Orca 中已删除的会话同步清理到 Gemini Web 侧边栏（永不自动拉起 Chrome） |
| `--mock` | — | 关闭 | 无需 Chrome 的本地模拟自测模式 |

## 冒烟测试与连通性检查

### 1. `--mock` 端到端冒烟测试（无需 Chrome）

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\test-acp-mock.ps1
```

该脚本会验证 `--version` 输出，并通过 stdio JSON-RPC 依次演练 `initialize`、`session/new`、`session/set_config_option`、`session/prompt` 与 `session/load`。

### 2. 实机 Chrome 连通性诊断 (`doctor`)

启动持久化 Chrome 后运行：

```powershell
.\target\release\gemini-web-acp.exe doctor
```

`doctor` 会检查：
- CDP 端口连通性与 Chrome 版本；
- 当前打开的 Gemini Web 标签页列表；
- 登录 / 验证状态（仅只读检测，不会绕过鉴权）与模型选择器识别情况；
- 当前生效的 `selectors.json` 来源路径。

### 3. 同步删除已移除的 Orca 会话与审计日志 (`sync-deletes`)

```powershell
# 只读演练：查看待同步删除的孤立会话（不会修改 Gemini Web 或本地存储，也不写审计日志）
.\target\release\gemini-web-acp.exe sync-deletes --dry-run --json

# 执行同步删除（可附带 --grace-secs <N> 调整宽限期）
.\target\release\gemini-web-acp.exe sync-deletes --json

# 只读查看持久化删除审计历史（默认最近 20 条，可指定 --limit 与 --json）
.\target\release\gemini-web-acp.exe sync-deletes --history
.\target\release\gemini-web-acp.exe sync-deletes --history --limit 50 --json
```

> **持久化删除审计日志 (`sync-deletes.jsonl`)**：所有真实的 ACP `session/delete`、手动 `sync-deletes` 以及后台 `auto_sync_deletes` 删除尝试都会以 UTF-8 NDJSON 格式追加记录到 `%LOCALAPPDATA%\gemini-web-acp\sync-deletes.jsonl`（包含时间戳、触发来源、结果、`session_id` / `orca_session_id` / `gemini_chat_id`、首条用户消息简短预览与失败原因；`--dry-run` 与 0 候选空跑不刷屏写入）。日志文件超过 `1 MiB` 时自动轮转覆盖至 `sync-deletes.jsonl.1` 以保持磁盘占用有界，且写入失败采用 fail-open 策略，绝不阻塞删除或 ACP 响应。

### 4. 查询 Gemini Web 用量 (`usage`)

```powershell
# 实时抓取 https://gemini.google.com/usage（默认人类可读摘要）
.\target\release\gemini-web-acp.exe usage

# 机器可读 JSON（供插件或脚本调用；CDP 不可达时自动回退最近一次缓存并标记 stale: true）
.\target\release\gemini-web-acp.exe usage --json

# 仅读取本地缓存（不访问 Chrome CDP，即时返回）
.\target\release\gemini-web-acp.exe usage --cached --json
```

> `usage` 子命令使用独立的 `%LOCALAPPDATA%\gemini-web-acp\usage.lock` 跨进程锁与原子写入 `usage.json`，抓取完成后无条件关闭临时标签页，绝不写入 `managed-tabs.json`，也绝不会自动拉起 Chrome。

### 5. 安装 Orca 状态栏用量插件 (`orca-plugin`)

仓库内置了面向 Orca Manifest v2 的官方风格 `trusted-worker` 插件 [orca-plugin/](orca-plugin/)，可在 Orca 状态栏左下角紧邻内置用量指标展示 Gemini Web 5 小时/每周用量：

```powershell
# 校验、测试与渲染自检
orca plugin validate .\orca-plugin
orca plugin test .\orca-plugin
orca plugin check .\orca-plugin

# 安装到本机 Orca（首次会打印信任指纹，按提示附带 --approve <fingerprint> 确认安装）
orca plugin install D:\Other\projects\gemini-web-acp\orca-plugin
```

- **状态栏交互**：左侧以紧凑格式显示 `G X% · 周Y%`（适配较窄窗口防截断，并按 5h/周用量自动切换正常/预警/告警色调），悬停展示带 8 格 `▓`/`░` Unicode 进度条的 5h 与每周限额及重置时间，点击立即在右侧栏打开图形化 **Gemini Web Usage** 面板（绿/琥珀/红平滑进度条卡片）并并行触发实时刷新。
- **零配置自动定位**：`gemini-web-acp` 在执行 `doctor` / `usage` / `--acp` 时会自动将当前可执行文件路径记录到 `%LOCALAPPDATA%\gemini-web-acp\config.json`（`binary_path`），插件默认自动读取；亦可在插件设置中覆写 `binaryPath` 与后台轮询间隔 `refreshIntervalMinutes`（默认 5 分钟），并在每次 Agent 轮次结束后防抖自动刷新。
- **Chrome 快捷控制**：面板底部内置「显示 Chrome」与「隐藏 Chrome」按钮，方便随时呼出登录或收起专属 Chrome 窗口。

## 自定义 `selectors.json`（应对 Gemini Web 前端 DOM 更新）

所有 Gemini Web 的 DOM 选择器都已外置化，默认配置见仓库根目录的 [selectors.json](selectors.json)（已编译内嵌为默认值）。

若未来 Gemini Web 改版导致输入框、发送/停止按钮、模型切换菜单或思考时间线匹配失效，无需重新编译二进制：

1. 将仓库中的 `selectors.json` 复制到：
   ```text
   %LOCALAPPDATA%\gemini-web-acp\selectors.json
   ```
   （或通过 `--selectors <path>` 指定任意路径）
2. 按需修改对应字段中的 CSS 选择器列表（按顺序依次回退匹配）：
   - `prompt_input` / `send_button` / `stop_button`
   - `model_picker_button` / `model_menu_items` / `model_aliases`
   - `turn_containers` / `thinking_container` / `thinking_heading` / `thinking_steps` / `thinking_tool_badges` / `thinking_complete_markers`
   - `response_containers` / `streaming_indicators`
   - `auth_url_patterns` / `auth_dom_selectors` / `auth_text_markers`
3. 运行 `gemini-web-acp.exe doctor` 验证是否正常识别。

## Orca 宿主上下文纠偏与每轮 Bridge 唤醒（`workspace-contexts.json`）

云端 Gemini Web（Chat 模式）默认不知道自己处于本地 Orca Worktree 会话中，也默认无本机工具。通过配置 `%LOCALAPPDATA%\gemini-web-acp\workspace-contexts.json`（可参考仓库根目录 [workspace-contexts.example.json](workspace-contexts.example.json)），可以启用**首轮动态宿主纠偏 + 每轮轻量 MCP 唤醒**：

```text
%LOCALAPPDATA%\gemini-web-acp\workspace-contexts.json
```

或通过 `--workspace-contexts <path>` / `GEMINI_WEB_ACP_WORKSPACE_CONTEXTS` 指定路径；也可仅设置 `GEMINI_WEB_ACP_BRIDGE_NODE` / `GEMINI_WEB_ACP_PER_TURN_PREFIX` 作为轻量默认基线（传 `--no-workspace-context` 可全局关闭所有注入）。

### 规则合并与边界行为

- **优先级**：具体路径最长前缀 `rules[]` > 通配规则 `path: "*"` > 全局 `default` > 环境变量基线。未在具体 `rule` 中设置的字段自动继承 `default`；显式设置为空字符串 `""`（例如 `"per_turn_prefix": ""`）表示在该目录关闭该项。
- **模板变量**：`first_turn_prefix`（兼容旧键名 `prefix`）与 `per_turn_prefix` 均支持 `{cwd}` 与 `{bridge_node}` 占位符替换。
- **最小化 `.agents/skills` 索引发现（v0.4 / v0.5）**：当 `inject_orca_host_env` 启用且 `inject_skills_index` 未关闭（默认为 `true`，远程节点规则可通过 `"inject_skills_index": false` 显式关闭）时，扫描 `<cwd>/.agents/skills/*/SKILL.md` 与 `~/.agents/skills/*/SKILL.md`（Bot 模式下额外优先扫描 `<cwd>/skills/*/SKILL.md`；严格 1 层、跳过符号链接/重解析点、以 32 KiB 硬上限仅读取 YAML frontmatter 中的 `name` 与截断至 120 字符的单行 `description`，绝不读取正文；优先级 Bot > Project > Global，上限 25 条），并在首轮 `## Orca host environment` 中附注其为本机路径（可经由本机 Bridge 或 `orca skills get <name>` 按需读取）。
- **自动 Orca Bot 模式（v0.5）**：当 `cwd` 命中 `\.orca\bots\<name>` 或目录同时存在 `bot.json` 与 `SOUL.md` 时自动启用 Bot 模式（可在 `default` 或 `rules` 中通过 `"bot_mode": false|true` 显式覆写）：首轮自动注入 Bot 宿主纠偏、指导模型通过本机 Bridge 执行 `SOUL.md`/`MEMORY.md`/`memory/`/`skills/` 及 `orca bot`/`orca orchestration`/`gh`/`orca linear` 命令、遵守 `NO_REPLY` 等协议，并自动索引 `<cwd>/skills/*/SKILL.md`。
- **跨机开发模式（Bridge 版 `~/.ssh/config`，v0.5）**：支持在 `workspace-contexts.json` 顶层配置 `local_bridge_node` 与 `targets[]`（`alias`、`node_id`、`os`、`default_cwd`、`description` — 严禁存放 IP/密钥/密码），并在项目规则中配置 `target` 与 `remote_cwd`：首轮自动以双层结构清晰隔离 **Remote execution target**（提示长命令优先 `start_job`/`poll_job`，严禁把 Windows `C:\`/`D:\` 路径传给 Linux/WSL/K8s 节点）与 **Local Orca host**，并附带 `Available Bridge targets` 速查目录，方便在任意会话中直接用别名调度远端节点。
- **边界保护**：
  - 用户原文已包含 `per_turn_prefix` 时自动去重，不重复前置；
  - 以 `/` 开头的斜杠控制命令跳过全部前置注入；
  - 纯图片无文本消息不注入多余文字；
  - `sessions.json` 与 `session/load` 回放的 `user_message_chunk` 仅保留用户原始输入，避免污染 Orca 对话历史。
- **安全边界与 Bridge 会话身份透传**：`inject_orca_host_env` 仅通过严格白名单采集非敏感定位与会话身份信息（`ORCA_AGENT_SESSION_ID`、`ORCA_TERMINAL_HANDLE`、`ORCA_CHAT_SCRATCH_DIR`、`ORCA_CLI_COMMAND`），并在首轮上下文中明确给出在外部 Bridge shell（如 `Http Only Sandbox Bridge`）执行 `orca orchestration ...` / `orca bot ...` 时的按命令环境变量注入指引（避免多会话串台或误用 `ORCA_SESSION_ID`）；**严禁**将 `ORCA_AGENT_SESSION_SPAWN_TOKEN`、`ORCA_AGENT_SESSION_TOOL_TOKEN`、`ORCA_AGENT_LAUNCH_TOKEN`、Project Settings Secrets 或其他任意进程环境变量拼入发往云端的 Prompt。
