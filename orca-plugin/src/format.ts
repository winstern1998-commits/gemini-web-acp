import type { UsageSnapshot, UsageState } from './protocol'

export type UsageTone = 'neutral' | 'warning' | 'danger'

export type StatusBarDisplay = {
  text: string
  tone: UsageTone
  tooltip: string
}

const MAX_TEXT_LEN = 64
const MAX_TOOLTIP_LEN = 256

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

  let text = 'Gemini --'
  if (cur && wk) {
    text = `Gemini ${cur.percent}% · 周 ${wk.percent}%`
  } else if (cur) {
    text = `Gemini ${cur.percent}%`
  } else if (wk) {
    text = `Gemini 周 ${wk.percent}%`
  } else if (state.refreshing) {
    text = 'Gemini ...'
  }
  text = truncateText(text, MAX_TEXT_LEN)

  const maxPct = maxUsagePercent(snap)
  const tone = usageTone(maxPct)

  const parts: string[] = []
  const header = snap?.plan ? `Gemini Web (${snap.plan})` : 'Gemini Web Usage'
  parts.push(header)

  if (cur) {
    const reset = cur.reset_text ? ` (${cur.reset_text})` : ''
    parts.push(`5h: ${cur.percent}%${reset}`)
  }
  if (wk) {
    const reset = wk.reset_text ? ` (${wk.reset_text})` : ''
    parts.push(`周: ${wk.percent}%${reset}`)
  }
  if (snap && (cur || wk)) {
    const staleTag = snap.stale ? ' [缓存]' : ''
    parts.push(`更新于 ${formatRelativeAge(snap.fetched_at_ms, nowMs)}${staleTag}`)
  } else if (state.lastError || snap?.error) {
    parts.push(state.lastError || snap?.error || '未连接 Chrome')
  } else {
    parts.push('点击打开详情并刷新')
  }

  const tooltip = truncateText(parts.join(' · '), MAX_TOOLTIP_LEN)
  return { text, tone, tooltip }
}
