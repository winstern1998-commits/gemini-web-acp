# gemini-web-acp 详细配置与运维指南

本文档收录 `gemini-web-acp` 的环境变量、持久化配置、DOM 选择器覆写、Orca 宿主上下文规则、删除同步机制与排障方法。快速入门请参见仓库根目录 [README.md](../README.md)；所有隐式上游 Orca / Gemini Web 约定与代码锚点请参见 [上游假设登记表（ORCA_ASSUMPTIONS.md）](ORCA_ASSUMPTIONS.md)。

## 1. 启动参数与环境变量完整参考

数据与配置文件默认存放在 `%LOCALAPPDATA%\gemini-web-acp`（可通过 `--data-dir` 或 `GEMINI_WEB_ACP_DATA_DIR` 覆盖）。

| 参数 | 环境变量 | 默认值与优先级 | 说明 |
| --- | --- | --- | --- |
| `--cdp-url <URL>` / `--port <N>` | `GEMINI_WEB_ACP_CDP_URL` | `--port` / `--cdp-url` > 环境变量 > `config.json` (`cdp_url`) > `http://127.0.0.1:9222` | Chrome CDP 地址（`launch-chrome` 会自动写入 `config.json`；`autostart` 默认端口为 `9223`） |
| `--delivery-mode <stream\|final>` | `GEMINI_WEB_ACP_DELIVERY_MODE` | `stream` | `stream` 实时增量流式输出；`final` 等待生成稳定后一次性输出 |
| `--default-model <helium\|neon\|carbon>` | `GEMINI_WEB_ACP_DEFAULT_MODEL` | CLI > Env > `config.json` (`default_model`) > `neon` | 新建会话默认模型 |
| `--session-mode <task\|chat>` | `GEMINI_WEB_ACP_SESSION_MODE` | CLI > Env > `config.json` (`default_session_mode`) > `task` | 新建会话默认对话模式（`Task` 或 `Chat`），同时暴露为 ACP `configOptions.session_mode` |
| `--selectors <PATH>` | — | CLI > `<data_dir>/selectors.json` > 内嵌默认 | 自定义 DOM 选择器配置 |
| `--workspace-contexts <PATH>` | `GEMINI_WEB_ACP_WORKSPACE_CONTEXTS` | 可选 `<data_dir>/workspace-contexts.json` | 全局 `default` 兜底 + 按 `cwd` 最长前缀覆盖的宿主纠偏与每轮前缀配置 |
| `--no-workspace-context` | — | 关闭 | 禁用全部工作区上下文与每轮前缀注入 |
| — | `GEMINI_WEB_ACP_BRIDGE_NODE` / `GEMINI_WEB_ACP_PER_TURN_PREFIX` | 未设置 | 无 `workspace-contexts.json` 时的轻量默认基线 |
| `--data-dir <PATH>` | `GEMINI_WEB_ACP_DATA_DIR` | `%LOCALAPPDATA%\gemini-web-acp` | 会话（`sessions.json`）、受管标签（`managed-tabs.json`）、回复图片本地缓存（`media/`）、配置、审计日志与浏览器 profile 目录 |
| `--no-auto-launch` | `GEMINI_WEB_ACP_AUTO_LAUNCH=0` | 默认启用自动拉起 | 关闭 CDP 不可达时的后台自动拉起 Chrome |
| `--turn-timeout-secs <N>` | `GEMINI_WEB_ACP_TURN_TIMEOUT_SECS` | `3600`（可在 `config.json` 设 `turn_timeout_secs`） | 单轮硬性总时长上限，适配超长 Task 模式工作流 |
| `--turn-idle-timeout-secs <N>` | `GEMINI_WEB_ACP_TURN_IDLE_TIMEOUT_SECS` | `600`（`0` 禁用，可在 `config.json` 设 `turn_idle_timeout_secs`） | 基于活跃度的空闲超时：有新思考/工具/正文或等待确认即续期，超时返回 `-32603` |
| `--max-open-tabs <N>` | `GEMINI_WEB_ACP_MAX_OPEN_TABS` | `6`（可在 `config.json` 设 `max_open_tabs`） | 受管标签页 LRU 上限；按 `chat_id` 严格去重复用、复用空闲 `/app` 页并最多保留 1 个空闲 `/app` 页，超出时仅关闭最旧空闲受管标签 |
| `--idle-tab-ttl-secs <N>` | `GEMINI_WEB_ACP_IDLE_TAB_TTL_SECS` | CLI > Env > `config.json` (`idle_tab_ttl_secs`) > `300`（`0` 禁用） | `watch-deletes` 守护进程自动关闭闲置对话标签页的超时秒数（默认 5 分钟）；仅在 Chrome 隐藏时生效，始终保留 1 个裸 `/app` 保活页 |
| `--idle-tab-sweep-secs <N>` | — | `60`（`0` 禁用） | `watch-deletes` 周期性巡检闲置标签页的间隔秒数 |
| `--auto-sync-deletes` / `--no-auto-sync-deletes` | `GEMINI_WEB_ACP_AUTO_SYNC_DELETES` | 默认启用（可在 `config.json` 设 `auto_sync_deletes`） | ACP 进程内在 `session/new` 与每轮 `session/prompt` 后按 5 分钟跨进程节流后台对账 |
| `--grace-secs <N>` | `GEMINI_WEB_ACP_SYNC_DELETE_GRACE_SECS` | `15`（可在 `config.json` 设 `sync_delete_grace_secs`） | 已确认存在会话从 Orca 移除后的宽限期（秒） |
| `--orca-db <PATH>` | `GEMINI_WEB_ACP_ORCA_DB` | `%APPDATA%\orca\agent-session-domain.db` | 指定 Orca 本地 SQLite 数据库路径 |
| `--mock` | — | 关闭 | 无需 Chrome 的本地模拟自测模式 |

## 2. 删除同步架构、安全守卫与审计日志

### 2.1 三重同步路径

1. **ACP `session/delete` 即时同步**：当客户端显式调用 `session/delete` 时，通过 3 步侧边栏操作（展开菜单 → 点击删除 → 确认对话框）删除对应 Gemini Web 对话并清理本地映射。
2. **原生 `watch-deletes` 守护进程（推荐）**：
   - 使用 OS 原生目录监听（Windows `ReadDirectoryChangesW`）监控 `agent-session-domain.db` 所在目录（过滤 `.db` / `-wal` / `-journal` / `-shm`）。
   - 单实例 OS 排他锁（`watch-deletes.lock`）防止重复运行；与 `auto_sync_deletes` / `sync-deletes` 共用 `sync-deletes-run.lock` 避免并发竞争。
   - **短会话即时确认 + 宽限期自动续闹钟**：`session/prompt` 记录 `conversation_url` / 回合完成时，立即执行一次快速只读单行 SQLite 校验并标记 `orca_confirmed_present = true`；若某会话在 15 秒宽限期内被删除，`watch-deletes` 会自动在剩余宽限秒数 `+ 1s` 后唤醒补删，无需 Orca 再次写库。
   - **内置空闲标签页自动回收（零额外常驻进程）**：复用 `watch-deletes` 同一守护进程，按 `--idle-tab-sweep-secs`（默认 `60s`）周期巡检专属 Chrome：当某对话标签页在回合结束（`busy == false`）后闲置满 `idle_tab_ttl_secs`（默认 `300s` / 5 分钟，`0` 禁用）且浏览器处于隐藏态时自动关闭并清理 `managed-tabs.json`；严格豁免正在生成或等待确认的 `busy: true` 标签页；当 Chrome 被唤出到前台显示（`window-state.json` `hidden == false` 或存在前台可见窗口）时自动暂停清理，隐藏后恢复；关闭前始终确保至少保留 **1 个裸 `https://gemini.google.com/app` 保活标签页**（绝不关闭最后一个标签导致 Chrome 退出），且 `sessions.json` 映射 100% 完整保留，后续续聊直接复用该保活页无缝恢复对话。
3. **手动对账与 ACP 兜底**：`sync-deletes [--dry-run] [--json]` 可随时手动检查/清理；ACP 内置 `auto_sync_deletes` 在未运行守护进程时仍按 5 分钟节流兜底。

### 2.2 Fail-Closed 安全守卫

以下任一条件满足时**绝不删除**远程对话：
- Orca SQLite 数据库无法只读打开或返回 0 条会话；
- 本地记录缺少 `orca_session_id` 或缺少有效的 `/app/<chat_id>` 链接；
- `orca_confirmed_present == false`（从未确认该 ID 真正存在于 Orca DB）；
- 会话当前处于活跃/忙碌状态；
- 距最近活跃时间不足 `grace_secs`（默认 15 秒）；
- 同一 `gemini_chat_id` 仍被另一条存活或受保护会话引用。

### 2.3 持久化审计日志（`sync-deletes.jsonl`）

所有真实删除尝试（触发来源：`acp_session_delete` / `auto_sync_deletes` / `cli_sync_deletes` / `watch_deletes`）均以 UTF-8 NDJSON 格式追加写入 `<data_dir>/sync-deletes.jsonl`：
- `--dry-run` 与 0 候选空跑**不写入**审计日志、不刷屏日志；
- 超过 `1 MiB` 自动轮转覆盖至 `sync-deletes.jsonl.1`；
- 写入失败采用 fail-open 策略，绝不阻塞删除或 ACP 响应。

```powershell
# 演练检查待删会话（只读，不写审计日志）
.\target\release\gemini-web-acp.exe sync-deletes --dry-run --json

# 只读查询最近 50 条删除审计记录
.\target\release\gemini-web-acp.exe sync-deletes --history --limit 50
.\target\release\gemini-web-acp.exe sync-deletes --history --limit 20 --json
```

## 3. 自启服务细节（`autostart`）

`gemini-web-acp autostart install` 在 Windows 上完全自包含，不依赖外部手写脚本：
- 在 `<data_dir>` 生成 `autostart-launcher.vbs`（由 `wscript.exe //B //Nologo` 静默拉起，零黑框闪屏）和 `autostart-launcher.ps1`。
- `autostart-launcher.ps1` 使用 `HttpWebRequest` 显式置 `$req.Proxy = $null` 绕过系统 HTTP 代理探测 `http://127.0.0.1:<port>/json/version`；离线时通过 `ProcessStartInfo`（无 stdio 重定向、`CreateNoWindow = $true`）执行 `launch-chrome --background` 并二次校验 `hide-chrome`，随后按配置拉起 `watch-deletes` 并立即退出，不残留 `wscript`/`powershell` 进程。
- 启动日志写入 `<data_dir>/autostart.log`，超过 `512 KiB` 自动轮转至 `autostart.log.1`。
- 注册当前用户 `AtLogOn` 计划任务（`Interactive` / `Limited`，无需管理员/UAC，电池供电允许启动，无执行时限 `PT0S`），重复执行 `install` 幂等覆盖。

## 4. 自定义 `selectors.json`

所有 Gemini Web 的 DOM 选择器均已外置化（默认内嵌自仓库根目录 [selectors.json](../selectors.json)）。如前端改版导致匹配失效，无需重编二进制：

1. 将 [selectors.json](../selectors.json) 复制到 `%LOCALAPPDATA%\gemini-web-acp\selectors.json`（或通过 `--selectors <path>` 指定）。
2. 按需调整对应字段中的 CSS 选择器列表（按顺序依次回退）：
   - `prompt_input` / `send_button` / `stop_button`
   - `model_picker_button` / `model_menu_items` / `model_aliases`
   - `turn_containers` / `thinking_container` / `thinking_heading` / `thinking_steps` / `thinking_tool_badges` / `thinking_complete_markers`
   - `response_containers` / `reply_image_containers` / `streaming_indicators`
   - `auth_url_patterns` / `auth_dom_selectors` / `auth_text_markers`
   - `sidebar_containers` / 侧边栏删除菜单与确认按钮规则
3. 运行 `gemini-web-acp.exe doctor` 验证识别状态。

## 5. Orca 宿主上下文纠偏与每轮 Bridge 唤醒（`workspace-contexts.json`）

搭配配套 Custom MCP 执行桥接 **[http_only-sandbox-bridge](https://github.com/winstern1998-commits/http_only-sandbox-bridge)**（在 Gemini Web 中配置为 Custom MCP，例如 `@Http Only Sandbox Bridge`）使用时，通过配置 `%LOCALAPPDATA%\gemini-web-acp\workspace-contexts.json`（参考 [workspace-contexts.example.json](../workspace-contexts.example.json)），可为云端 Gemini Web 开启**首轮动态宿主纠偏 + 每轮轻量 MCP 唤醒**，使其能够直接读写本机或远端文件并执行终端命令：

- **匹配优先级**：具体路径最长前缀 `rules[]` > 通配规则 `path: "*"` > 全局 `default` > 环境变量基线。显式设为空字符串 `""`（如 `"per_turn_prefix": ""`）可针对特定目录关闭该项。
- **模板变量**：`first_turn_prefix` 与 `per_turn_prefix` 支持 `{cwd}` 和 `{bridge_node}` 占位符。
- **`.agents/skills` 精简索引**：当 `inject_orca_host_env` 且 `inject_skills_index` 启用（默认 `true`）时，仅 1 层扫描（跳过符号链接、32 KiB 上限、仅提取 YAML frontmatter `name` 与截断 120 字 `description`，上限 25 条），附注为本机路径供按需读取。
- **自动 Orca Bot 模式**：当 `cwd` 命中 `\.orca\bots\<name>` 或同时存在 `bot.json` 与 `SOUL.md` 时自动启用（可通过 `"bot_mode": false|true` 覆写）。
- **跨机开发模式**：支持在顶层定义 `local_bridge_node` 与 `targets[]`（严禁存放 IP/密钥/密码），在项目规则中指定 `target` 与 `remote_cwd`，首轮自动隔离远端节点与本机 Orca 宿主信息。
- **边界与安全保护**：
  - 已有 `per_turn_prefix` 时自动去重；`/` 斜杠命令跳过注入；纯图片无文本消息不注入多余文字；
  - `sessions.json` 与 `session/load` 仅保存用户原文，不污染对话历史；
  - 仅白名单透传非敏感定位信息（`ORCA_AGENT_SESSION_ID`、`ORCA_TERMINAL_HANDLE`、`ORCA_CHAT_SCRATCH_DIR`、`ORCA_CLI_COMMAND`），**严禁**透传 `ORCA_AGENT_SESSION_SPAWN_TOKEN` / `ORCA_AGENT_SESSION_TOOL_TOKEN` / `ORCA_AGENT_LAUNCH_TOKEN` 或任何项目密钥。

## 6. 冒烟测试、用量插件与错误码排障

### 6.1 `--mock` 端到端冒烟测试（无需 Chrome）

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\test-acp-mock.ps1
```

验证 `--version` 输出，并通过 stdio JSON-RPC 依次演练 `initialize`、`session/new`、`session/set_config_option`、`session/prompt`、`session/load` 及 stdin EOF 干净退出（零僵尸进程）。

### 6.2 用量查询、一键打开当前会话与 Orca 插件

```powershell
# 实时抓取 / 机器可读 JSON / 仅读本地缓存
.\target\release\gemini-web-acp.exe usage
.\target\release\gemini-web-acp.exe usage --json
.\target\release\gemini-web-acp.exe usage --cached --json

# 唤出隐藏 Chrome 并直接激活（或新开）指定会话对应的 Gemini Web 标签页（严格只读 sessions.json / config.json）
.\target\release\gemini-web-acp.exe show-chrome --session <orca_session_id_or_internal_id> --require-target --json
.\target\release\gemini-web-acp.exe show-chrome --url https://gemini.google.com/app/<chat_id> --json
.\target\release\gemini-web-acp.exe show-chrome --cwd <workspace_path> --json

# 校验与测试 Orca 状态栏插件
orca plugin validate .\orca-plugin
orca plugin test .\orca-plugin
orca plugin check .\orca-plugin
```

- **`show-chrome` 解析优先级与 `--require-target`**：`--url`（完整 URL 或裸 chat ID，兼容 `/app/<id>` 与 `/gem/<gem_id>/<id>`）> `--session <id>`（优先匹配 `orca_session_id`，其次内部 `session_id`；传入多个 `--session` 候选时会结合 Orca 只读 `agent-session-domain.db` 活跃时间择优）> `--cwd <path>`（按规范化路径匹配最近更新且含 `conversation_url` 的会话）。`sessions.json` 存在时作为实时会话权威来源（不被残留旧 `sessions/*.json` 劫持）。传入 `--require-target` 且未命中有效会话链接时直接返回 `window_shown: false` 而不弹出 Chrome；不传 `--require-target`（如「显示 Chrome」按钮）则无条件恢复并可靠前置窗口。打开/复用标签页同时纳入 `managed-tabs.json` LRU 回收管理。
- **Orca 插件一键「打开当前会话」**：在 `Gemini Web Usage` 右侧栏点击 **「打开当前会话」** 按钮（或在命令面板执行 `Show Chrome & Open Current Gemini Session`），插件结合 `workspace.readContext`、`agents.list`、`agent.status.changed` 全量活跃时间与只读 `sessions.json` 自动判定当前会话：若当前工作区无 Gemini 会话、或混合 Bot 文件夹中当前活跃/最近会话为非 Gemini（如 Antigravity），则直接内联提示且绝不误弹 Chrome；命中 Gemini 会话时通过 `show-chrome --require-target --json` 跳转对应标签页，CDP 异常时直接呈现真实错误。

> `usage` 使用独立 `usage.lock` 锁与原子写入 `usage.json`，通过浏览器级 CDP `Target.createTarget { background: true }` 在后台标签页静默刷新 `/usage`（不打断当前活跃 Chrome 标签页），抓取后无论成功或失败均无条件关闭临时标签页，绝不自动拉起 Chrome。`doctor`、`sync-deletes --dry-run`、`sync-deletes --history`、`autostart status` 与 `show-chrome` 均严格只读，不会创建或修改 `config.json`。

### 6.3 回复图片内联渲染、移动端兼容与本地媒体缓存（`media/`）

Gemini Web 回复中的网页搜索配图（单图 `_Image`、轮播 `_Carousel`）以及 AI 生成/标注图片（`_ImageGenerationOutput`）会自动通过 Chrome CDP `Network.loadNetworkResource`（复用浏览器登录态 Cookie 与缓存、免疫 CORS 限制，单图读取上限 `10 MiB`）拉取字节，并按类型与体积自动分流，确保 **Orca 桌面端与移动端均可稳定渲染**：

- **静态图片自动 WebP 压缩（`> 2.5 MiB`）**：Orca 移动端 `files.readChatImage` 存在约 `2.997 MiB`（`3,142,570` 字节）单图上限。当拉取的静态光栅图（PNG / JPEG / 静态 WebP / 单帧 GIF）超过 `2.5 MiB`（`2,500,000` 字节）时，直接在现有 Chrome 页面内通过 `createImageBitmap` + `OffscreenCanvas`（回退 `canvas`）按画质阶梯（`0.85 → 0.75 → 0.65`）及必要时的长边缩放（`2048px → 1600px`）重编码为 `<= 2.5 MiB` 的 WebP，按内容寻址（`<sha256>.webp`）原子写入 `%LOCALAPPDATA%\gemini-web-acp\media\`（可通过 `--data-dir` 覆盖）并以 `![alt](file:///...)` 内联输出；压缩异常或超时时采用 fail-open 降级（原图 `<= 8 MiB` 时保留原图缓存，不影响桌面端渲染）。
- **超大动图 ACP 附件通道（`> 2.8 MiB` 至 `10 MiB`）**：动图（多帧 GIF / 动画 WebP）在 `<= 2.8 MiB`（`2,800,000` 字节）时直接缓存至 `media/` 并以 `file:///` Markdown 内联显示；超过 `2.8 MiB` 且 `<= 10 MiB` 时，改由 ACP `tool_call` + `tool_call_update`（`content` 图片块）交付，由 Orca 存入 `agent-session-attachments` 并自动启用移动端 **10 MiB 分片流式读取**，同时省略会导致移动端报错的 `file:///` 链接并保留图注（单轮内按 SHA-256 去重，绝不重复发送）。
- **类型校验与缓存淘汰**：严格执行魔数校验（PNG / JPEG / WebP / GIF），自动清洗长 prompt `alt` 文本；单图拉取失败或超过 `10 MiB` 上限时 fail-open 省略图片、保留说明文字且始终关闭 CDP IO 流；缓存目录内置轻量级淘汰策略（默认保留最近 30 天、总上限 200 MiB，超限时按最旧优先自动清理）。

### 6.4 ACP 错误码说明

- **`-32000` (`AUTH_REQUIRED`)**：检测到跳转至 Google 登录页或人机验证（绝不绕过），自动调用 `show-chrome` 唤出专属 Chrome 供用户手动完成登录/验证。
- **`-32002` (`cdp_unreachable`)**：Chrome CDP 端口不可达；可运行 `gemini-web-acp doctor` 或 `launch-chrome` 检查。
- **`-32603` (`Internal error`)**：单轮空闲超时 / 总时长上限超时或其他内部错误。
