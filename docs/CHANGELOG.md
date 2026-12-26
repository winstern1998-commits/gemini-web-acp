# Changelog

本文件记录 `gemini-web-acp` 各版本的主要功能与修复历史。自 `v26.1226.1` 起采用 **CalVer (`YY.(M)DD.R`)** 版本号规范（如 `26.1226.1` 表示 2026 年 12 月 26 日第 1 个发布版本）。

## Unreleased (CalVer `26.1226.1` 预备)

- **版本号切换至 CalVer (`YY.(M)DD.R`)**：从传统 SemVer (`0.9.x`) 切换为日历版本号 `YY.(M)DD.R`，移除测试中硬编码旧版本号假设，确保 Rust CLI 与 `orca-plugin/` 平滑兼容。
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
