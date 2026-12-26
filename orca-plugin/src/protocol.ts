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

export type ShowChromeTabAction =
  | 'activated'
  | 'opened'
  | 'activated_live_turn'
  | 'none'
  | 'not_found'
  | 'no_conversation_url'
  | 'not_agent_tab'
  | 'non_gemini_session'
  | 'not_started'

export type OpenCurrentSessionResult = {
  ok: boolean
  windowShown: boolean
  foregroundVerified?: boolean
  resolvedFrom?: string | null
  activeProvider?: string | null
  tabAction: ShowChromeTabAction
  matchedSessionId?: string | null
  orcaSessionId?: string | null
  conversationUrl?: string | null
  message: string
}

declare module 'orca' {
  interface PluginRequests {
    'usage.get': { output: UsageState }
    'usage.refresh': { output: UsageState }
    'chrome.control': { input: { action: ChromeControlAction }; output: ChromeControlResult }
    'chrome.openCurrentSession': { output: OpenCurrentSessionResult }
  }
  interface PluginPanelEvents {
    'usage.updated': UsageState
  }
}
