# gemini-web-acp

将 **Gemini Web (`https://gemini.google.com`)** 封装为标准的 **ACP v1 (Agent Client Protocol) stdio JSON-RPC 2.0 Agent**（Rust 编写），让 **Orca** 可以通过内置的 `Gemini` Agent 槽位直接启动和使用 Gemini Web，就像使用 Codex 或 Antigravity 一样自然。

## 架构概览

```text
Orca (ACP v1 stdio JSON-RPC 2.0)
  │  --acp --approval-mode default
  ▼
gemini-web-acp.exe (Rust)
  ├─ ACP v1 Server        : initialize / session/new / session/set_config_option / session/load / session/prompt / session/cancel
  ├─ Persistent Store     : %LOCALAPPDATA%\gemini-web-acp\sessions\<sessionId>.json (保存会话 URL、模型选择与历史回放)
  ├─ Two-Phase Capture    :
  │    Phase 1 (Thinking) : 监听思考时间线与工具徽章（如 Http Only Sandbox Bridge）→ 增量输出 agent_thought_chunk
  │    Phase 2 (Answer)   : DOM HTML → Clean Markdown，支持流式增量 (stream) 或完结输出 (final) → agent_message_chunk
  └─ Direct CDP Client    : 通过 HTTP /json + WebSocket 直连用户持久化 Chrome，按 sessionId 隔离独立标签页
```

### 核心特性

- **原生兼容 Orca `GEMINI_LAUNCH_SPEC`**：`--version` 返回 `0.68.0 (gemini-web-acp 0.1.0)`，满足版本探测要求；严格保持 `stdout` 仅输出换行分隔的 JSON-RPC 2.0 消息（所有诊断日志仅输出到 `stderr`）。
- **模型选择器集成**：通过 `configOptions` 暴露 `helium`（`Helium - Everyday help`）、`neon`（`Neon - Deeper analysis`，默认）、`carbon`（`Carbon - Code and complex work`），并在发送前尽力切换网页端模型。
- **并发会话隔离**：每个 `sessionId` 绑定独立的 Chrome 标签页，互不串线；自动记录重定向后的 `/app/<chat_id>` 会话链接。
- **安全鉴权处理**：若检测到跳转至 Google 登录页或人机验证（CAPTCHA / Verify it's you），**绝不绕过**，而是直接返回 JSON-RPC 错误码 `401`（Orca 识别为 `authenticationRequired`），提示用户在 Chrome 窗口中手动完成登录或验证。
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

> 若 Gemini Web 会话失效或触发人机验证返回 `401`，`gemini-web-acp` 会自动调用 `show-chrome` 将专属窗口恢复到前台，方便你直接完成登录。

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
| `--default-model <helium\|neon\|carbon>` | `GEMINI_WEB_ACP_DEFAULT_MODEL` | `neon` | 新建会话默认模型 |
| `--selectors <PATH>` | — | 优先读取 `%LOCALAPPDATA%\gemini-web-acp\selectors.json` | 自定义 DOM 选择器配置 |
| `--data-dir <PATH>` | — | `%LOCALAPPDATA%\gemini-web-acp` | 会话与浏览器 profile 存储目录 |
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
