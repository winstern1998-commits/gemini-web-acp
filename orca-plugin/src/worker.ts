import { execFile } from 'node:child_process'
import { existsSync, readFileSync } from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import type { OrcaWorkerApi } from 'orca/worker'
import { formatStatusBarDisplay } from './format'
import type {
  ChromeControlAction,
  ChromeControlResult,
  OpenCurrentSessionResult,
  ShowChromeTabAction,
  UsageSnapshot,
  UsageState
} from './protocol'

const STORAGE_KEY = 'usageState'
const PLUGIN_ID = 'gemini-web-usage'
const DEFAULT_PLUGIN_KEY = `local.${PLUGIN_ID}`
const STATUS_BAR_ID = 'gemini-web-usage'
const PANEL_ID = 'usage'
const DEFAULT_REFRESH_MINUTES = 5
const AGENT_EVENT_COOLDOWN_MS = 60_000
const INITIAL_REFRESH_DELAY_MS = 1_500
const OPEN_PANEL_TIMEOUT_MS = 8_000
const USAGE_COMMAND_TIMEOUT_MS = 30_000

export type CommandExecResult = {
  stdout: string
  stderr: string
  exitCode: number
}

export type CommandRunner = (
  file: string,
  args: string[],
  signal?: AbortSignal,
  timeoutMs?: number
) => Promise<CommandExecResult>

function defaultCommandRunner(
  file: string,
  args: string[],
  signal?: AbortSignal,
  timeoutMs: number = USAGE_COMMAND_TIMEOUT_MS
): Promise<CommandExecResult> {
  return new Promise((resolve, reject) => {
    const child = execFile(
      file,
      args,
      {
        windowsHide: true,
        timeout: timeoutMs,
        maxBuffer: 1024 * 1024,
        signal
      },
      (err, stdout, stderr) => {
        if (err && (err as NodeJS.ErrnoException).code === 'ABORT_ERR') {
          reject(err)
          return
        }
        const exitCode =
          err && typeof (err as { code?: unknown }).code === 'number'
            ? ((err as { code: number }).code ?? 1)
            : err
              ? 1
              : 0
        resolve({
          stdout: String(stdout ?? ''),
          stderr: String(stderr ?? (err ? err.message : '')),
          exitCode
        })
      }
    )
    child.on('error', () => {
      // Handled via execFile callback
    })
  })
}

let activeRunner: CommandRunner = defaultCommandRunner

/** Test hook to inject a mock CLI runner without spawning real processes. */
export function setCommandRunner(runner: CommandRunner | null): void {
  activeRunner = runner ?? defaultCommandRunner
}

export function defaultDataDir(): string {
  const localAppData = process.env.LOCALAPPDATA?.trim()
  if (localAppData) {
    return path.join(localAppData, 'gemini-web-acp')
  }
  return path.join(os.homedir(), '.gemini-web-acp')
}

export function resolveBinaryPath(
  settingPath: string,
  dataDir: string = defaultDataDir(),
  pluginRoot?: string
): string {
  const explicit = settingPath.trim()
  if (explicit && existsSync(explicit)) {
    return explicit
  }

  try {
    const cfgPath = path.join(dataDir, 'config.json')
    if (existsSync(cfgPath)) {
      const cfg = JSON.parse(readFileSync(cfgPath, 'utf8')) as { binary_path?: string }
      const saved = cfg.binary_path?.trim()
      if (saved && existsSync(saved)) {
        return saved
      }
    }
  } catch {
    // Ignore malformed config.json and fall through
  }

  const baseDir =
    pluginRoot ??
    (() => {
      try {
        return path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
      } catch {
        return process.cwd()
      }
    })()

  const relativeExe = path.resolve(baseDir, '..', 'target', 'release', 'gemini-web-acp.exe')
  if (existsSync(relativeExe)) {
    return relativeExe
  }

  return explicit || 'gemini-web-acp'
}

/**
 * Resolve the executable path for the `orca` CLI without invoking a `.cmd` shim directly via
 * `execFile` (Node 20+ rejects `.cmd` without `shell: true` with EINVAL on Windows).
 */
export function resolveOrcaCliPath(
  env: NodeJS.ProcessEnv = process.env,
  execPath: string = process.execPath,
  platform: NodeJS.Platform = process.platform
): string {
  const envCmd = env.ORCA_CLI_COMMAND?.trim()
  if (envCmd) {
    if (platform === 'win32' && /\.(?:cmd|bat)$/i.test(envCmd)) {
      const siblingExe = path.join(path.dirname(envCmd), 'orca.exe')
      if (existsSync(siblingExe)) {
        return siblingExe
      }
    }
    if (existsSync(envCmd) || !path.isAbsolute(envCmd)) {
      return envCmd
    }
  }

  if (platform === 'win32') {
    const rawPath = env.PATH || env.Path || ''
    for (const dir of rawPath.split(path.delimiter)) {
      const trimmed = dir.trim().replace(/^"|"$/g, '')
      if (!trimmed) {
        continue
      }
      const candidate = path.join(trimmed, 'orca.exe')
      if (existsSync(candidate)) {
        return candidate
      }
    }

    const execDir = path.dirname(execPath)
    const knownCandidates = [
      path.join(execDir, 'resources', 'bin', 'orca.exe'),
      path.resolve(execDir, '..', 'resources', 'bin', 'orca.exe'),
      path.resolve(execDir, '..', '..', 'resources', 'bin', 'orca.exe')
    ]
    const localAppData = env.LOCALAPPDATA?.trim()
    if (localAppData) {
      knownCandidates.push(
        path.join(localAppData, 'Programs', 'Orca', 'resources', 'bin', 'orca.exe'),
        path.join(localAppData, 'orca', 'app', 'resources', 'bin', 'orca.exe')
      )
    }
    for (const candidate of knownCandidates) {
      if (candidate && existsSync(candidate)) {
        return candidate
      }
    }
    return 'orca.exe'
  }

  return 'orca'
}

export function readCachedUsageFile(dataDir: string = defaultDataDir()): UsageSnapshot | null {
  try {
    const usagePath = path.join(dataDir, 'usage.json')
    if (!existsSync(usagePath)) {
      return null
    }
    const parsed = JSON.parse(readFileSync(usagePath, 'utf8')) as UsageSnapshot
    if (typeof parsed.fetched_at_ms === 'number') {
      return parsed
    }
  } catch {
    // Ignore unreadable cache file
  }
  return null
}

export type LocalSessionEntry = {
  session_id: string
  orca_session_id?: string | null
  cwd?: string
  conversation_url?: string | null
  updated_at_secs?: number
}

/**
 * Strictly read-only loader for `<dataDir>/sessions.json`.
 * Indexes records by both `orca_session_id` and internal `session_id` (fail-open).
 */
export function readLocalSessionsMap(
  dataDir: string = defaultDataDir()
): Map<string, LocalSessionEntry> {
  const map = new Map<string, LocalSessionEntry>()
  try {
    const sessionsPath = path.join(dataDir, 'sessions.json')
    if (!existsSync(sessionsPath)) {
      return map
    }
    const raw = JSON.parse(readFileSync(sessionsPath, 'utf8')) as {
      sessions?: Record<string, LocalSessionEntry>
    }
    const entries = raw?.sessions ? Object.values(raw.sessions) : []
    for (const rec of entries) {
      if (!rec || typeof rec.session_id !== 'string') {
        continue
      }
      map.set(rec.session_id, rec)
      const orcaId = rec.orca_session_id?.trim()
      if (orcaId) {
        const existing = map.get(orcaId)
        if (
          !existing ||
          (Boolean(rec.conversation_url?.trim()) && !existing.conversation_url?.trim()) ||
          (rec.updated_at_secs ?? 0) > (existing.updated_at_secs ?? 0)
        ) {
          map.set(orcaId, rec)
        }
      }
    }
  } catch {
    // Fail-open: never block show-chrome on malformed or missing sessions.json
  }
  return map
}

export type FocusedAgentInfo = {
  terminalId: string | null
  title: string | null
  agent: string | null
  state: 'working' | 'blocked' | 'waiting' | 'done'
  stateStartedAt: number
  sessionId?: string | null
}

export type HistorySessionInfo = {
  sessionId: string
  agent: string
  updatedAt: number
  running?: boolean
}

export type GeminiSessionSelection = {
  sessionId: string | null
  /** Ranked candidate Gemini session IDs (more than one when multiple `done` Gemini sessions exist). */
  candidateSessionIds: string[]
  hasGeminiAgents: boolean
  hasNonGeminiAgents: boolean
  /** True when a mixed workspace is currently dominated by an active or more-recent non-Gemini agent. */
  nonGeminiDominant: boolean
  /** Concise decision label for diagnostic logging. */
  reason: string
}

function isActiveAgentState(state: FocusedAgentInfo['state']): boolean {
  return state === 'working' || state === 'waiting' || state === 'blocked'
}

/**
 * Pick the best Gemini session from the focused workspace's `agents.list` output.
 *
 * Non-Gemini guard (pure & mixed Bot workspaces):
 * - If 0 Gemini agents exist -> returns null with `hasGeminiAgents: false` (do NOT fall back to `--cwd`).
 * - In mixed workspaces (both Gemini and non-Gemini agents): if any non-Gemini agent is currently
 *   active (`working`/`waiting`/`blocked`) while all Gemini agents are `done`, OR if the most
 *   recently active agent is non-Gemini while no Gemini agent is actively running -> marks
 *   `nonGeminiDominant: true` so the caller does NOT hijack an older Gemini chat or pop Chrome.
 *
 * Resolution priority among `agent === 'gemini'` entries with a non-empty `sessionId`:
 * 1. Active state (`working` / `waiting` / `blocked`) over `done`.
 * 2. Matched entry in `sessions.json` with a non-empty `conversation_url`.
 * 3. Highest recent activity timestamp across:
 *    - Orca `agent.listSessions` `updatedAt` (backed by `agent-session-domain.db`)
 *    - `agent.status.changed` `receivedAt` tracked in memory (for both sessionId and terminalId)
 *    - `sessions.json` `updated_at_secs * 1000`
 *    - `agents.list` `stateStartedAt`
 * 4. Position in `workspace.readContext().terminals` as final tie-breaker.
 */
export function selectBestGeminiSession(
  agents: readonly FocusedAgentInfo[],
  terminals: readonly { id: string; title?: string }[],
  historySessions: readonly HistorySessionInfo[],
  localSessions: ReadonlyMap<string, LocalSessionEntry>,
  recentActivityMs: ReadonlyMap<string, number>
): GeminiSessionSelection {
  const nonGeminiAgents = agents.filter(
    (a) => typeof a.agent === 'string' && a.agent.trim() !== '' && a.agent.toLowerCase() !== 'gemini'
  )
  const hasNonGeminiAgents = nonGeminiAgents.length > 0

  const geminiAgents = agents.filter(
    (a) => typeof a.agent === 'string' && a.agent.toLowerCase() === 'gemini'
  )
  const hasGeminiAgents = geminiAgents.length > 0

  if (!hasGeminiAgents) {
    return {
      sessionId: null,
      candidateSessionIds: [],
      hasGeminiAgents: false,
      hasNonGeminiAgents,
      nonGeminiDominant: hasNonGeminiAgents,
      reason: hasNonGeminiAgents ? 'only-non-gemini-agents' : 'no-gemini-agents'
    }
  }

  const terminalOrder = new Map<string, number>()
  terminals.forEach((t, idx) => {
    if (t?.id) {
      terminalOrder.set(t.id, idx)
    }
  })

  const historyUpdatedAt = new Map<string, number>()
  for (const h of historySessions) {
    if (h?.sessionId && typeof h.updatedAt === 'number') {
      const prev = historyUpdatedAt.get(h.sessionId) ?? 0
      if (h.updatedAt > prev) {
        historyUpdatedAt.set(h.sessionId, h.updatedAt)
      }
    }
  }

  const agentActivityMs = (a: FocusedAgentInfo, local?: LocalSessionEntry): number => {
    const sid = typeof a.sessionId === 'string' ? a.sessionId.trim() : ''
    const tidKey = a.terminalId ? `terminal:${a.terminalId}` : ''
    return Math.max(
      sid ? (historyUpdatedAt.get(sid) ?? 0) : 0,
      sid ? (recentActivityMs.get(sid) ?? 0) : 0,
      tidKey ? (recentActivityMs.get(tidKey) ?? 0) : 0,
      (local?.updated_at_secs ?? 0) * 1000,
      typeof a.stateStartedAt === 'number' && Number.isFinite(a.stateStartedAt)
        ? a.stateStartedAt
        : 0
    )
  }

  const geminiCandidates = geminiAgents.filter(
    (a) => typeof a.sessionId === 'string' && a.sessionId.trim() !== ''
  )

  type Scored = {
    sessionId: string
    activeTier: number
    hasUrl: number
    activityMs: number
    terminalIdx: number
  }

  const scored: Scored[] = geminiCandidates.map((a) => {
    const sid = a.sessionId!.trim()
    const local = localSessions.get(sid)
    const activeTier = isActiveAgentState(a.state) ? 1 : 0
    const hasUrl = local?.conversation_url && local.conversation_url.trim() !== '' ? 1 : 0
    const activityMs = agentActivityMs(a, local)
    const terminalIdx =
      a.terminalId && terminalOrder.has(a.terminalId) ? (terminalOrder.get(a.terminalId) ?? -1) : -1
    return { sessionId: sid, activeTier, hasUrl, activityMs, terminalIdx }
  })

  // Mixed-workspace dominance check: prevent hijacking an older `done` Gemini session while
  // viewing an active or more recently active non-Gemini chat (e.g. Antigravity in a Bot folder).
  if (hasNonGeminiAgents) {
    const anyGeminiActive = geminiAgents.some((a) => isActiveAgentState(a.state))
    const anyNonGeminiActive = nonGeminiAgents.some((a) => isActiveAgentState(a.state))
    if (anyNonGeminiActive && !anyGeminiActive) {
      return {
        sessionId: null,
        candidateSessionIds: [],
        hasGeminiAgents: true,
        hasNonGeminiAgents: true,
        nonGeminiDominant: true,
        reason: 'mixed-non-gemini-active'
      }
    }
    if (!anyGeminiActive) {
      const nonGeminiMaxActivityMs = Math.max(
        0,
        ...nonGeminiAgents.map((a) => agentActivityMs(a))
      )
      const geminiMaxActivityMs = Math.max(
        0,
        ...geminiAgents.map((a) => {
          const sid = typeof a.sessionId === 'string' ? a.sessionId.trim() : ''
          return agentActivityMs(a, sid ? localSessions.get(sid) : undefined)
        })
      )
      if (nonGeminiMaxActivityMs > geminiMaxActivityMs) {
        return {
          sessionId: null,
          candidateSessionIds: [],
          hasGeminiAgents: true,
          hasNonGeminiAgents: true,
          nonGeminiDominant: true,
          reason: 'mixed-non-gemini-more-recent'
        }
      }
    }
  }

  if (scored.length === 0) {
    return {
      sessionId: null,
      candidateSessionIds: [],
      hasGeminiAgents: true,
      hasNonGeminiAgents,
      nonGeminiDominant: false,
      reason: 'gemini-missing-session-id'
    }
  }

  scored.sort((a, b) => {
    if (b.activeTier !== a.activeTier) return b.activeTier - a.activeTier
    if (b.hasUrl !== a.hasUrl) return b.hasUrl - a.hasUrl
    if (b.activityMs !== a.activityMs) return b.activityMs - a.activityMs
    return b.terminalIdx - a.terminalIdx
  })

  // If the top candidate is actively working/waiting/blocked, target it exclusively;
  // if all Gemini candidates are `done` (e.g. multi-chat Bot folder), pass all ranked
  // candidates so `gemini-web-acp show-chrome` can also cross-check Orca's SQLite DB.
  const topActive = scored[0]?.activeTier === 1
  const candidateSessionIds = topActive
    ? [scored[0].sessionId]
    : Array.from(new Set(scored.map((s) => s.sessionId)))

  return {
    sessionId: scored[0]?.sessionId ?? null,
    candidateSessionIds,
    hasGeminiAgents: true,
    hasNonGeminiAgents,
    nonGeminiDominant: false,
    reason: topActive ? 'gemini-active' : 'gemini-done-ranked'
  }
}

type CliShowChromeJson = {
  ok?: boolean
  window_shown?: boolean
  matched_session_id?: string | null
  orca_session_id?: string | null
  conversation_url?: string | null
  tab_action?: ShowChromeTabAction
  message?: string
}

function parseShowChromeJson(stdout: string): CliShowChromeJson | null {
  const trimmed = stdout.trim()
  if (!trimmed) {
    return null
  }
  try {
    const parsed = JSON.parse(trimmed) as CliShowChromeJson
    if (typeof parsed === 'object' && parsed !== null && typeof parsed.ok === 'boolean') {
      return parsed
    }
  } catch {
    return null
  }
  return null
}

function isShowChromeCdpError(parsed: CliShowChromeJson): boolean {
  if (parsed.tab_action !== 'none') {
    return false
  }
  const msg = parsed.message ?? ''
  return (
    /\bcdp\s*error\b/i.test(msg) ||
    Boolean(parsed.conversation_url && parsed.conversation_url.trim() !== '')
  )
}

function formatOpenCurrentSessionMessage(
  parsed: CliShowChromeJson,
  context: { hasGeminiSessionId: boolean; hasNonGeminiAgents: boolean }
): string {
  if (!parsed.ok) {
    return parsed.message || '显示 Chrome 失败'
  }
  const shown = Boolean(parsed.window_shown)
  switch (parsed.tab_action) {
    case 'activated':
      return '已跳转当前会话标签页'
    case 'opened':
      return '已在新标签页打开当前会话'
    case 'no_conversation_url':
      return shown
        ? '当前会话尚未生成 Gemini 网页链接，已显示 Chrome'
        : '当前会话尚未生成 Gemini 网页链接，未弹出 Chrome（发一条消息后再试，或点「显示 Chrome」）'
    case 'not_found':
      if (!shown) {
        return context.hasGeminiSessionId
          ? '未找到当前 Gemini 会话映射，未弹出 Chrome（如需查看后台浏览器，请点「显示 Chrome」）'
          : '当前不是 Gemini Web 会话（如需查看后台浏览器，请点「显示 Chrome」）'
      }
      if (!context.hasGeminiSessionId) {
        return '当前不是 Gemini Web 会话（如需查看后台浏览器，请点「显示 Chrome」）'
      }
      return '未找到当前会话映射，已显示 Chrome'
    case 'none':
    default:
      // QA Minor #3: never misreport a CDP failure as a non-Gemini session
      if (isShowChromeCdpError(parsed)) {
        return `Chrome CDP 连接异常，无法切换标签页：${parsed.message || '请确认专属 Chrome 已在调试端口运行'}`
      }
      if (!shown) {
        return '未找到当前 Gemini 会话，未弹出 Chrome（如需查看后台浏览器，请点「显示 Chrome」）'
      }
      return '已显示专属 Chrome 窗口'
  }
}

function isUsageState(value: unknown): value is UsageState {
  return (
    typeof value === 'object' &&
    value !== null &&
    'snapshot' in value &&
    'refreshing' in value
  )
}

function hasAnyUsageMetric(snapshot: UsageSnapshot | null | undefined): boolean {
  return Boolean(snapshot?.current_usage || snapshot?.weekly_limit)
}

function parseUsageJsonOutput(stdout: string): UsageSnapshot | null {
  const trimmed = stdout.trim()
  if (!trimmed) {
    return null
  }
  try {
    const parsed = JSON.parse(trimmed) as UsageSnapshot
    if (typeof parsed.fetched_at_ms === 'number') {
      return parsed
    }
  } catch {
    return null
  }
  return null
}

function isAbortError(err: unknown, signal?: AbortSignal): boolean {
  if (signal?.aborted) {
    return true
  }
  if (!err || typeof err !== 'object') {
    return false
  }
  const code = (err as { code?: unknown }).code
  const name = (err as { name?: unknown }).name
  return code === 'ABORT_ERR' || name === 'AbortError'
}

let periodicTimer: ReturnType<typeof setInterval> | null = null
let initialTimer: ReturnType<typeof setTimeout> | null = null
let agentDebounceTimer: ReturnType<typeof setTimeout> | null = null
let activeAbort: AbortController | null = null
let shutdownAbort: AbortController | null = null
let cachedPluginKey: string | null = null
let isDeactivating = false

function clearTimersAndAbort(): void {
  if (periodicTimer) {
    clearInterval(periodicTimer)
    periodicTimer = null
  }
  if (initialTimer) {
    clearTimeout(initialTimer)
    initialTimer = null
  }
  if (agentDebounceTimer) {
    clearTimeout(agentDebounceTimer)
    agentDebounceTimer = null
  }
  if (activeAbort) {
    activeAbort.abort()
    activeAbort = null
  }
  if (shutdownAbort) {
    shutdownAbort.abort()
    shutdownAbort = null
  }
}

export default async function activate(orca: OrcaWorkerApi): Promise<void> {
  isDeactivating = false
  clearTimersAndAbort()
  const workerShutdown = new AbortController()
  shutdownAbort = workerShutdown

  const runtimeKey = (orca as { pluginKey?: unknown }).pluginKey
  cachedPluginKey =
    typeof runtimeKey === 'string' && runtimeKey.trim() ? runtimeKey.trim() : DEFAULT_PLUGIN_KEY

  let state: UsageState = {
    snapshot: null,
    refreshing: false,
    lastError: null,
    binaryPath: null
  }
  let inflightRefresh: Promise<UsageState> | null = null
  let lastRefreshCompletedAt = 0
  const recentSessionActivity = new Map<string, number>()

  async function readSettings(): Promise<{ binaryPath: string; refreshIntervalMinutes: number }> {
    let settingBin = ''
    let intervalMins = DEFAULT_REFRESH_MINUTES
    try {
      const rawBin = await orca.settings.get('binaryPath')
      if (typeof rawBin === 'string') {
        settingBin = rawBin
      }
      const rawInterval = await orca.settings.get('refreshIntervalMinutes')
      if (typeof rawInterval === 'number' && Number.isFinite(rawInterval)) {
        intervalMins = Math.min(60, Math.max(1, Math.round(rawInterval)))
      }
    } catch {
      // Fall back to defaults
    }
    return {
      binaryPath: resolveBinaryPath(settingBin),
      refreshIntervalMinutes: intervalMins
    }
  }

  async function publishState(persist = true): Promise<void> {
    if (isDeactivating) {
      return
    }
    const display = formatStatusBarDisplay(state)
    try {
      await orca.host.call('statusBar.update', {
        id: STATUS_BAR_ID,
        icon: 'gauge',
        text: display.text,
        tone: display.tone,
        tooltip: display.tooltip,
        visible: true
      })
    } catch (err) {
      if (!isDeactivating) {
        orca.log(`statusBar.update skipped: ${err instanceof Error ? err.message : String(err)}`)
      }
    }

    if (persist && !isDeactivating) {
      try {
        await orca.storage.set(STORAGE_KEY, state)
      } catch {
        // Ignore transient storage errors
      }
    }
    if (!isDeactivating) {
      orca.panels.post('usage.updated', state)
    }
  }

  async function refreshUsage(reason: string): Promise<UsageState> {
    if (inflightRefresh) {
      return inflightRefresh
    }

    inflightRefresh = (async () => {
      const cfg = await readSettings()
      if (isDeactivating) {
        return state
      }
      state = {
        ...state,
        refreshing: true,
        binaryPath: cfg.binaryPath
      }
      await publishState(false)

      const controller = new AbortController()
      activeAbort = controller

      try {
        const res = await activeRunner(
          cfg.binaryPath,
          ['usage', '--json'],
          controller.signal,
          USAGE_COMMAND_TIMEOUT_MS
        )
        if (isDeactivating || controller.signal.aborted) {
          return state
        }
        const parsed = parseUsageJsonOutput(res.stdout)
        if (parsed) {
          // QA Minor #2: if offline/error snapshot has no metrics at all, preserve previously
          // hydrated metrics (marked stale) instead of wiping them out with nulls.
          if (!hasAnyUsageMetric(parsed) && hasAnyUsageMetric(state.snapshot)) {
            const errMsg =
              parsed.error ?? (res.stderr.trim() || 'Chrome CDP 不可达，当前显示缓存数据')
            state = {
              snapshot: {
                ...state.snapshot!,
                stale: true,
                error: errMsg
              },
              refreshing: false,
              lastError: errMsg,
              binaryPath: cfg.binaryPath
            }
          } else {
            state = {
              snapshot: parsed,
              refreshing: false,
              lastError: parsed.error ?? null,
              binaryPath: cfg.binaryPath
            }
          }
        } else {
          const errMsg =
            res.stderr.trim() || `gemini-web-acp usage exited with code ${res.exitCode}`
          state = {
            snapshot: hasAnyUsageMetric(state.snapshot)
              ? { ...state.snapshot!, stale: true, error: errMsg }
              : state.snapshot,
            refreshing: false,
            lastError: errMsg,
            binaryPath: cfg.binaryPath
          }
        }
        lastRefreshCompletedAt = Date.now()
        orca.log(
          `refresh(${reason}) done: cur=${state.snapshot?.current_usage?.percent ?? '--'}% wk=${state.snapshot?.weekly_limit?.percent ?? '--'}% stale=${state.snapshot?.stale ?? true}`
        )
      } catch (err) {
        // QA Minor #1: do NOT write deactivate() abort errors into lastError or storage.
        if (isDeactivating || isAbortError(err, controller.signal)) {
          state = {
            ...state,
            refreshing: false
          }
          return state
        }
        const msg = err instanceof Error ? err.message : String(err)
        state = {
          snapshot: hasAnyUsageMetric(state.snapshot)
            ? { ...state.snapshot!, stale: true, error: msg }
            : state.snapshot,
          refreshing: false,
          lastError: msg,
          binaryPath: cfg.binaryPath
        }
        orca.log(`refresh(${reason}) failed: ${msg}`)
      } finally {
        if (activeAbort === controller) {
          activeAbort = null
        }
        inflightRefresh = null
      }

      if (!isDeactivating) {
        await publishState(true)
      }
      return state
    })()

    return inflightRefresh
  }

  async function discoverPluginKey(orcaCli: string, signal?: AbortSignal): Promise<string | null> {
    if (isDeactivating || signal?.aborted) {
      return null
    }
    try {
      const listed = await activeRunner(orcaCli, ['plugin', 'list'], signal, OPEN_PANEL_TIMEOUT_MS)
      if (isDeactivating || signal?.aborted || listed.exitCode !== 0) {
        return null
      }
      const match = listed.stdout
        .split(/\r?\n/)
        .map((line) => line.trim().split(/\s+/)[0] ?? '')
        .find((key) => key === PLUGIN_ID || key.endsWith(`.${PLUGIN_ID}`))
      return match || null
    } catch {
      return null
    }
  }

  async function openDetailsPanel(): Promise<void> {
    if (isDeactivating || workerShutdown.signal.aborted) {
      return
    }
    const orcaCli = resolveOrcaCliPath()
    const targetKey = cachedPluginKey || DEFAULT_PLUGIN_KEY
    const signal = workerShutdown.signal
    try {
      const res = await activeRunner(
        orcaCli,
        ['plugin', 'open', targetKey, '--panel', PANEL_ID],
        signal,
        OPEN_PANEL_TIMEOUT_MS
      )
      if (isDeactivating || signal.aborted || res.exitCode === 0) {
        return
      }

      const detail = (res.stderr || res.stdout).trim()
      if (/no_workspace|no workspace/i.test(detail)) {
        orca.log(`open panel skipped (no workspace focused): ${detail}`)
        return
      }

      // If the plugin is installed under a non-local publisher prefix, discover once and retry
      const discovered = await discoverPluginKey(orcaCli, signal)
      if (isDeactivating || signal.aborted) {
        return
      }
      if (discovered && discovered !== targetKey) {
        cachedPluginKey = discovered
        const retry = await activeRunner(
          orcaCli,
          ['plugin', 'open', discovered, '--panel', PANEL_ID],
          signal,
          OPEN_PANEL_TIMEOUT_MS
        )
        if (isDeactivating || signal.aborted || retry.exitCode === 0) {
          return
        }
        const retryDetail = (retry.stderr || retry.stdout).trim()
        orca.log(`open panel failed (exit ${retry.exitCode}): ${retryDetail || 'unknown error'}`)
        return
      }

      orca.log(
        `open panel failed via ${orcaCli} (exit ${res.exitCode}): ${detail || 'unknown error'}`
      )
    } catch (err) {
      if (isDeactivating || isAbortError(err, signal)) {
        return
      }
      orca.log(
        `open panel failed via ${orcaCli}: ${err instanceof Error ? err.message : String(err)}`
      )
    }
  }

  async function runChromeControl(action: ChromeControlAction): Promise<ChromeControlResult> {
    const cfg = await readSettings()
    const subcmd = action === 'show' ? 'show-chrome' : 'hide-chrome'
    try {
      const res = await activeRunner(cfg.binaryPath, [subcmd], undefined, 15_000)
      const output = (res.stdout || res.stderr).trim()
      if (res.exitCode === 0) {
        return {
          ok: true,
          message:
            output ||
            (action === 'show' ? '已恢复显示专属 Chrome 窗口' : '已将专属 Chrome 隐藏到任务栏外')
        }
      }
      return {
        ok: false,
        message: output || `${subcmd} 执行失败 (exit ${res.exitCode})`
      }
    } catch (err) {
      return {
        ok: false,
        message: err instanceof Error ? err.message : String(err)
      }
    }
  }

  async function openCurrentSession(): Promise<OpenCurrentSessionResult> {
    const cfg = await readSettings()

    // 1. Read focused workspace context & agents
    let workspaceCtx: {
      workspaceId?: string
      branch: string
      displayName: string
      terminals: { id: string; title?: string }[]
    } | null = null
    try {
      workspaceCtx = await orca.host.call('workspace.readContext')
    } catch (err) {
      orca.log(
        `openCurrentSession: workspace.readContext failed: ${err instanceof Error ? err.message : String(err)}`
      )
    }

    let focusedAgents: FocusedAgentInfo[] = []
    let agentsListOk = false
    try {
      const listed = await orca.host.call('agents.list')
      if (Array.isArray(listed?.agents)) {
        focusedAgents = listed.agents
        agentsListOk = true
      }
    } catch (err) {
      orca.log(
        `openCurrentSession: agents.list failed: ${err instanceof Error ? err.message : String(err)}`
      )
    }

    // 2. Optionally cross-check Orca's Agent Session History only if `history:read` is granted
    let historySessions: HistorySessionInfo[] = []
    const granted = Array.isArray(orca.grantedCapabilities) ? orca.grantedCapabilities : []
    if (granted.includes('history:read') && orca.host.has('agent.listSessions')) {
      try {
        const params = workspaceCtx?.workspaceId
          ? { workspaceId: workspaceCtx.workspaceId, limit: 50 }
          : { limit: 50 }
        const hist = await orca.host.call('agent.listSessions', params)
        if (Array.isArray(hist?.sessions)) {
          historySessions = hist.sessions
        }
      } catch (err) {
        orca.log(
          `openCurrentSession: agent.listSessions skipped: ${err instanceof Error ? err.message : String(err)}`
        )
      }
    }

    // 3. Cross-check against local sessions.json (strictly read-only)
    const localSessions = readLocalSessionsMap()
    const selection = selectBestGeminiSession(
      focusedAgents,
      workspaceCtx?.terminals ?? [],
      historySessions,
      localSessions,
      recentSessionActivity
    )

    // Strict non-Gemini session guard: do NOT fall back to historical --cwd or pop Chrome
    if (agentsListOk && !selection.hasGeminiAgents) {
      orca.log(
        `openCurrentSession: decision=${selection.reason} agents=${focusedAgents.length} cli=skipped window_shown=false tab_action=not_found`
      )
      return {
        ok: true,
        windowShown: false,
        tabAction: 'not_found',
        message: '当前不是 Gemini Web 会话（如需查看后台浏览器，请点「显示 Chrome」）'
      }
    }

    if (agentsListOk && selection.nonGeminiDominant) {
      orca.log(
        `openCurrentSession: decision=${selection.reason} agents=${focusedAgents.length} cli=skipped window_shown=false tab_action=not_found`
      )
      return {
        ok: true,
        windowShown: false,
        tabAction: 'not_found',
        message:
          '当前活跃会话为非 Gemini 会话，未弹出 Chrome（切到 Gemini 会话后再点，或点「显示 Chrome」）'
      }
    }

    if (agentsListOk && selection.hasGeminiAgents && selection.candidateSessionIds.length === 0) {
      orca.log(
        `openCurrentSession: decision=${selection.reason} agents=${focusedAgents.length} cli=skipped window_shown=false tab_action=no_conversation_url`
      )
      return {
        ok: true,
        windowShown: false,
        tabAction: 'no_conversation_url',
        message: '当前会话尚未生成 Gemini 网页链接，未弹出 Chrome（发一条消息后再试，或点「显示 Chrome」）'
      }
    }

    // 4. Resolve workspace path from workspace.list() for --cwd fallback when needed
    let workspacePath: string | null = null
    if (workspaceCtx?.workspaceId) {
      try {
        const wsList = await orca.host.call('workspace.list')
        const matchedWs = wsList?.workspaces?.find((w) => w.id === workspaceCtx?.workspaceId)
        if (matchedWs?.path && matchedWs.path.trim()) {
          workspacePath = matchedWs.path.trim()
        }
      } catch (err) {
        orca.log(
          `openCurrentSession: workspace.list skipped: ${err instanceof Error ? err.message : String(err)}`
        )
      }
    }

    const cliArgs: string[] = ['show-chrome']
    if (selection.candidateSessionIds.length > 0) {
      for (const sid of selection.candidateSessionIds) {
        cliArgs.push('--session', sid)
      }
      if (workspacePath) {
        cliArgs.push('--cwd', workspacePath)
      }
    } else if (!agentsListOk && workspacePath) {
      cliArgs.push('--cwd', workspacePath)
    } else {
      orca.log(
        `openCurrentSession: decision=no-target-and-no-cwd cli=skipped window_shown=false tab_action=not_found`
      )
      return {
        ok: true,
        windowShown: false,
        tabAction: 'not_found',
        message: '当前不是 Gemini Web 会话（如需查看后台浏览器，请点「显示 Chrome」）'
      }
    }
    cliArgs.push('--require-target', '--json')

    try {
      const res = await activeRunner(cfg.binaryPath, cliArgs, undefined, 15_000)
      const parsed = parseShowChromeJson(res.stdout)
      if (parsed) {
        const tabAction: ShowChromeTabAction = parsed.tab_action ?? 'none'
        const cdpError = isShowChromeCdpError(parsed)
        const ok = Boolean(parsed.ok) && !cdpError
        const windowShown = Boolean(parsed.window_shown)
        orca.log(
          `openCurrentSession: decision=${selection.reason} args=${JSON.stringify(cliArgs)} ok=${ok} window_shown=${windowShown} tab_action=${tabAction} matched=${parsed.matched_session_id ?? 'none'}`
        )
        return {
          ok,
          windowShown,
          tabAction,
          matchedSessionId: parsed.matched_session_id ?? null,
          orcaSessionId: parsed.orca_session_id ?? null,
          conversationUrl: parsed.conversation_url ?? null,
          message: formatOpenCurrentSessionMessage(parsed, {
            hasGeminiSessionId: Boolean(selection.sessionId),
            hasNonGeminiAgents: selection.hasNonGeminiAgents
          })
        }
      }

      const fallbackMsg =
        (res.stderr || res.stdout).trim() || `show-chrome 执行失败 (exit ${res.exitCode})`
      orca.log(
        `openCurrentSession: decision=${selection.reason} args=${JSON.stringify(cliArgs)} exit=${res.exitCode} non_json_error=${fallbackMsg}`
      )
      return {
        ok: res.exitCode === 0,
        windowShown: res.exitCode === 0,
        tabAction: 'none',
        message: fallbackMsg
      }
    } catch (err) {
      const errMsg = err instanceof Error ? err.message : String(err)
      orca.log(
        `openCurrentSession: decision=${selection.reason} args=${JSON.stringify(cliArgs)} exception=${errMsg}`
      )
      return {
        ok: false,
        windowShown: false,
        tabAction: 'none',
        message: errMsg
      }
    }
  }

  function schedulePeriodicRefresh(intervalMinutes: number): void {
    if (periodicTimer) {
      clearInterval(periodicTimer)
    }
    periodicTimer = setInterval(() => {
      void refreshUsage('timer')
    }, intervalMinutes * 60_000)
    if (typeof (periodicTimer as { unref?: () => void }).unref === 'function') {
      ;(periodicTimer as { unref: () => void }).unref()
    }
  }

  // 1. Hydrate instant startup state from storage or local usage.json
  const cfg = await readSettings()
  state.binaryPath = cfg.binaryPath
  try {
    const stored = await orca.storage.get(STORAGE_KEY)
    if (isUsageState(stored) && stored.snapshot) {
      state = {
        ...stored,
        refreshing: false,
        binaryPath: cfg.binaryPath
      }
    }
  } catch {
    // Ignore storage read error
  }
  if (!state.snapshot) {
    const diskSnap = readCachedUsageFile()
    if (diskSnap) {
      state = {
        snapshot: diskSnap,
        refreshing: false,
        lastError: diskSnap.error ?? null,
        binaryPath: cfg.binaryPath
      }
    }
  }
  await publishState(false)

  // 2. Register panel request handlers
  orca.panels.handle('usage.get', () => state)
  orca.panels.handle('usage.refresh', () => refreshUsage('panel'))
  orca.panels.handle('chrome.control', ({ action }) => runChromeControl(action))
  orca.panels.handle('chrome.openCurrentSession', () => openCurrentSession())

  // 3. Register commands (status bar click -> immediately open panel + parallel live refresh)
  orca.commands.register('open-usage', async () => {
    const openPromise = openDetailsPanel()
    void refreshUsage('status-bar-click')
    await openPromise
    return undefined
  })
  orca.commands.register('refresh-usage', async () => {
    const updated = await refreshUsage('command')
    const display = formatStatusBarDisplay(updated)
    return display.text
  })
  orca.commands.register('open-current-session', async () => {
    const res = await openCurrentSession()
    return res.message
  })

  // 4. Track agent session recency across ALL agents (Gemini & non-Gemini) + debounced refresh on done
  orca.events.on('agent.status.changed', (ev) => {
    const activityTs =
      typeof ev.receivedAt === 'number' && Number.isFinite(ev.receivedAt)
        ? ev.receivedAt
        : Date.now()
    if (typeof ev.sessionId === 'string' && ev.sessionId.trim()) {
      recentSessionActivity.set(ev.sessionId.trim(), activityTs)
    }
    const evTid = (ev as { terminalId?: unknown }).terminalId
    if (typeof evTid === 'string' && evTid.trim()) {
      recentSessionActivity.set(`terminal:${evTid.trim()}`, activityTs)
    }
    if (ev.state !== 'done') {
      return
    }
    if (Date.now() - lastRefreshCompletedAt < AGENT_EVENT_COOLDOWN_MS) {
      return
    }
    if (agentDebounceTimer) {
      return
    }
    agentDebounceTimer = setTimeout(() => {
      agentDebounceTimer = null
      if (!isDeactivating && Date.now() - lastRefreshCompletedAt >= AGENT_EVENT_COOLDOWN_MS) {
        void refreshUsage('agent-done')
      }
    }, 5_000)
    if (typeof (agentDebounceTimer as { unref?: () => void }).unref === 'function') {
      ;(agentDebounceTimer as { unref: () => void }).unref()
    }
  })

  // 5. Watch settings changes & start periodic background polling
  orca.settings.onDidChange(() => {
    void readSettings().then((next) => {
      if (isDeactivating) {
        return
      }
      state = { ...state, binaryPath: next.binaryPath }
      schedulePeriodicRefresh(next.refreshIntervalMinutes)
    })
  })

  schedulePeriodicRefresh(cfg.refreshIntervalMinutes)

  // Delayed initial background refresh so startup & `orca plugin check` never block
  initialTimer = setTimeout(() => {
    initialTimer = null
    if (!isDeactivating) {
      void refreshUsage('startup')
    }
  }, INITIAL_REFRESH_DELAY_MS)
  if (typeof (initialTimer as { unref?: () => void }).unref === 'function') {
    ;(initialTimer as { unref: () => void }).unref()
  }
}

export function deactivate(): void {
  isDeactivating = true
  clearTimersAndAbort()
}
