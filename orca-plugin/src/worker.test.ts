import { afterEach, assert, mockHost, mountWorker, test } from 'orca/testing'
import { formatStatusBarDisplay, usageTone } from './format'
import * as main from './worker'

afterEach(() => {
  main.setCommandRunner(null)
})

test('usageTone and formatStatusBarDisplay respect thresholds and length limits', () => {
  assert.equal(usageTone(0), 'neutral')
  assert.equal(usageTone(59), 'neutral')
  assert.equal(usageTone(60), 'warning')
  assert.equal(usageTone(84), 'warning')
  assert.equal(usageTone(85), 'danger')

  const display = formatStatusBarDisplay(
    {
      snapshot: {
        fetched_at_ms: 1_000_000,
        plan: 'PRO',
        current_usage: { label: 'Current usage', percent: 70, reset_text: 'Resets at 6:59' },
        weekly_limit: {
          label: 'Weekly limit',
          percent: 5,
          reset_text: 'Resets on 29 Dec at 20:59'
        },
        extra_usage: 'Off',
        source_url: 'https://gemini.google.com/usage',
        stale: false,
        error: null
      },
      refreshing: false,
      lastError: null,
      binaryPath: null
    },
    1_060_000
  )

  assert.equal(display.text, 'Gemini 70% · 周 5%')
  assert.equal(display.tone, 'warning')
  assert.ok(display.text.length <= 64)
  assert.ok(display.tooltip.length <= 256)
  assert.match(display.tooltip, /PRO/)
  assert.match(display.tooltip, /70%/)
  assert.match(display.tooltip, /5%/)
})

test('worker refreshes usage, updates status bar, handles chrome control, and opens panel on command', async () => {
  const calls: Array<{ file: string; args: string[] }> = []
  main.setCommandRunner(async (file, args) => {
    calls.push({ file, args })
    if (args[0] === 'usage') {
      return {
        exitCode: 0,
        stderr: '',
        stdout: JSON.stringify({
          fetched_at_ms: 1_766_600_000_000,
          plan: 'PRO',
          current_usage: { label: 'Current usage', percent: 86, reset_text: 'Resets at 10:00' },
          weekly_limit: {
            label: 'Weekly limit',
            percent: 12,
            reset_text: 'Resets on 29 Dec at 20:59'
          },
          extra_usage: 'Off',
          source_url: 'https://gemini.google.com/usage',
          stale: false,
          error: null
        })
      }
    }
    if (args[0] === 'show-chrome') {
      return { exitCode: 0, stderr: '', stdout: 'Restored 1 dedicated Chrome window.' }
    }
    if (args[0] === 'plugin' && args[1] === 'list') {
      return { exitCode: 0, stderr: '', stdout: 'local.gemini-web-usage 0.6.0 running\n' }
    }
    return { exitCode: 0, stderr: '', stdout: '' }
  })

  const host = mockHost({
    results: {
      'statusBar.update': { ok: true }
    }
  })
  const worker = await mountWorker(main, { host })

  const refreshed = await worker.request('usage.refresh')
  assert.equal(refreshed.snapshot?.current_usage?.percent, 86)
  assert.equal(refreshed.snapshot?.weekly_limit?.percent, 12)

  const statusUpdates = host.callsOf('statusBar.update') as Array<Record<string, unknown>>
  const latestUpdate = statusUpdates[statusUpdates.length - 1]
  assert.equal(latestUpdate.id, 'gemini-web-usage')
  assert.equal(latestUpdate.text, 'Gemini 86% · 周 12%')
  assert.equal(latestUpdate.tone, 'danger')

  const showRes = await worker.request('chrome.control', { action: 'show' })
  assert.equal(showRes.ok, true)
  assert.match(showRes.message, /Restored/)

  await worker.command('open-usage')
  await new Promise((r) => setTimeout(r, 20))
  assert.ok(calls.some((c) => c.args.includes('open') && c.args.includes('local.gemini-web-usage')))

  assert.deepEqual(worker.refusals, [])
  await worker.deactivate()
})
