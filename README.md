# gemini-web-acp

将你的 **Gemini Web 订阅额度**通过一台专属的后台 Chrome 实例封装为标准 **ACP v1 (Agent Client Protocol) stdio JSON-RPC 2.0 Agent**，让 **Orca** 无需 API Key 即可原生使用 Gemini Web 进行对话、工具审批与任务编排。

## 工作原理与配套架构

```text
+-----------------------------------+
|         Orca (ACP Host)           |  管理对话、Bot 与 Worker；按需通过 stdio 拉起 Agent
+-----------------+-----------------+
                  |  ACP v1 (stdio JSON-RPC 2.0)        [agent-session-domain.db]
                  v                                                 ^
+-----------------------------------+      +------------------------+------------------+
|     gemini-web-acp (--acp)        |      |  gemini-web-acp watch-deletes (可选守护)  |
|  按需启动：翻译 ACP <-> Chrome CDP |      |  监听 Orca SQLite 变更，约 15~20s 同步删聊 |
+-----------------+-----------------+      +------------------------+------------------+
                  |  Chrome DevTools Protocol (127.0.0.1:9223)      |
                  +------------------------+------------------------+
                                           v
                  +-------------------------------------------------+
                  |     Dedicated Chrome (port 9223, 后台常驻)       |
                  |  独立 profile 保存登录态；隐藏于任务栏外执行对话与审批 |
                  +------------------------+------------------------+
                                           |  Gemini Web Custom MCP (推荐配套)
                                           v
                  +-------------------------------------------------+
                  |       http_only-sandbox-bridge (配套组件)        |
                  |  赋予 Gemini Web 读写本机/远端文件与执行命令的能力 |
                  +-------------------------------------------------+
```

- **Orca（ACP 客户端 / 宿主）**：负责对话界面、Bot 与多 Agent 编排，按需通过 stdio 启动 `gemini-web-acp --acp`，并将本地会话元数据持久化到 `agent-session-domain.db`。
- **`gemini-web-acp`（按需 ACP Agent + 可选 `watch-deletes` 守护进程）**：单个 Rust 二进制。对话时按需运行，负责桥接 **Orca ↔ Gemini Web**（ACP JSON-RPC ↔ Chrome CDP）并转发网页端 MCP 审批卡片；可选后台运行轻量级 `watch-deletes` 守护进程，原生监听 Orca SQLite 文件变更并将已删对话同步清理到 Gemini Web。
- **Dedicated Chrome（9223 端口，后台常驻浏览器）**：使用独立用户目录保存 Google 登录态，在任务栏与 Alt+Tab 之外持续运行浏览器轮次与 MCP 确认卡片，不影响日常个人浏览器。
- **配套执行桥接 — [http_only-sandbox-bridge](https://github.com/winstern1998-commits/http_only-sandbox-bridge)（推荐）**：配套的 Custom MCP 执行桥接服务。`gemini-web-acp` 负责打通 **Orca ↔ Gemini Web** 原生对话与审批链路，而 `http_only-sandbox-bridge` 为 Gemini Web 提供本机开发机与远端服务器的文件读写和命令执行能力，将其从纯聊天助手升级为可在 Orca 中落地的完整编码与运维 Agent。

## 核心特性

- **原生 ACP v1 流式体验**：支持实时回复、思考时间线、MCP 2/3 按钮审批卡片（Confirm / Allow always / Cancel / Show Chrome）、多图上传、`@file` 资源透传、`Task`/`Chat` 模式与 `Helium`/`Neon`/`Carbon` 模型切换及历史会话回放。
- **专属 Chrome 生命周期与一键定位会话**：内置 `launch-chrome`、`hide-chrome`、`show-chrome` 与 `doctor`，默认启用防后台节流参数、免防火墙弹窗端口探测、受管标签页 LRU 回收、后台空闲标签自动清理（默认闲置 5 分钟关闭并保留 1 个 `/app` 保活页，前台可见时暂停）与鉴权失效自动唤出窗口；`show-chrome` 支持 `--session` / `--url` / `--cwd` / `--json`，一键唤出隐藏 Chrome 并直接激活或打开对应 Gemini Web 会话标签页。
- **近实时删除同步与审计日志**：会话首轮落盘即校验 Orca 存在状态，确认后默认 `15s` 宽限期；配合原生 `watch-deletes` 守护进程在删除后约 15–20 秒自动清理 Gemini Web 侧边栏，并通过 `sync-deletes --history` 查看 NDJSON 审计历史。
- **开箱即用开机自启**：内置 `autostart install / status / uninstall`，一键生成静默无黑框启动脚本并注册 Windows 登录计划任务，同时拉起 9223 专属 Chrome 与 `watch-deletes`。
- **可选 Orca 用量状态栏插件**：仓库内置 [orca-plugin/](orca-plugin/) 与 `usage` 子命令，在 Orca 左下角实时展示 5 小时 / 每周 Gemini Web 用量，并在侧栏提供一键 **「打开当前会话」** 与 Chrome 显隐快捷操作及全局命令。

## 快速开始

### 1. 编译构建

需要 Rust 工具链（Windows 推荐使用 `x86_64-pc-windows-gnu`）：

```powershell
cargo test
cargo build --release
```

编译产物位于 `target\release\gemini-web-acp.exe`。

### 2. 启动专属 Chrome 并登录一次

```powershell
# 启动独立 profile 的专属 Chrome（推荐使用 9223 端口避免与常规调试端口冲突）
.\target\release\gemini-web-acp.exe launch-chrome --cdp-url http://127.0.0.1:9223
```

在弹出的 Chrome 窗口中正常登录 Google 账号并确认能打开 `https://gemini.google.com/app`（只需登录一次）。登录完成后验证连通性并隐藏窗口：

```powershell
.\target\release\gemini-web-acp.exe doctor
.\target\release\gemini-web-acp.exe hide-chrome
```

### 3. 接入 Orca

1. 打开 Orca：`Settings -> Agents -> Gemini`。
2. 将 `Command` 指向编译产物绝对路径，例如：
   ```text
   <path-to-repo>\target\release\gemini-web-acp.exe
   ```
3. 将 Gemini 会话切换为 **Chat** 模式，即可在 Orca 中新建对话、切换模型与审批工具调用。

### 4. （推荐）配置 Custom MCP 执行桥接

仅接入 `gemini-web-acp` 时 Gemini Web 仅支持对话；如需让其在 Orca 中读写本机或远端文件、执行终端命令，请部署配套组件 **[http_only-sandbox-bridge](https://github.com/winstern1998-commits/http_only-sandbox-bridge)** 并在 Gemini Web 中添加为 Custom MCP，再按 [docs/GUIDE.md](docs/GUIDE.md) 配置 `workspace-contexts.json` 实现每轮自动唤醒与宿主机上下文纠偏。

### 5. （可选）一键配置静默开机自启

自动在 Windows 登录时无黑框拉起专属 Chrome（9223，隐藏于任务栏外）及 `watch-deletes` 守护进程：

```powershell
# 注册开机自启（默认端口 9223、登录延迟 8 秒）
.\target\release\gemini-web-acp.exe autostart install

# 查看计划任务、CDP 连通性与 watch-deletes 运行状态
.\target\release\gemini-web-acp.exe autostart status

# 如需卸载自启任务与生成的启动脚本
.\target\release\gemini-web-acp.exe autostart uninstall
```

### 6. （可选）安装 Orca 状态栏用量插件

```powershell
orca plugin validate .\orca-plugin
orca plugin install <path-to-repo>\orca-plugin
```

## 常用 CLI 速查表

| 命令 | 常用参数 | 说明 |
| --- | --- | --- |
| `gemini-web-acp --acp` | `--cdp-url`, `--default-model`, `--session-mode`, `--delivery-mode`, `--mock` | 启动 ACP v1 stdio JSON-RPC 2.0 服务端（供 Orca 调用） |
| `launch-chrome` | `--cdp-url <URL>`, `--background`, `--chrome-path <PATH>` | 启动独立 profile 的专属 Chrome（防节流），`--background` 就绪后自动隐身 |
| `hide-chrome` / `show-chrome` | `--cdp-url <URL>`, `--session <ID>`, `--url <URL>`, `--cwd <PATH>`, `--require-target`, `--json` | 将专属 Chrome 移出任务栏/Alt+Tab，或随时唤回前置并按 `chat_id` 复用/打开指定 Gemini Web 会话标签页（`--require-target` 无命中时不弹窗） |
| `doctor` | `--cdp-url <URL>`, `--selectors <PATH>` | 诊断 CDP 连通性、Gemini 标签页、登录状态与选择器加载来源 |
| `usage` | `--json`, `--cached` | 抓取 `gemini.google.com/usage` 5h/周用量（永不自动拉起 Chrome） |
| `sync-deletes` | `--dry-run`, `--grace-secs <N>`, `--history`, `--limit <N>`, `--json` | 手动对账清理 Orca 已删会话，或只读查看 `sync-deletes.jsonl` 审计历史 |
| `watch-deletes` | `--grace-secs <15>`, `--debounce-ms <3000>`, `--fallback-interval-secs <300>`, `--idle-tab-ttl-secs <300>`, `--ensure-chrome`, `--background`, `--port <N>` | 单实例常驻守护进程，监听 Orca SQLite 变更自动同步删聊，并周期清理隐藏 Chrome 中的闲置对话标签页（保留 1 个 `/app` 保活页） |
| `autostart install` | `--port <9223>`, `--delay-secs <8>`, `--no-watch-deletes`, `--task-name <NAME>`, `--exe-path <PATH>` | 生成静默 VBS/PS1 启动器并注册当前用户登录计划任务（无需管理员权限） |
| `autostart status` / `uninstall` | `--task-name <NAME>`, `--port <N>`, `--json` | 查询自启任务、CDP 与守护进程状态，或幂等移除任务与启动脚本 |

> 运行 `gemini-web-acp <subcommand> --help` 可查看对应子命令的完整参数说明。

## 进阶文档与配套项目

- [http_only-sandbox-bridge（配套 Custom MCP 执行桥接）](https://github.com/winstern1998-commits/http_only-sandbox-bridge)：为 Gemini Web 提供本机与远端文件读写、命令执行能力，与 `gemini-web-acp` 组合构成完整的编码/运维 Agent 链路。
- [详细配置与运维指南（docs/GUIDE.md）](docs/GUIDE.md)：环境变量优先级、自定义 `selectors.json`、`workspace-contexts.json`（宿主机纠偏 / Bot 模式 / 跨机 Bridge 节点）、删除同步安全边界、冒烟测试与排障。
- [上游假设与耦合点登记表（docs/ORCA_ASSUMPTIONS.md）](docs/ORCA_ASSUMPTIONS.md)：系统记录 `gemini-web-acp` 依赖的 Orca 与 Gemini Web 隐式上游约定（`acp-tool-free`、Memory Tidy-up、SQLite schema、移动端图片上限、DOM 渲染规则等）、代码锚点与漂移核验方法。
- [版本变更历史（docs/CHANGELOG.md）](docs/CHANGELOG.md)：v0.2 至今及自 `v26.1226.1` 起的 CalVer（`YY.(M)DD.R`）完整特性演进记录。
- [Orca 用量状态栏插件（orca-plugin/）](orca-plugin/)：插件源码、校验与安装说明。
