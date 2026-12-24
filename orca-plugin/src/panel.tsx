import {
  atom,
  Badge,
  Box,
  Button,
  Callout,
  Card,
  Heading,
  plugin,
  Progress,
  read,
  RelativeTime,
  Row,
  Separator,
  set,
  Spinner,
  Stack,
  Text,
  type PanelContext
} from 'orca'
import { usageTone } from './format'
import type { ChromeControlAction, UsageMetric, UsageState } from './protocol'

const usageState = atom<UsageState>({
  snapshot: null,
  refreshing: false,
  lastError: null,
  binaryPath: null
})
const chromeStatus = atom<string | null>(null)
const chromeBusy = atom<boolean>(false)

async function requestRefresh(): Promise<void> {
  const prev = read(usageState)
  set(usageState, { ...prev, refreshing: true })
  try {
    const next = await plugin.request('usage.refresh')
    set(usageState, next)
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err)
    set(usageState, { ...read(usageState), refreshing: false, lastError: msg })
  }
}

async function controlChrome(action: ChromeControlAction): Promise<void> {
  set(chromeBusy, true)
  set(chromeStatus, null)
  try {
    const res = await plugin.request('chrome.control', { action })
    set(chromeStatus, res.message)
  } catch (err) {
    set(chromeStatus, err instanceof Error ? err.message : String(err))
  } finally {
    set(chromeBusy, false)
  }
}

export function setup(ctx: PanelContext): void {
  ctx.subscriptions.push(
    plugin.on('usage.updated', (next) => {
      set(usageState, next)
    })
  )
  void plugin.request('usage.get').then((initial) => {
    set(usageState, initial)
  })
}

function UsageCard({
  title,
  metric,
  fallbackReset
}: {
  title: string
  metric: UsageMetric | null | undefined
  fallbackReset: string
}) {
  const pct = metric ? Math.max(0, Math.min(100, metric.percent)) : null
  const tone = usageTone(pct)
  return (
    <Card>
      <Stack gap="sm">
        <Row justify="between" align="center">
          <Text weight="semibold">{title}</Text>
          <Badge tone={tone}>{pct === null ? '--' : `${pct}%`}</Badge>
        </Row>
        <Progress label={title} labelHidden value={pct ?? 0} />
        <Row justify="between" align="center">
          <Text muted size="xs">
            {metric?.reset_text || fallbackReset}
          </Text>
          {pct !== null ? (
            <Text muted size="xs">
              剩余 {Math.max(0, 100 - pct)}%
            </Text>
          ) : null}
        </Row>
      </Stack>
    </Card>
  )
}

export default function GeminiWebUsagePanel() {
  const state = read(usageState)
  const snap = state.snapshot
  const busy = read(chromeBusy)
  const feedback = read(chromeStatus)
  const errorText = state.lastError || snap?.error || null

  return (
    <Stack gap="md">
      <Row justify="between" align="center">
        <Row gap="xs" align="center">
          <Heading level={2}>Gemini Web</Heading>
          {snap?.plan ? <Badge tone="accent">{snap.plan}</Badge> : null}
        </Row>
        <Button
          size="sm"
          icon="refresh"
          variant="outline"
          disabled={state.refreshing}
          onPress={requestRefresh}
        >
          {state.refreshing ? '刷新中…' : '立即刷新'}
        </Button>
      </Row>

      <Row justify="between" align="center">
        {snap ? (
          <Text muted size="xs">
            更新于 <RelativeTime at={snap.fetched_at_ms} format="short" />
          </Text>
        ) : (
          <Text muted size="xs">
            尚未获取用量快照
          </Text>
        )}
        <Row gap="xs" align="center">
          {state.refreshing ? <Spinner label="正在刷新 Gemini Web 用量" labelHidden /> : null}
          {snap?.stale ? <Badge tone="warning">缓存</Badge> : null}
        </Row>
      </Row>

      {errorText ? (
        <Callout tone="warning" title="未能实时同步" icon="warning">
          <Text size="xs">{errorText}</Text>
        </Callout>
      ) : null}

      <UsageCard
        title="当前用量 (5h)"
        metric={snap?.current_usage}
        fallbackReset="暂无 5 小时窗口重置时间"
      />

      <UsageCard
        title="每周限额"
        metric={snap?.weekly_limit}
        fallbackReset="暂无每周重置时间"
      />

      <Box border radius="md" padding="sm" background="card">
        <Stack gap="sm">
          <Row justify="between" align="center">
            <Text size="xs" muted>
              Extra usage
            </Text>
            <Badge tone="neutral">{snap?.extra_usage || '--'}</Badge>
          </Row>
          <Separator />
          <Row gap="xs" wrap>
            <Button
              size="sm"
              variant="outline"
              icon="open-external"
              disabled={busy}
              onPress={() => controlChrome('show')}
            >
              显示 Chrome
            </Button>
            <Button
              size="sm"
              variant="ghost"
              disabled={busy}
              onPress={() => controlChrome('hide')}
            >
              隐藏 Chrome
            </Button>
          </Row>
          {feedback ? (
            <Text muted size="xs">
              {feedback}
            </Text>
          ) : null}
        </Stack>
      </Box>
    </Stack>
  )
}
