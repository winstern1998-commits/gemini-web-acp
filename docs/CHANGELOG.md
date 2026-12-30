# Changelog

本文件记录 `gemini-web-acp` 各版本的主要功能与修复历史。自 `v26.1226.1` 起采用 **CalVer (`YY.(M)DD.R`)** 版本号规范（如 `26.1226.1` 表示 2026 年 12 月 26 日第 1 个发布版本）。

## [26.1230.2] - 2026-12-30

### Added
- **Turn-1 automatic `<cwd>/GEMINI.md` injection**: Automatically reads `<cwd>/GEMINI.md` (bounded 32 KiB UTF-8 safe read/truncation) and injects it into Turn-1 workspace context, aligning with official Gemini CLI and Orca's native Bot `GEMINI.md` (which compiles Bot rules, `SOUL.md`, and `MEMORY.md`). Supports `inject_gemini_md: false` opt-out, Turn-1-only / slash-command deferral, `acp-tool-free` skip, deduplication, and clean `sessions.json` history.

## [26.1230.1] - 2026-12-30

### Fixed
- **Dual-version Gemini Web thinking & tool timeline**: Added support for newer Angular `<spark-thinking-steps>`, `.thinking-header` (including `aria-label` fallback when inner span is `aria-hidden`), `.steps-list .step-row`, and `mat-icon` tool/completion markers alongside legacy `data-testid` selectors.
- **Post-stop cancel confirmation dialog**: Automatically confirms the Task-mode cancellation modal (`要取消生成回答吗?` -> `是，取消` / `Yes, cancel`) after clicking Stop, with strict guards against dismiss and unrelated/delete dialogs.
- **Dual-version Angular MCP permission cards**: Added detection, response exclusion, and 3-button click handling for newer `gem-banner-description-slot` / `.button-row` / `<gem-button>` confirmation cards (`Don't allow` / `Allow once` / `Always allow` and Chinese equivalents).

## [26.1229.1] - 2026-12-29

- **历史失败回合不再污染 `streaming` / `isGenerating` 状态**：
  - 将流式指示器与生成态判定严格限定在当前最新回合作用域内，避免历史失败回合残留的 DOM 状态持续误判为仍在生成中。
- **Gemini Web 失败卡片秒级 fail-fast**：
  - 强化失败回合检测逻辑，识别 Gemini Web 失败卡片后立即快速失败并结束当前轮次，不再陷入长超时挂起。
- **提交状态判定 `TurnBaseline.is_generating` 对称性修复**：
  - 修复 `TurnBaseline.is_generating` 在提交前后校验中的状态对称性，确保新回合提交确认与生成状态判定一致。
- **上游契约登记与回归测试（`GEMINI-A02`）**：
  - 在 `docs/ORCA_ASSUMPTIONS.md` 中登记 `GEMINI-A02` 假设条目，并新增 `tests/failed_turn_hardening_tests.rs` 及 `tests/submit_prompt_verify_tests.rs` 回归测试覆盖。

## v26.1228.2

- **恢复 Gemini Web 吞掉的 `memory/<topic>.md` 占位符（`normalize_orca_tidy_up_reply`）**：
  - 在 `normalize_orca_tidy_up_reply` 中自动还原被 Gemini Web 误当未知 HTML 标签剥离的 `memory/<topic>.md`（`memory/.md`）占位符，避免在 Orca 记忆整理中产生误导性标题行 diff。
- **Orca Tidy-up 隐藏新增行上限守卫（`augment_orca_tidy_up_prompt`）**：
  - 通过 `augment_orca_tidy_up_prompt` 在 Orca Tidy-up 提示词末尾追加精简的单行格式与行数预算提醒，主动规避 Orca 隐藏的 `added <= removed + 6`（`tidyUpTooManyAdded`）校验上限。
- **更新上游契约假设文档（`docs/ORCA_ASSUMPTIONS.md`）**：
  - 补充更新 `ORCA-A02` 与 `GEMINI-A01` 条目以记录上述占位符剥离与新增行预算约束。

## v26.1228.1

- **Orca `acp-tool-free` 无工具工作区兼容**：
  - 自动识别 Orca `acp-tool-free` 工作区，默认切入轻量 Chat 模式（支持通过 `session/set_config_option` 覆盖），跳过宿主机环境与 MCP 桥接上下文注入，并抑制 `tool_call` 与 `MediaAttachment` 事件发送，避免破坏无工具纯文本会话契约。
- **Orca Memory Tidy-up 缓冲终态交付与标记行边界修复（`normalize_orca_tidy_up_reply`）**：
  - 对 Orca 记忆整理（Tidy-up）会话启用终态缓冲交付，并在输出前执行 `normalize_orca_tidy_up_reply` 恢复 `END MEMORY.md`、`END memory/<topic>.md` 与 `END REPLACED` 标记的独立行边界，兼容 CommonMark 懒续行粘连（含中文及标点边界）、外层代码块包裹以及加粗/反引号包裹的标记格式。
- **上游契约假设登记表（`docs/ORCA_ASSUMPTIONS.md`）**：
  - 新增 `docs/ORCA_ASSUMPTIONS.md` 集中记录全部上游 Orca 与 Gemini Web 耦合假设（`ORCA-A01`–`ORCA-A06`、`GEMINI-A01`），并在源码对应位置补充内联锚点注释及 `README.md` / `docs/GUIDE.md` 索引链接。

## v26.1227.2

- **移动端兼容的静态大图 WebP 压缩（Chrome CDP Canvas）**：
  - 对超过 `2.5 MB` 的静态回复图片通过 Chrome CDP Canvas 自动执行移动端安全 WebP 压缩，降低移动端预览失败与体积超限风险；压缩异常或未达预期时自动 fail-open 回退至 `<= 8 MiB` 原始图片交付链路。
- **超大动图 10 MiB ACP `tool_call` 附件交付与单轮去重**：
  - 对超过 `2.8 MB`（且 `<= 10 MiB`）的动画 GIF / 动态 WebP 图片改用 ACP `tool_call` 附件形式完整交付，避免动图静帧退化或被内联上限截断，并按单轮对话内的 SHA-256 哈希去重，避免重复发送同一动图附件。

## v26.1227.1

- **权威 Orca 活跃标签页解析（`profile-state.db` + `agent-session-domain.db`，完整覆盖场景 A–H）**：
  - `show-chrome` 新增 `--worktree <ID>`（支持具体 worktree ID 或 `"active"`）以及 `--orca-db` / `--orca-profile-db` 只读数据库覆盖选项，直接依据 Orca `profile-state.db` 与 `agent-session-domain.db` 权威解析当前选中的标签页与活跃会话，准确区分 Gemini 已启动对话、首轮进行中（`activated_live_turn`）、未启动会话（`not_started`）、非 Agent 标签页（`not_agent_tab`）与非 Gemini 会话（`non_gemini_session`），彻底消除工作区多聊与跨类型标签页误判；
  - 精简 `orca-plugin`（`v26.1227.1`）侧的本地猜测逻辑，改为直接委托 `show-chrome --worktree <id> --require-target --json` 解析并返回结构化状态（`tabAction`、`resolvedFrom`、`activeProvider`、`foregroundVerified`）。
- **Win32 前台锁可靠突破与 `foreground_verified` 状态回报**：
  - 重构 `src/window_ctrl.rs` 的 Win32 前置激活链路并增加真实前台窗口校验，绕过 `SPI_GETFOREGROUNDLOCKTIMEOUT` 前台锁并将实际校验结果作为 `foreground_verified` 输出至 JSON，防止唤出 Chrome 后再次被最大化 Orca 压回后台。

## v26.1226.5

- **`/usage` 刷新与后台维护临时标签页无感后台打开（CDP `Target.createTarget { background: true }`）**：
  - 在 `CdpClient` 中新增 `create_background_tab`（通过浏览器级 CDP WebSocket 直接发送 `Target.createTarget { url, background: true }`，直连 TCP 绕过系统代理，不激活、不抢占用户当前正在查看的 Chrome 标签页，仅在浏览器级创建失败时回退至常规开页路径），并配套新增不触发前置激活的 `connect_to_resolved_target` 与关闭校验 `close_tab_verified`；
  - `usage` 命令改用后台标签页静默抓取 `/usage`，抓取完成后无论成功、鉴权跳转还是超时均通过 `close_tab_verified` 无条件关闭临时标签页；
  - `watch-deletes` 空闲回收前的裸 `/app` 保活页预建及侧边栏删聊临时维护标签页同步切换至后台开页，彻底消除后台定时任务与额度刷新导致的 Chrome 切页打断。

## v26.1226.4

- **Gemini Web 回复图片内联渲染（网页搜索配图、轮播图 + AI 生成/标注图）**：
  - 在 DOM 抽取（`stripExcluded` / `extractCleanBlocks`）与 Markdown 转换中安全解包 `[data-testid="image-media-container"]` 内的图片 `<button>`，同时继续剔除 `edit-image-button`、下载/更多、轮播翻页与操作栏等按钮 chrome，完整保留图注与原始 DOM 顺序，并将 `ImageGenerationOutput` 的超长多行 prompt `alt` 清洗为单行精简标签；
  - 新增 CDP `Network.loadNetworkResource`（`includeCredentials: true`）+ `IO.read` + 保证 `IO.close` 的资源拉取路径（并直解 `data:image/...;base64,...`），免疫 `lh3.google.com/gg/...` 的 CORS 与 403 限制，严格执行 Orca `8 MiB` 预览上限与图片魔数校验；
  - 新增内容寻址本地媒体缓存 `<data_dir>/media/<sha256>.<ext>`（原子写入、SHA-256 去重、`file:///` URI 编码及 30 天 / 200 MiB 轻量淘汰），并在状态机 Plan A 流式输出中引入有界 `pending_media` 等待保护，避免异步生图阶段过早封块或死锁，同时支持纯图片回复。

## v26.1226.3

- **`watch-deletes` 后台空闲对话标签页自动清理与保活守卫**：
  - 在 `watch-deletes` 守护进程中新增周期性空闲标签页扫描（默认每 `60s` 扫描一次，可通过 `--idle-tab-sweep-secs` 调整，`0` 禁用），自动关闭超过空闲 TTL 的 Gemini 对话标签页（默认 `300s`，支持 CLI `--idle-tab-ttl-secs` > 环境变量 `GEMINI_WEB_ACP_IDLE_TAB_TTL_SECS` > `config.json` `idle_tab_ttl_secs` 优先级覆盖，`0` 禁用）；
  - **单裸 `/app` 保活页守卫**：关闭闲置对话标签页时绝不关闭 `busy` 活跃页或最后一个标签页，并始终保留（或按需预建）1 个裸 `https://gemini.google.com/app` 保活标签页，确保专属 Chrome 后台进程不被浏览器自动退出且新会话可秒级复用；
  - **前台可见自动暂停**：检测到专属 Chrome 窗口处于用户可见/前台状态时自动暂停空闲标签清理，避免打断人工浏览或登录操作。

## v26.1226.2

- **彻底修复 `show-chrome` 唤出 Chrome 约 1 秒后被最大化 Orca 遮挡消失的问题**：
  - 调整 `run_show_chrome` 执行顺序为「解析校验目标 -> 先恢复可见窗口 -> 再激活/打开 CDP 标签页 -> 最终强制前置」，避免在隐藏 `WS_EX_TOOLWINDOW` 状态下执行 `Page.bringToFront`；
  - 加固 Win32 `force_foreground_window` 以突破 `SPI_GETFOREGROUNDLOCKTIMEOUT = 2147483647` 前台锁（`AllowSetForegroundWindow` + `IsIconic` 前置判断 + `ShowWindow` 后重设 `SetWindowPos` + 合成 Alt 轻触配合 `BringWindowToTop` / `SwitchToThisWindow` / `SetForegroundWindow` 并在置前后再清除 `HWND_TOPMOST` + 有界重试验证）；
  - `find_dedicated_browser_pids` 优先采用原生 Win32 `EnumWindows` + `NtQueryInformationProcess`（毫秒级无子进程），PowerShell 兜底补齐 `CREATE_NO_WINDOW`，彻底消除控制台闪窗与延迟。
- **严格非 Gemini 会话守卫与混合 Bot 文件夹识别（`show-chrome --require-target` + `orca-plugin/`）**：
  - `show-chrome` 新增 `--require-target` 标志：未解析到有效 `conversation_url` 时直接退出 0 并返回 `window_shown: false`，不再误弹 Chrome；`load_sessions_readonly` 在 `sessions.json` 存在时以其为权威来源，避免残留旧 `sessions/*.json` 劫持；
  - `orca-plugin/` 在 `agent.status.changed` 中跟踪全量 Agent（含非 Gemini）活跃时间戳：无 Gemini 会话或混合 Bot 文件夹中非 Gemini 会话处于活跃/更近活跃时直接内联提示、不回退 `--cwd` 且不弹出 Chrome；调用 `show-chrome` 始终携带 `--require-target` 并记录结构化日志，同时修复 CDP 异常被误报为非 Gemini 会话的问题（v26.1226.1 QA Minor #3）。
- **严格 `chat_id` 标签页复用、空闲 `/app` 复用、受管账本统一与测试隔离**：
  - `ensure_session_tab` 跨全部实时 `page` 目标按 `chat_id` 严格查重收编（自动关闭同 `chat_id` 多余空闲重复页），新会话/缺失会话优先复用空闲裸 `/app` 页，并机会性保持最多 1 个空闲裸 `/app` 页（绝不关闭 `busy` 页或最后 1 个标签页）；
  - `show-chrome` 打开/复用标签页同步纳入 `ManagedTabStore` 账本与 LRU 回收（聚焦活跃页时保留 `busy: true`）；
  - 全量 CLI 集成测试移除继承的 `GEMINI_WEB_ACP_CDP_URL`，杜绝 `cargo test` 向宿主机 9223 Chrome 泄漏标签页；对齐非 Windows 平台 `query_orca_session_activity_ms` 双表 fail-open 查询（v26.1226.1 QA Minor #4）。

## v26.1226.1

- **版本号切换至 CalVer (`YY.(M)DD.R`)**：Rust CLI（`Cargo.toml`）与 `orca-plugin/` 同步从传统 SemVer（`0.9.5` / `0.7.0`）切换为日历版本号 `26.1226.1`，移除测试中硬编码旧版本号假设，确保两者平滑兼容。
- **一键唤出 Chrome 并跳转当前 Gemini 会话（`show-chrome` + `orca-plugin/`）**：
  - `show-chrome` 新增 `--session <id>`（支持单值与多候选交叉校验 Orca 只读 SQLite 活跃时间）、`--url <url_or_chat_id>`（兼容 `/app/<id>` 与 `/gem/<gem_id>/<id>`）、`--cwd <path>` 回退与 `--json` 结构化输出，通过代理绕过 CDP 激活已打开标签页或新开标签页并可靠前置 Chrome 窗口（严格只读 `config.json` 与 `sessions.json`）。
  - `orca-plugin/` 新增 `workspace:read` 能力、侧栏一键 **「打开当前会话」** 按钮与全局命令 `open-current-session`（`Show Chrome & Open Current Gemini Session`），支持活跃/多聊工作区自动识别与非 Gemini 会话优雅提示。
- **v0.9.5 QA 细节加固**：
  - 修复非 Windows 平台 `src/autostart.rs` 的 `dead_code` 告警；
  - `autostart-launcher.vbs` 改用 UTF-16 LE + BOM (`0xFF, 0xFE`) 编码，完整兼容非 ASCII（如中文）用户名路径；
  - 加固 `autostart-launcher.ps1` 中 `Format-ProcessArgs` 对反斜杠与尾部反斜杠的 `CommandLineToArgvW` 转义规则；
  - `maybe_run_background_sync_deletes` 正确读取 `GEMINI_WEB_ACP_SYNC_DELETE_GRACE_SECS` 环境变量；
  - `doctor`、`sync-deletes --dry-run`、`sync-deletes --history`、`autostart status`、`show-chrome` 等只读命令不再写入或创建 `config.json`。

## v0.9.5

- **短会话即时存在确认与 15s 宽限期**：在 `session/prompt` 写入 `conversation_url` 及回合结束时执行 fail-open 快速只读 SQLite 单行检查，立即持久化 `orca_confirmed_present = true`；将已确认会话的默认删除宽限期从 `300s` 缩短至 `15s`（保留 `--grace-secs` 与 `config.json` 覆盖及全部 fail-closed 安全守卫），并在对账结果中输出 `next_grace_retry_secs`。
- **原生轻量级 `watch-deletes` 守护进程**：新增单二进制子命令 `gemini-web-acp watch-deletes`（支持 `--grace-secs`、`--debounce-ms`、`--fallback-interval-secs`、`--ensure-chrome`、`--background`、`--orca-db`、`--port`），基于 OS 原生目录监听（Windows `ReadDirectoryChangesW`）监控 Orca SQLite 变更，内置单实例锁（`watch-deletes.lock`）、跨进程对账锁（`sync-deletes-run.lock`）、防抖合并、宽限期自动续闹钟（`s + 1` 秒）及 `watch_deletes` 审计触发类型。
- **自包含 `autostart` 子命令**：新增 `gemini-web-acp autostart <install|uninstall|status>`，动态定位当前可执行文件，自动生成静默 `autostart-launcher.vbs` / `autostart-launcher.ps1`（代理绕过 CDP 探测、防节流启动、off-taskbar 校验、512 KiB 日志轮转、无残留封装进程）并幂等管理当前用户 Windows 登录计划任务（默认 `Orca-GeminiWeb-Autostart`）。
- **文档重构**：将 `README.md` 精简为三方架构图与快速上手指南，将深度运维文档与历史变更拆分至 `docs/GUIDE.md` 与 `docs/CHANGELOG.md`。

## v0.9.4

- **持久化删除审计日志与 `--history` 查询**：为 ACP `session/delete`、手动 `sync-deletes` 与后台 `auto_sync_deletes` 增加 UTF-8 NDJSON 持久化审计日志（`sync-deletes.jsonl`，支持跨进程写锁、1 MiB 自动轮转至 `.1`、fail-open 保护，`--dry-run` 与 0 候选空跑不写入），新增只读 `sync-deletes --history [--limit <N>] [--json]`。

## v0.9.3

- **Orca Bridge 会话凭证按命令注入指引**：在 `OrcaHostEnv` 严格白名单中新增非敏感 `ORCA_TERMINAL_HANDLE`（继续严禁透出敏感 Token），Turn-1 上下文明确输出 `ORCA_AGENT_SESSION_ID` 及 PowerShell/bash 按命令注入示例，修复经由 Bridge 执行 `orca orchestration reply` 失败的问题。

## v0.9.2

- **防后台节流与流式尾块截断保护**：将隐藏标签页稳定轮询窗口提升至跨越 Chromium 1000ms 后台节流周期（`DEFAULT_STABLE_POLLS = 10`），新增有界尾部半截特征宽限保护，并在专属 Chrome 启动参数中加入 `--disable-background-timer-throttling`、`--disable-backgrounding-occluded-windows`、`--disable-renderer-backgrounding`。

## v0.9.1

- **MCP 3 按钮确认卡片 `allow_always` 透传与跨轮去重修复**：完整支持 3 按钮确认卡片（`Cancel` / `Allow once` / `Always allow`）的 ACP `allow_always` 透传与网页点击，修复同一会话跨轮弹出相同确认卡片被误判重复跳过的问题。

## v0.9.0

- **Gemini Web 侧边栏同步删除与 Orca 存储对账**：支持 ACP `session/delete` 3 步侧边栏删除，新增 `sync-deletes [--dry-run] [--json] [--grace-secs <SECS>]` 子命令及默认开启的 `auto_sync_deletes` 后台对账。

## v0.8.6

- **多图上传按量就绪等待与提交后防重校验重试**：按图片数量动态扩展附件就绪等待窗口，并增加提交后状态验证与防双重提交（double-submit guard）安全重试。

## v0.8.5

- **Windows ACP 确定性 EOF / 断管退出与防僵尸进程加固**：实现 `stdin` EOF 及 `stdout` 管道断开时的确定性退出与有界清理，同步加固 `scripts/test-acp-mock.ps1`。

## v0.8.4

- **Phase 2 确认卡片排除与回答后迟到思考块抑制**：在最终回答 DOM-to-Markdown 中自动排除交互式确认卡片，并在正文开始输出后抑制迟到 `agent_thought_chunk`。

## v0.8.3

- **ACP 错误码语义修正、活动感知空闲超时与 UTF-8 边界加固**：规范错误码映射（`-32603` 内部/超时、`-32000` `AUTH_REQUIRED`、`-32002` CDP 不可达）；引入活动感知空闲超时（默认 `600s`）与总时长硬上限（默认 `3600s`）；加固多字节 UTF-8 链接解包边界。

## v0.8.2

- **Google Search / 重定向链接自动解包**：在 DOM-to-Markdown 与 `session/load` 历史回放中自动剥离 Google Search / 重定向前缀，还原 `orca://`、`vscode://` 及原始 HTTP(S) 链接。

## v0.8.1

- **Task 模式实时思考与工具步骤流式输出**：支持 Gemini Web Task 模式实时增量推送中间推理与工具调用 `agent_thought_chunk`，完善审批卡片基线对齐与 10 分钟等待超时。

## v0.8.0

- **交互式确认卡片 ↔ Orca 原生审批桥接**：自动拦截网页操作确认卡片并通过标准 ACP 反向 RPC `session/request_permission` 推送到 Orca 原生审批卡片（支持 Confirm / Cancel / Show Chrome）。

## v0.7.0

- **默认开启 Gemini Web `Task` 模式**：新建会话默认切换到 `Task` 模式，支持 `--session-mode <task|chat>`、`config.json` 与 ACP `configOptions.session_mode` 切换。

## v0.6.0

- **Gemini Web 用量监控与 Orca 状态栏插件**：新增 `usage [--json] [--cached]` 子命令及官方 Manifest v2 状态栏插件 `orca-plugin/`。

## v0.5.0

- **免防火墙弹窗端口探测、自动 Bot 模式与跨机 Bridge 节点配置**：改用 Windows `GetExtendedTcpTable` 只读端口探测，支持 Orca Bot 自动识别与 `targets[]` 跨机开发上下文。

## v0.4.0

- **Orca 宿主上下文纠偏与 `.agents/skills` 索引发现**：支持 `workspace-contexts.json` 首轮宿主纠偏、每轮轻量唤醒与安全的 skills frontmatter 索引。

## v0.2.0 – v0.3.0

- **零手动后台拉起、图片附件 / `@file` 透传、受管标签页 LRU 回收与高保真 Markdown 转换**：支持 `launch-chrome --background`、`hide-chrome` / `show-chrome`、多级嵌套列表、真实代码块语言标签与 KaTeX/MathML LaTeX 提取。
