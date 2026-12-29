# Upstream Orca & Gemini Web Assumptions Registry

This registry tracks every implicit upstream assumption and coupling point between `gemini-web-acp`, **Orca** (Desktop & Mobile ACP host), and **Gemini Web** (browser DOM & CommonMark rendering).

Whenever a feature or compatibility workaround depends on an undocumented or version-sensitive upstream detail, add or update an entry here with a stable ID and reference it in code using `// Assumption: <ID> (see docs/ORCA_ASSUMPTIONS.md)`.

## Summary Matrix

| ID | Upstream Component | Verified Scope | Primary Code Anchors | Failure Mode on Drift |
| --- | --- | --- | --- | --- |
| `ORCA-A01` | Orca `acp-tool-free` runner | Desktop/Mobile background tool-free ACP runs | `src/workspace_context.rs`, `src/acp.rs` | Run aborted by Orca `toolFree` guard on `tool_call` / `tool_call_update`; wasted Task quota |
| `ORCA-A02` | Orca Memory Tidy-up parser & validator | Background memory consolidation prompt, reply parser & `+6` line cap | `src/workspace_context.rs`, `src/acp.rs` | `tidyUpNoDraft` (`null` parsed draft) or `tidyUpTooManyAdded` (`added.length > removed.length + 6`) |
| `ORCA-A03` | Orca SQLite persistence | `profile-state.db` & `agent-session-domain.db` schemas | `src/sync_deletes.rs`, `src/window_ctrl.rs` | `show-chrome` active-tab miss; `watch-deletes` / `sync-deletes` fails closed (skips cleanup) |
| `ORCA-A04` | Orca Mobile & Desktop image pipeline | `files.readChatImage` (~2.997 MiB) & `agent-session-attachments` (10 MiB) | `src/media_cache.rs`, `src/acp.rs` | Mobile image load error (>4 MiB JSON-RPC frame) or broken oversized animated GIF/WebP |
| `ORCA-A05` | Orca Host Env & Bot Workspace | `ORCA_AGENT_SESSION_ID` env vars & `.orca/bots/<name>` layout | `src/workspace_context.rs` | Missing session ID in Bridge CLI calls; Bot mode not auto-detected |
| `ORCA-A06` | Orca Plugin Host & CLI contract | `orca-plugin/orca-plugin.json` & `show-chrome --worktree` | `orca-plugin/orca-plugin.json`, `orca-plugin/src/worker.ts`, `src/cli.rs` | Plugin fails `orca plugin validate` or toolbar action cannot resolve active worktree tab |
| `GEMINI-A01` | Gemini Web DOM & CommonMark | Lazy list continuation, `<topic>` tag stripping, HTML tag structure, CSS selectors | `src/markdown.rs`, `src/workspace_context.rs`, `src/selectors.rs`, `selectors.json` | Soft newlines collapsed before `END ...`; `<topic>` stripped (`memory/.md`); selector miss during capture |
| `GEMINI-A02` | Gemini Web Turn Status & Inline Failure DOM | `section[data-test-id='model-response']` `data-turn-status` lifecycle (`settled` vs `failed`/`error`/`cancelled`/`aborted`) & `response-failure-inline-card` | `selectors.json`, `src/selectors.rs`, `src/gemini_web.rs`, `src/state_machine.rs` | Historical failed turn poisons global `streaming_indicators` (`is_generating=true` forever), causing submit false-positives, tail truncation, or 600s hangs |

---

## Detailed Entries

### ORCA-A01 — Orca `acp-tool-free` Isolated Run Directory & `toolFree` Guard

- **ID**: `ORCA-A01`
- **Upstream Component & Verified Scope**: Orca ACP runner (`acp-tool-free` isolated background sessions, verified against Orca Desktop/Mobile ACP v1 host).
- **Exact Implicit Premise**:
  1. Orca launches tool-free background ACP runs (such as Memory Tidy-up) with `session/new` `cwd` pointing inside a dedicated directory containing a path segment named `acp-tool-free` (e.g. `.../acp-tool-free/run-xxxxxx`).
  2. Orca enforces a `toolFree` guard that immediately aborts the run if the ACP agent emits any `session/update` with `sessionUpdate: "tool_call"` or `"tool_call_update"` (or triggers tool permission requests).
  3. Tool-free runs do not need heavy `Task` mode or Bridge/Bot host-env prompt injection (`@Http Only Sandbox Bridge`), and run faster and more reliably in lightweight `SessionMode::Chat`.
- **Code Anchors**:
  - `src/workspace_context.rs`: `is_orca_tool_free_cwd`, `WorkspaceContextsConfig::resolve_for_cwd`
  - `src/acp.rs`: `session/new` (defaults `SessionMode::Chat` unless overridden via `session/set_config_option`), `AcpServer::handle_prompt` (skips workspace context injection; suppresses `CaptureEvent::MediaAttachment` and confirmation `tool_call` / `session/request_permission` notifications), `AcpServer::run_mock_prompt`
- **Failure Mode if Upstream Changes**:
  - If Orca renames the `acp-tool-free` directory segment or passes a different signal (e.g. a dedicated `session/new` capability/flag), `is_orca_tool_free_cwd` will return `false`, causing background runs to default back to `Task` mode, inject Bridge context, and risk triggering `tool_call` aborts.
- **How to Verify / Detect Drift**:
  - Inspect `sessions.json` after an Orca background Tidy-up run to confirm the recorded `cwd` still contains an `acp-tool-free` segment and `session_mode` is `"chat"`.
  - Run `cargo test --test tidy_up_and_tool_free_tests`.

---

### ORCA-A02 — Orca Memory Tidy-up Prompt Prefix, Strict Line-by-Line Block Parser & `+6` Added-Line Cap

- **ID**: `ORCA-A02`
- **Upstream Component & Verified Scope**: Orca Memory maintenance (Tidy-up) prompt template, reply parser, and diff validator.
- **Exact Implicit Premise**:
  1. Orca's Tidy-up prompt begins with `Tidy-up: tidy your memory` and instructs the model to emit plain-text blocks delimited by `BEGIN <target>` and `END <target>` (targets: `MEMORY.md`, `memory/<topic>.md`, `REPLACED`) or the literal sentinel `MEMORY.md unchanged`.
  2. Orca's parser matches closing markers strictly by full line (`line.trim() === "END " + name`) and only parses the final assembled assistant reply after `session/prompt` completes.
  3. Orca's Tidy-up validator enforces an undocumented net-added-lines cap: `added.length <= removed.length + 6` (rejecting drafts exceeding this bound with `tidyUpTooManyAdded`, even though Orca's own prompt does not mention the `+6` limit). Because a mutated header line (`memory/<topic>.md` -> `memory/.md`, see `GEMINI-A01`) counts as 1 spurious added line, adding 6 facts on a fresh bot becomes `1 + 6 = 7 > 6` and fails.
  4. Because Gemini Web's CommonMark renderer can fold `END MEMORY.md` onto the tail of the preceding list item or strip `<topic>` (see `GEMINI-A01`), or wrap markers in Markdown emphasis/code fences, Tidy-up turns must append a concise formatting/budget reminder (`augment_orca_tidy_up_prompt`), buffer in `DeliveryMode::Final`, and run `normalize_orca_tidy_up_reply` before emitting a single clean `agent_message_chunk`.
- **Code Anchors**:
  - `src/workspace_context.rs`: `is_orca_tidy_up_prompt`, `ORCA_TIDY_UP_FORMATTING_NOTE`, `augment_orca_tidy_up_prompt`, `looks_like_orca_tidy_up_reply`, `normalize_orca_tidy_up_reply`, `restore_swallowed_topic_placeholder`
  - `src/acp.rs`: `AcpServer::handle_prompt` (applies `augment_orca_tidy_up_prompt` on Tidy-up turns only; forces `DeliveryMode::Final` buffering and post-generation normalization on Tidy-up / `acp-tool-free` turns)
- **Failure Mode if Upstream Changes**:
  - If Orca changes the Tidy-up prompt prefix or adds new block target namespaces beyond `MEMORY.md`, `REPLACED`, and `memory/<slug>.md`, `is_orca_tidy_up_prompt` or `is_valid_tidy_up_target` may miss normalization, causing Orca to fail parsing with `tidyUpNoDraft` (`null`).
  - If Orca lowers the `added.length <= removed.length + 6` cap further, `ORCA_TIDY_UP_FORMATTING_NOTE` may need its budget guidance tightened to avoid `tidyUpTooManyAdded`.
- **How to Verify / Detect Drift**:
  - Trigger a Memory Tidy-up in Orca and check whether Orca accepts the drafted `MEMORY.md` without `tidyUpNoDraft` or `tidyUpTooManyAdded`.
  - Run `cargo test --test tidy_up_and_tool_free_tests`.

---

### ORCA-A03 — Orca `profile-state.db` & `agent-session-domain.db` SQLite Schemas

- **ID**: `ORCA-A03`
- **Upstream Component & Verified Scope**: Orca local SQLite databases under `%APPDATA%\orca` (or platform equivalent): `orca-profile-index.json`, `profiles/<activeProfileId>/profile-state.db`, and `agent-session-domain.db`.
- **Exact Implicit Premise**:
  1. `orca-profile-index.json` stores `activeProfileId` (defaulting to `"local-default"`), pointing to `profiles/<activeProfileId>/profile-state.db`.
  2. `profile-state.db` stores active worktree / active tab state under the `workspaceSession` domain (`activeWorktreeId`, tab session IDs).
  3. `agent-session-domain.db` contains:
     - `agent_session_records` with `session_id`, `adopted_native_id`, and `record_json` (`$.provider`, `$.providerHandleChain[#-1].handle.*`);
     - `journal_chat_state` with `session_id` and `last_activity_at` (used for real chat activity ranking instead of `record_json.updatedAt`, which is continuously bumped by ACP lease renewals).
  4. All reads are strictly read-only (`SQLITE_OPEN_READONLY` / fail-closed) so `gemini-web-acp` never locks or mutates Orca's databases.
- **Code Anchors**:
  - `src/sync_deletes.rs`: `resolve_orca_db_path`, `resolve_orca_profile_db_path`, `query_orca_active_tab`, `query_orca_session_record`, `query_orca_session_activity_ms`
  - `src/window_ctrl.rs`: `match_session_for_orca_active_tab`, `resolve_show_target_from_candidates`
- **Failure Mode if Upstream Changes**:
  - If Orca renames tables, columns, or JSON paths in `agent-session-domain.db` or `profile-state.db`:
    - `sync-deletes` / `watch-deletes` fails closed (refuses to delete Gemini Web chats rather than risking false deletions);
    - `show-chrome --worktree` falls back or returns no matched target (`window_shown: false` with `--require-target`).
- **How to Verify / Detect Drift**:
  - Run `gemini-web-acp sync-deletes --dry-run --json` and `gemini-web-acp show-chrome --worktree active --require-target --json` against a live Orca instance and inspect for SQLite query errors.
  - Run `cargo test --test sync_deletes_tests --test show_chrome_and_hardening_tests`.

---

### ORCA-A04 — Orca Mobile `files.readChatImage` Cap & `agent-session-attachments` 10 MiB Channel

- **ID**: `ORCA-A04`
- **Upstream Component & Verified Scope**: Orca Desktop (50 MiB local file preview) vs. Orca Mobile (`files.readChatImage` single-frame JSON-RPC limit and `agent-session-attachments` chunked reader).
- **Exact Implicit Premise**:
  1. Orca Mobile reads inline `file:///` Markdown images via `files.readChatImage`, which carries base64 inside a single ~4 MiB JSON-RPC frame (~2.997 MiB / `3,142,570` bytes raw binary cap, no chunking).
  2. Static raster images > 2.5 MiB (`MOBILE_SAFE_STATIC_IMAGE_BYTES = 2_500_000`) are re-encoded in-browser to WebP `<= 2.5 MiB` so both Desktop and Mobile render them inline.
  3. Animated GIF/WebP images `<= 2.8 MiB` (`MOBILE_SAFE_ANIMATED_FILE_BYTES = 2_800_000`) are delivered inline via `file:///`; oversized animated images `> 2.8 MiB` and `<= 10 MiB` (`MAX_ANIMATED_ATTACHMENT_BYTES`) are instead delivered as ACP `tool_call` + `tool_call_update` image content blocks so Orca stores them in `agent-session-attachments` and streams them to Mobile in chunks (except in `acp-tool-free` sessions, where `ORCA-A01` suppresses `tool_call`).
- **Code Anchors**:
  - `src/media_cache.rs`: `MOBILE_SAFE_STATIC_IMAGE_BYTES`, `MOBILE_SAFE_ANIMATED_FILE_BYTES`, `MAX_STATIC_IMAGE_BYTES`, `MAX_ANIMATED_ATTACHMENT_BYTES`
  - `src/acp.rs`: `build_media_attachment_tool_call_notification`, `build_media_attachment_tool_call_update_notification`
- **Failure Mode if Upstream Changes**:
  - If Orca Mobile lowers the `files.readChatImage` frame cap, inline `file:///` images near 2.5–2.8 MiB will fail to load on Mobile.
  - If Orca changes the ACP `tool_call_update` `content[].content` image block schema or lowers the 10 MiB `agent-session-attachments` limit, oversized animated attachments will fail to render.
- **How to Verify / Detect Drift**:
  - Test rendering a >3 MiB generated image and a >3 MiB animated GIF/WebP on Orca Mobile.
  - Run `cargo test --test mobile_image_compat_tests --test reply_image_render_tests`.

---

### ORCA-A05 — Orca Host Environment Variables & Bot Workspace Layout

- **ID**: `ORCA-A05`
- **Upstream Component & Verified Scope**: Orca process spawn environment for ACP agents and Orca Bot workspace directory structure.
- **Exact Implicit Premise**:
  1. Orca injects non-sensitive session routing environment variables into the ACP agent process: `ORCA_AGENT_SESSION_ID`, `ORCA_TERMINAL_HANDLE`, `ORCA_CHAT_SCRATCH_DIR`, `ORCA_CLI_COMMAND`, and `ORCA_STRUCTURED_SESSION`. (Sensitive tokens such as `ORCA_AGENT_SESSION_SPAWN_TOKEN`, `ORCA_AGENT_SESSION_TOOL_TOKEN`, and `ORCA_AGENT_LAUNCH_TOKEN` are strictly never read or forwarded.)
  2. Orca Bot workspaces live under `.../.orca/bots/<name>` and/or contain both `bot.json` and `SOUL.md` at workspace root.
- **Code Anchors**:
  - `src/workspace_context.rs`: `OrcaHostEnv::from_lookup`, `is_orca_bot_workspace`, `append_whitelisted_orca_env_lines`
- **Failure Mode if Upstream Changes**:
  - If Orca renames `ORCA_AGENT_SESSION_ID` or `ORCA_TERMINAL_HANDLE`, Bridge shells will lack the correct env vars when invoking `orca orchestration ...` or `orca bot ...`.
  - If Orca moves Bot workspaces outside `.orca/bots/<name>` and renames `bot.json`/`SOUL.md`, automatic Bot mode detection will not trigger unless overridden in `workspace-contexts.json`.
- **How to Verify / Detect Drift**:
  - Run `cargo test --test v04_orca_bridge_context_tests --test v05_bot_and_cross_machine_tests`.

---

### ORCA-A06 — Orca Plugin Manifest & CLI Integration

- **ID**: `ORCA-A06`
- **Upstream Component & Verified Scope**: Orca plugin runtime (`orca-plugin/orca-plugin.json`, worker APIs) and CLI bridge (`show-chrome --worktree`, `usage --json`).
- **Exact Implicit Premise**:
  1. `orca-plugin/orca-plugin.json` conforms to Orca's plugin manifest schema (worker entry point, commands, status-bar/panel contribution points, permissions).
  2. The plugin worker invokes `gemini-web-acp` CLI subcommands (`usage --json`, `show-chrome --worktree <id> --require-target --json`, `hide-chrome`) and parses their JSON output.
- **Code Anchors**:
  - `orca-plugin/orca-plugin.json`, `orca-plugin/src/worker.ts`, `orca-plugin/src/protocol.ts`
  - `src/cli.rs` (`ShowChromeArgs`, `UsageArgs`), `src/window_ctrl.rs`
- **Failure Mode if Upstream Changes**:
  - Orca plugin manifest schema changes cause `orca plugin validate ./orca-plugin` or plugin activation to fail.
  - Changes in Orca's worker context APIs (`workspace.readContext`, `agents.list`) break active-session resolution in the status bar / panel.
- **How to Verify / Detect Drift**:
  - Run `orca plugin validate ./orca-plugin`, `orca plugin test ./orca-plugin`, and `orca plugin check ./orca-plugin`.

---

### GEMINI-A01 — Gemini Web CommonMark DOM Rendering & Selector Stability

- **ID**: `GEMINI-A01`
- **Upstream Component & Verified Scope**: `https://gemini.google.com/app` web client Markdown-to-HTML renderer and DOM structure.
- **Exact Implicit Premise**:
  1. **CommonMark lazy list continuation**: When Gemini outputs a Markdown bullet list (`- ...`) followed immediately by `END MEMORY.md` without an intervening blank line, Gemini Web's CommonMark parser treats `END MEMORY.md` as a lazy continuation line inside the last `<li><p>`. When `html_to_markdown` collapses soft whitespace inside `<p>` to spaces, `END MEMORY.md` is glued onto the end of the bullet line (`- ... END MEMORY.md`). This is mitigated for Tidy-up runs by `normalize_orca_tidy_up_reply` (`ORCA-A02`).
  2. **Stripped unescaped HTML-like placeholders (`<topic>`)**: When Gemini outputs unescaped angle-bracket placeholders such as `memory/<topic>.md` (from Orca's default `MEMORY.md` header `One line per fact, newest first. Longer notes go in memory/<topic>.md.`), Gemini Web's Markdown-to-DOM renderer treats `<topic>` as an unknown raw HTML tag and strips it, yielding `memory/.md` in the DOM. This is mitigated for Tidy-up replies by `restore_swallowed_topic_placeholder` inside `normalize_orca_tidy_up_reply`.
  3. **HTML-to-Markdown conversion**: `src/markdown.rs` maps Gemini Web DOM nodes (`<code-block>`, `[data-testid="code-block"]`, KaTeX `data-math`/`<annotation>`, reply image `<button>` wrappers, `<p>`, `<li>`, `<br>`, tables) back to clean Markdown while stripping UI chrome buttons.
  4. **DOM selectors**: Input box, send/stop buttons, model picker, thinking steps, confirmation cards, and sidebar delete controls rely on fallback CSS selector chains externalized in `selectors.json` / `src/selectors.rs`.
- **Code Anchors**:
  - `src/markdown.rs`: `html_to_markdown`, `render_element`
  - `src/workspace_context.rs`: `restore_swallowed_topic_placeholder`
  - `src/selectors.rs`, `selectors.json`
- **Failure Mode if Upstream Changes**:
  - Gemini Web frontend redesigns can change `data-testid` / class names or wrap content in new custom elements, causing `doctor` or response/thinking capture to degrade until `selectors.json` or `src/markdown.rs` is updated.
- **How to Verify / Detect Drift**:
  - Run `gemini-web-acp doctor` against a live logged-in Chrome tab to verify selector matches.
  - Run `cargo test --test markdown_tests --test cli_and_selectors_tests`.

---

### GEMINI-A02 — Gemini Web `data-turn-status` Lifecycle, Inline Failure Cards & Turn-Scoped Streaming Indicators

- **ID**: `GEMINI-A02`
- **Upstream Component & Verified Scope**: `https://gemini.google.com/app` web client turn container (`section[data-test-id='model-response']`) status attributes and inline failure card DOM.
- **Exact Implicit Premise**:
  1. **Terminal vs. active `data-turn-status` values**: Gemini Web marks completed response turns with `data-turn-status="settled"`, and leaves failed/offline/backend-error turns permanently in the conversation DOM with terminal non-settled statuses (`failed`, `error`, `cancelled`, `aborted`). A failed turn also renders an inline error card (`[data-testid='response-failure-inline-card']`) containing a human-readable message (`[data-testid='response-failure-inline-message']`, e.g. `"Can't reach Gemini."`).
  2. **Empty `data-model-response-turn-id` on failed turns**: On failed turns, `data-model-response-turn-id` may be the empty string `""`, requiring fallback to `data-ve-uid` (treating `""` as `null` identically in `read_turn_baseline`, `probe_submit_state`, and `capture_dom_snapshot`).
  3. **Turn-scoped streaming indicator filtering**: Global `streaming_indicators` selectors must exclude all terminal statuses (`settled`, `failed`, `error`, `cancelled`, `aborted`), and in-page JS (`findActiveStreamingIndicator`) must additionally ignore any indicator inside a terminal turn, inside a turn containing `response-failure-inline-card`, or belonging to a historical turn container other than the active `newTurn` (protecting users even if they have a stale custom `selectors.json` override on disk).
  4. **Fail-fast inline error detection**: When `newTurn` enters `data-turn-status="failed"` / `"error"` or renders `response-failure-inline-card` without an active stop button, `capture_dom_snapshot` reports `turnError` with `isGenerating = false` and `ResponseCaptureMachine` fails fast (`StepOutcome::Failed`) after `DEFAULT_TURN_ERROR_CONFIRM_POLLS` consecutive non-generating polls instead of hanging until the 600s turn timeout.
- **Code Anchors**:
  - `selectors.json`, `src/selectors.rs`: `streaming_indicators` / `default_streaming_indicators`
  - `src/gemini_web.rs`: `TURN_STATUS_AND_STREAMING_HELPER_JS`, `build_read_turn_baseline_expr`, `build_probe_submit_state_expr`, `build_capture_dom_snapshot_expr`, `is_prompt_submitted`, `should_retry_submit`
  - `src/state_machine.rs`: `DomSnapshot::turn_error`, `StepOutcome::Failed`, `DEFAULT_TURN_ERROR_CONFIRM_POLLS`, `ResponseCaptureMachine::step`
- **Failure Mode if Upstream Changes**:
  - If Gemini Web introduces a new terminal `data-turn-status` string (beyond `settled`/`failed`/`error`/`cancelled`/`aborted`) without a `response-failure-inline-card`, historical turns with that status could match `:not(...)` selectors or set `turnNotSettled = true`, causing `is_generating` to stay `true`.
  - If Gemini Web renames `response-failure-inline-card` / `response-failure-inline-message`, `turnError` falls back to `"Gemini Web turn failed"` when `data-turn-status` is `failed`/`error`, or waits until timeout if `data-turn-status` is absent.
- **How to Verify / Detect Drift**:
  - Inspect `section[data-test-id='model-response']` attributes in Chrome DevTools after simulating an offline/failed turn on `https://gemini.google.com/app`.
  - Run `cargo test --test failed_turn_hardening_tests --test submit_prompt_verify_tests`.
