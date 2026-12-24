import { assert, mockHost, mount, test } from 'orca/testing'
import * as panel from './panel'
import type { UsageState } from './protocol'

const SAMPLE_STATE: UsageState = {
  snapshot: {
    fetched_at_ms: 1_766_600_000_000,
    plan: 'PRO',
    current_usage: { label: 'Current usage', percent: 65, reset_text: 'Resets at 6:59' },
    weekly_limit: { label: 'Weekly limit', percent: 9, reset_text: 'Resets on 29 Dec at 20:59' },
    extra_usage: 'Off',
    source_url: 'https://gemini.google.com/usage',
    stale: false,
    error: null
  },
  refreshing: false,
  lastError: null,
  binaryPath: null
}

test('renders usage cards, triggers refresh, and controls Chrome without errors', async () => {
  let refreshedCount = 0
  let lastAction: string | null = null
  const host = mockHost({
    requests: {
      'usage.get': () => SAMPLE_STATE,
      'usage.refresh': () => {
        refreshedCount += 1
        return {
          ...SAMPLE_STATE,
          snapshot: {
            ...SAMPLE_STATE.snapshot!,
            current_usage: { label: 'Current usage', percent: 71, reset_text: 'Resets at 6:59' }
          }
        }
      },
      'chrome.control': ({ action }) => {
        lastAction = action
        return { ok: true, message: `chrome ${action} ok` }
      }
    }
  })

  const view = await mount(panel, { host })
  assert.ok(view.find({ text: 'PRO' }))
  assert.ok(view.find({ text: '65%' }))
  assert.ok(view.find({ text: '9%' }))

  await view.press({ text: '立即刷新' })
  assert.equal(refreshedCount, 1)
  assert.ok(view.find({ text: '71%' }))

  await view.press({ text: '显示 Chrome' })
  assert.equal(lastAction, 'show')
  assert.ok(view.find({ text: 'chrome show ok' }))

  assert.deepEqual(view.errors, [])
  assert.deepEqual(view.refusals, [])
  await view.unmount()
})
