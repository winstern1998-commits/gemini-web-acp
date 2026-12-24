import type { UsageSnapshot, UsageState } from './protocol'

export type UsageTone = 'neutral' | 'warning' | 'danger'

export type StatusBarDisplay = {
  text: string
  tone: UsageTone
  tooltip: string
}

const MAX_TEXT_LEN = 64
const MAX_TOOLTIP_LEN = 256
const TOOLTIP_BAR_WIDTH = 8

export function usageTone(percent: number | null | undefined): UsageTone {
  if (typeof percent !== 'number' || !Number.isFinite(percent)) {
    return 'neutral'
  }
  if (percent >= 85) {
    return 'danger'
  }
  if (percent >= 60) {
    return 'warning'
  }
  return 'neutral'
}

export function renderUnicodeBar(percent: number, width: number = TOOLTIP_BAR_WIDTH): string {
  const clamped = Number.isFinite(percent) ? Math.max(0, Math.min(100, Math.round(percent))) : 0
  const filled = clamped === 0 ? 0 : Math.max(1, Math.min(width, Math.round((clamped / 100) * width)))
  return '▓'.repeat(filled) + '░'.repeat(width - filled)
}

export function maxUsagePercent(snapshot: UsageSnapshot | null): number | null {
  if (!snapshot) {
    return null
  }
  const cur = snapshot.current_usage?.percent
  const wk = snapshot.weekly_limit?.percent
  if (typeof cur === 'number' && typeof wk === 'number') {
    return Math.max(cur, wk)
  }
  if (typeof cur === 'number') {
    return cur
  }
  if (typeof wk === 'number') {
    return wk
  }
  return null
}

export function formatRelativeAge(fetchedAtMs: number, nowMs: number = Date.now()): string {
  const diffSec = Math.max(0, Math.floor((nowMs - fetchedAtMs) / 1000))
  if (diffSec < 60) {
    return '刚刚'
  }
  const mins = Math.floor(diffSec / 60)
  if (mins < 60) {
    return `${mins} 分钟前`
  }
  const hours = Math.floor(mins / 60)
  if (hours < 24) {
    return `${hours} 小时前`
  }
  const days = Math.floor(hours / 24)
  return `${days} 天前`
}

function truncateText(input: string, maxLen: number): string {
  if (input.length <= maxLen) {
    return input
  }
  return `${input.slice(0, Math.max(0, maxLen - 1)).trimEnd()}…`
}

export function formatStatusBarDisplay(
  state: UsageState,
  nowMs: number = Date.now()
): StatusBarDisplay {
  const snap = state.snapshot
  const cur = snap?.current_usage
  const wk = snap?.weekly_limit

  // Compact text tailored to Orca's narrow left status bar plugin slot (avoids clipping)
  let text = 'G --'
  if (cur && wk) {
    text = `G ${cur.percent}% · 周${wk.percent}%`
  } else if (cur) {
    text = `G ${cur.percent}%`
  } else if (wk) {
    text = `G 周${wk.percent}%`
  } else if (state.refreshing) {
    text = 'G ...'
  }
  text = truncateText(text, MAX_TEXT_LEN)

  const maxPct = maxUsagePercent(snap)
  const tone = usageTone(maxPct)

  const lines: string[] = []
  const header = snap?.plan ? `Gemini Web (${snap.plan})` : 'Gemini Web'
  lines.push(header)

  if (cur) {
    const bar = renderUnicodeBar(cur.percent)
    const reset = cur.reset_text ? ` · ${cur.reset_text}` : ''
    lines.push(`5h  ${bar} ${cur.percent}%${reset}`)
  }
  if (wk) {
    const bar = renderUnicodeBar(wk.percent)
    const reset = wk.reset_text ? ` · ${wk.reset_text}` : ''
    lines.push(`周  ${bar} ${wk.percent}%${reset}`)
  }
  if (snap && (cur || wk)) {
    const staleTag = snap.stale ? ` (${formatRelativeAge(snap.fetched_at_ms, nowMs)} 缓存)` : ''
    lines.push(`点击打开图形面板并刷新${staleTag}`)
  } else if (state.lastError || snap?.error) {
    lines.push(state.lastError || snap?.error || '未连接 Chrome')
  } else {
    lines.push('点击打开图形面板并刷新')
  }

  const tooltip = truncateText(lines.join('\n'), MAX_TOOLTIP_LEN)
  return { text, tone, tooltip }
}
