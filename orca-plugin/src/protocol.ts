export type UsageMetric = {
  label: string
  percent: number
  reset_text?: string | null
}

export type UsageSnapshot = {
  fetched_at_ms: number
  plan?: string | null
  current_usage?: UsageMetric | null
  weekly_limit?: UsageMetric | null
  extra_usage?: string | null
  source_url: string
  stale: boolean
  error?: string | null
}

export type UsageState = {
  snapshot: UsageSnapshot | null
  refreshing: boolean
  lastError: string | null
  binaryPath: string | null
}

export type ChromeControlAction = 'show' | 'hide'

export type ChromeControlResult = {
  ok: boolean
  message: string
}

declare module 'orca' {
  interface PluginRequests {
    'usage.get': { output: UsageState }
    'usage.refresh': { output: UsageState }
    'chrome.control': { input: { action: ChromeControlAction }; output: ChromeControlResult }
  }
  interface PluginPanelEvents {
    'usage.updated': UsageState
  }
}
