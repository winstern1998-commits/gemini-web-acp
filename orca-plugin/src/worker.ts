import { execFile } from 'node:child_process'
import { existsSync, readFileSync } from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import type { OrcaWorkerApi } from 'orca/worker'
import { formatStatusBarDisplay } from './format'
import type { ChromeControlAction, ChromeControlResult, UsageSnapshot, UsageState } from './protocol'

const STORAGE_KEY = 'usageState'
const STATUS_BAR_ID = 'gemini-web-usage'
const PANEL_ID = 'gemini-web-usage'
const DEFAULT_REFRESH_MINUTES = 5
const AGENT_EVENT_COOLDOWN_MS = 60_000
const INITIAL_REFRESH_DELAY_MS = 1_500

export type CommandExecResult = {
  stdout: string
  stderr: string
  exitCode: number
}

export type CommandRunner = (
  file: string,
  args: string[],
  signal?: AbortSignal
) => Promise<CommandExecResult>

function defaultCommandRunner(
  file: string,
  args: string[],
  signal?: AbortSignal
): Promise<CommandExecResult> {
  return new Promise((resolve, reject) => {
    const child = execFile(
      file,
      args,
      {
        windowsHide: true,
        timeout: 30_000,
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

function isUsageState(value: unknown): value is UsageState {
  return (
    typeof value === 'object' &&
    value !== null &&
    'snapshot' in value &&
    'refreshing' in value
  )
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

let periodicTimer: ReturnType<typeof setInterval> | null = null
let initialTimer: ReturnType<typeof setTimeout> | null = null
let agentDebounceTimer: ReturnType<typeof setTimeout> | null = null
let activeAbort: AbortController | null = null
let cachedPluginKey: string | null = null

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
}

export default async function activate(orca: OrcaWorkerApi): Promise<void> {
  clearTimersAndAbort()

  let state: UsageState = {
    snapshot: null,
    refreshing: false,
    lastError: null,
    binaryPath: null
  }
  let inflightRefresh: Promise<UsageState> | null = null
  let lastRefreshCompletedAt = 0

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
      orca.log(`statusBar.update skipped: ${err instanceof Error ? err.message : String(err)}`)
    }

    if (persist) {
      try {
        await orca.storage.set(STORAGE_KEY, state)
      } catch {
        // Ignore transient storage errors
      }
    }
    orca.panels.post('usage.updated', state)
  }

  async function refreshUsage(reason: string): Promise<UsageState> {
    if (inflightRefresh) {
      return inflightRefresh
    }

    inflightRefresh = (async () => {
      const cfg = await readSettings()
      state = {
        ...state,
        refreshing: true,
        binaryPath: cfg.binaryPath
      }
      await publishState(false)

      const controller = new AbortController()
      activeAbort = controller

      try {
        const res = await activeRunner(cfg.binaryPath, ['usage', '--json'], controller.signal)
        const parsed = parseUsageJsonOutput(res.stdout)
        if (parsed) {
          state = {
            snapshot: parsed,
            refreshing: false,
            lastError: parsed.error ?? null,
            binaryPath: cfg.binaryPath
          }
        } else {
          const errMsg =
            res.stderr.trim() || `gemini-web-acp usage exited with code ${res.exitCode}`
          state = {
            ...state,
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
        const msg = err instanceof Error ? err.message : String(err)
        state = {
          ...state,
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

      await publishState(true)
      return state
    })()

    return inflightRefresh
  }

  async function openDetailsPanel(): Promise<void> {
    const orcaCli = process.env.ORCA_CLI_COMMAND?.trim() || 'orca'
    try {
      if (!cachedPluginKey) {
        const listed = await activeRunner(orcaCli, ['plugin', 'list'])
        const match = listed.stdout
          .split(/\r?\n/)
          .map((line) => line.trim().split(/\s+/)[0] ?? '')
          .find((key) => key === STATUS_BAR_ID || key.endsWith(`.${STATUS_BAR_ID}`))
        cachedPluginKey = match || `local.${STATUS_BAR_ID}`
      }
      const res = await activeRunner(orcaCli, [
        'plugin',
        'open',
        cachedPluginKey,
        '--panel',
        PANEL_ID
      ])
      if (res.exitCode !== 0 && cachedPluginKey !== `local.${STATUS_BAR_ID}`) {
        cachedPluginKey = `local.${STATUS_BAR_ID}`
        await activeRunner(orcaCli, ['plugin', 'open', cachedPluginKey, '--panel', PANEL_ID])
      }
    } catch (err) {
      orca.log(`open panel failed: ${err instanceof Error ? err.message : String(err)}`)
    }
  }

  async function runChromeControl(action: ChromeControlAction): Promise<ChromeControlResult> {
    const cfg = await readSettings()
    const subcmd = action === 'show' ? 'show-chrome' : 'hide-chrome'
    try {
      const res = await activeRunner(cfg.binaryPath, [subcmd])
      const output = (res.stdout || res.stderr).trim()
      if (res.exitCode === 0) {
        return {
          ok: true,
          message: output || (action === 'show' ? '已恢复显示专属 Chrome 窗口' : '已将专属 Chrome 隐藏到任务栏外')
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

  // 3. Register commands (status bar click -> open details panel + immediate live refresh)
  orca.commands.register('open-usage', async () => {
    void openDetailsPanel()
    void refreshUsage('status-bar-click')
    return undefined
  })
  orca.commands.register('refresh-usage', async () => {
    const updated = await refreshUsage('command')
    const display = formatStatusBarDisplay(updated)
    return display.text
  })

  // 4. Debounced refresh when an agent completes a turn (>= 60s cooldown)
  orca.events.on('agent.status.changed', (ev) => {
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
      if (Date.now() - lastRefreshCompletedAt >= AGENT_EVENT_COOLDOWN_MS) {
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
      state = { ...state, binaryPath: next.binaryPath }
      schedulePeriodicRefresh(next.refreshIntervalMinutes)
    })
  })

  schedulePeriodicRefresh(cfg.refreshIntervalMinutes)

  // Delayed initial background refresh so startup & `orca plugin check` never block
  initialTimer = setTimeout(() => {
    initialTimer = null
    void refreshUsage('startup')
  }, INITIAL_REFRESH_DELAY_MS)
  if (typeof (initialTimer as { unref?: () => void }).unref === 'function') {
    ;(initialTimer as { unref: () => void }).unref()
  }
}

export function deactivate(): void {
  clearTimersAndAbort()
}
