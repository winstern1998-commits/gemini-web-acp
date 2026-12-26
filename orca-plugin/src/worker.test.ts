import { readFileSync } from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { afterEach, assert, mockHost, mountWorker, test } from 'orca/testing'
import { formatStatusBarDisplay, renderUnicodeBar, usageTone } from './format'
import * as main from './worker'

afterEach(() => {
  main.setCommandRunner(null)
})

test('usageTone, compact status bar label, and Unicode progress-bar tooltip respect limits', () => {
  assert.equal(usageTone(0), 'neutral')
  assert.equal(usageTone(59), 'neutral')
  assert.equal(usageTone(60), 'warning')
  assert.equal(usageTone(84), 'warning')
  assert.equal(usageTone(85), 'danger')

  assert.equal(renderUnicodeBar(0), '░░░░░░░░')
  assert.equal(renderUnicodeBar(1), '▓░░░░░░░')
  assert.equal(renderUnicodeBar(50), '▓▓▓▓░░░░')
  assert.equal(renderUnicodeBar(100), '▓▓▓▓▓▓▓▓')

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

  assert.equal(display.text, 'G 70% · 周5%')
  assert.equal(display.tone, 'warning')
  assert.ok(display.text.length <= 16)
  assert.ok(display.tooltip.length <= 256)
  assert.match(display.tooltip, /Gemini Web \(PRO\)/)
  assert.match(display.tooltip, /5h\s+▓▓▓▓▓▓░░ 70% · Resets at 6:59/)
  assert.match(display.tooltip, /周\s+▓░░░░░░░ 5% · Resets on 29 Dec at 20:59/)
})

test('worker opens usage panel + refreshes on open-usage click and handles chrome control', async () => {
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
    return { exitCode: 0, stderr: '', stdout: '' }
  })

  const host = mockHost({
    results: {
      'statusBar.update': { ok: true }
    }
  })
  const worker = await mountWorker(main, { host })

  await worker.command('open-usage')
  await new Promise((r) => setTimeout(r, 25))

  assert.ok(
    calls.some(
      (c) =>
        c.args[0] === 'plugin' &&
        c.args[1] === 'open' &&
        c.args[2] === 'local.gemini-web-usage' &&
        c.args[3] === '--panel' &&
        c.args[4] === 'usage'
    ),
    'open-usage should invoke `orca plugin open local.gemini-web-usage --panel usage`'
  )
  assert.ok(
    calls.some((c) => c.args[0] === 'usage' && c.args[1] === '--json'),
    'open-usage should trigger live refresh in parallel'
  )

  const statusUpdates = host.callsOf('statusBar.update') as Array<Record<string, unknown>>
  const latestUpdate = statusUpdates[statusUpdates.length - 1]
  assert.equal(latestUpdate.id, 'gemini-web-usage')
  assert.equal(latestUpdate.text, 'G 86% · 周12%')
  assert.equal(latestUpdate.tone, 'danger')

  const showRes = await worker.request('chrome.control', { action: 'show' })
  assert.equal(showRes.ok, true)
  assert.match(showRes.message, /Restored/)

  assert.deepEqual(worker.refusals, [])
  await worker.deactivate()
})

test('open-usage handles no_workspace error gracefully without crashing', async () => {
  main.setCommandRunner(async (_file, args) => {
    if (args[0] === 'plugin' && args[1] === 'open') {
      return { exitCode: 1, stdout: '', stderr: 'no_workspace: no workspace focused' }
    }
    if (args[0] === 'usage') {
      return {
        exitCode: 0,
        stderr: '',
        stdout: JSON.stringify({
          fetched_at_ms: 1_766_600_000_000,
          plan: 'PRO',
          current_usage: { label: 'Current usage', percent: 4, reset_text: 'Resets at 10:00' },
          weekly_limit: { label: 'Weekly limit', percent: 5, reset_text: 'Resets on 29 Dec at 20:59' },
          extra_usage: 'Off',
          source_url: 'https://gemini.google.com/usage',
          stale: false,
          error: null
        })
      }
    }
    return { exitCode: 0, stdout: '', stderr: '' }
  })

  const host = mockHost({ results: { 'statusBar.update': { ok: true } } })
  const worker = await mountWorker(main, { host })
  await worker.command('open-usage')
  await new Promise((r) => setTimeout(r, 20))
  const current = await worker.request('usage.get')
  assert.equal(current.snapshot?.current_usage?.percent, 4)
  await worker.deactivate()
})

test('QA Minor #1: deactivate() aborting in-flight refresh does not persist abort error', async () => {
  let rejectAbort: ((err: Error) => void) | null = null
  let usageCallCount = 0
  main.setCommandRunner(async (_file, args, signal) => {
    if (args[0] === 'usage') {
      usageCallCount += 1
      if (usageCallCount === 1) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            fetched_at_ms: 1_766_600_000_000,
            plan: 'PRO',
            current_usage: { label: 'Current usage', percent: 15, reset_text: 'Resets at 08:00' },
            weekly_limit: { label: 'Weekly limit', percent: 9, reset_text: 'Resets on 29 Dec' },
            extra_usage: 'Off',
            source_url: 'https://gemini.google.com/usage',
            stale: false,
            error: null
          })
        }
      }
      return new Promise((_resolve, reject) => {
        rejectAbort = reject
        signal?.addEventListener('abort', () => {
          const abortErr = Object.assign(new Error('The operation was aborted'), {
            code: 'ABORT_ERR',
            name: 'AbortError'
          })
          reject(abortErr)
        })
      })
    }
    return { exitCode: 0, stdout: '', stderr: '' }
  })

  const host = mockHost({ results: { 'statusBar.update': { ok: true } } })
  const worker = await mountWorker(main, { host })

  const first = await worker.request('usage.refresh')
  assert.equal(first.lastError, null)
  assert.equal(first.snapshot?.current_usage?.percent, 15)

  // Start a second refresh that stays in flight until deactivate() aborts it
  const pendingRefresh = worker.request('usage.refresh')
  await new Promise((r) => setTimeout(r, 15))
  assert.ok(rejectAbort !== null, 'second refresh should be in flight')

  await worker.deactivate()
  await pendingRefresh.catch(() => undefined)

  // Inspect persisted storage writes: none should contain an abort error
  const storageSets = host.callsOf('storage.set') as Array<{ key: string; value: { lastError?: string | null } }>
  const latestSaved = storageSets[storageSets.length - 1]
  assert.equal(latestSaved?.value?.lastError, null)
})

test('QA Minor #2: offline empty error snapshot preserves previously hydrated metrics as stale', async () => {
  let call = 0
  main.setCommandRunner(async (_file, args) => {
    if (args[0] === 'usage') {
      call += 1
      if (call === 1) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            fetched_at_ms: 1_766_600_000_000,
            plan: 'PRO',
            current_usage: { label: 'Current usage', percent: 22, reset_text: 'Resets at 09:00' },
            weekly_limit: { label: 'Weekly limit', percent: 11, reset_text: 'Resets on 29 Dec' },
            extra_usage: 'Off',
            source_url: 'https://gemini.google.com/usage',
            stale: false,
            error: null
          })
        }
      }
      // Second call simulates offline Chrome with no disk cache (both metrics null)
      return {
        exitCode: 0,
        stderr: '',
        stdout: JSON.stringify({
          fetched_at_ms: 1_766_600_300_000,
          plan: null,
          current_usage: null,
          weekly_limit: null,
          extra_usage: null,
          source_url: 'https://gemini.google.com/usage',
          stale: true,
          error: 'Chrome CDP unreachable on http://127.0.0.1:9223'
        })
      }
    }
    return { exitCode: 0, stdout: '', stderr: '' }
  })

  const host = mockHost({ results: { 'statusBar.update': { ok: true } } })
  const worker = await mountWorker(main, { host })

  const live = await worker.request('usage.refresh')
  assert.equal(live.snapshot?.current_usage?.percent, 22)
  assert.equal(live.snapshot?.stale, false)

  const offline = await worker.request('usage.refresh')
  assert.equal(offline.snapshot?.current_usage?.percent, 22)
  assert.equal(offline.snapshot?.weekly_limit?.percent, 11)
  assert.equal(offline.snapshot?.stale, true)
  assert.match(offline.lastError ?? '', /unreachable/i)

  await worker.deactivate()
})

test('panel.html is self-contained, wires window.orca.plugin, and renders graphical progress bars', () => {
  const panelPath = path.resolve(path.dirname(fileURLToPath(import.meta.url)), 'panel.html')
  const html = readFileSync(panelPath, 'utf8')

  assert.doesNotMatch(html, /https?:\/\/(?:cdn|unpkg|fonts\.googleapis)/i)
  assert.match(html, /window\.orca\.plugin\.request\('usage\.get'\)/)
  assert.match(html, /window\.orca\.plugin\.request\('usage\.refresh'\)/)
  assert.match(html, /window\.orca\.plugin\.on\('usage\.updated'/)
  assert.match(html, /window\.orca\.plugin\.request\('chrome\.control'/)
  assert.match(html, /window\.orca\.plugin\.request\('chrome\.openCurrentSession'/)
  assert.match(html, /id="btn-open-current"/)
  assert.match(html, /打开当前会话/)
  assert.match(html, /#22c55e/)
  assert.match(html, /#f59e0b/)
  assert.match(html, /#ef4444/)
  assert.match(html, /Gemini · 5h/)
  assert.match(html, /Gemini · 每周/)
})

test('v0.6.1 QA Minor #1: resolveOrcaCliPath guards unset LOCALAPPDATA against relative paths', () => {
  const fakeExec = path.join(os.tmpdir(), 'nonexistent-orca-dir-v070', 'orca.exe')
  const resolved = main.resolveOrcaCliPath({ PATH: '', LOCALAPPDATA: '' }, fakeExec, 'win32')
  assert.equal(resolved, 'orca.exe')
  assert.ok(!resolved.includes('Programs'))
})

test('v0.6.1 QA Minor #2: deactivate() aborts in-flight openDetailsPanel without retrying', async () => {
  let openCalls = 0
  let listCalls = 0
  let resolveFirstOpen: ((res: main.CommandExecResult) => void) | null = null

  main.setCommandRunner(async (_file, args, signal) => {
    if (args[0] === 'plugin' && args[1] === 'open') {
      openCalls += 1
      return new Promise((resolve, reject) => {
        resolveFirstOpen = resolve
        signal?.addEventListener('abort', () => {
          const abortErr = Object.assign(new Error('aborted'), {
            code: 'ABORT_ERR',
            name: 'AbortError'
          })
          reject(abortErr)
        })
      })
    }
    if (args[0] === 'plugin' && args[1] === 'list') {
      listCalls += 1
      return { exitCode: 0, stdout: 'other.gemini-web-usage 0.7.0 running\n', stderr: '' }
    }
    if (args[0] === 'usage') {
      return {
        exitCode: 0,
        stderr: '',
        stdout: JSON.stringify({
          fetched_at_ms: 1_766_600_000_000,
          plan: 'PRO',
          current_usage: { label: 'Current usage', percent: 3, reset_text: 'Resets at 10:00' },
          weekly_limit: { label: 'Weekly limit', percent: 5, reset_text: 'Resets on 29 Dec' },
          extra_usage: 'Off',
          source_url: 'https://gemini.google.com/usage',
          stale: false,
          error: null
        })
      }
    }
    return { exitCode: 0, stdout: '', stderr: '' }
  })

  const host = mockHost({ results: { 'statusBar.update': { ok: true } } })
  const worker = await mountWorker(main, { host })

  const openCmd = worker.command('open-usage')
  await new Promise((r) => setTimeout(r, 15))
  assert.equal(openCalls, 1)
  assert.ok(resolveFirstOpen !== null)

  await worker.deactivate()
  await openCmd

  assert.equal(listCalls, 0, 'deactivated worker must not retry plugin list/open')
})

test('selectBestGeminiSession prefers active state, then URL + newest activity across DB/events/local', () => {
  const localMap = new Map<string, main.LocalSessionEntry>([
    [
      'orca-done-older',
      {
        session_id: 'int-1',
        orca_session_id: 'orca-done-older',
        conversation_url: 'https://gemini.google.com/app/chat_1',
        updated_at_secs: 100
      }
    ],
    [
      'orca-done-newer',
      {
        session_id: 'int-2',
        orca_session_id: 'orca-done-newer',
        conversation_url: 'https://gemini.google.com/app/chat_2',
        updated_at_secs: 200
      }
    ],
    [
      'orca-working',
      {
        session_id: 'int-3',
        orca_session_id: 'orca-working',
        conversation_url: 'https://gemini.google.com/app/chat_3',
        updated_at_secs: 50
      }
    ]
  ])

  // 1. Working/waiting/blocked Gemini agent beats done agents
  const pickedActive = main.selectBestGeminiSession(
    [
      {
        terminalId: 't1',
        title: 'Done Newer',
        agent: 'gemini',
        state: 'done',
        stateStartedAt: 500_000,
        sessionId: 'orca-done-newer'
      },
      {
        terminalId: 't2',
        title: 'Working',
        agent: 'gemini',
        state: 'working',
        stateStartedAt: 100_000,
        sessionId: 'orca-working'
      }
    ],
    [{ id: 't1' }, { id: 't2' }],
    [],
    localMap,
    new Map()
  )
  assert.equal(pickedActive.sessionId, 'orca-working')
  assert.equal(pickedActive.hasNonGeminiAgents, false)

  // 2. Among multiple done Gemini agents (e.g. Bot folder), Orca history updatedAt wins
  const pickedHistory = main.selectBestGeminiSession(
    [
      {
        terminalId: 't1',
        title: 'Chat A',
        agent: 'gemini',
        state: 'done',
        stateStartedAt: 300_000,
        sessionId: 'orca-done-older'
      },
      {
        terminalId: 't2',
        title: 'Chat B',
        agent: 'gemini',
        state: 'done',
        stateStartedAt: 100_000,
        sessionId: 'orca-done-newer'
      }
    ],
    [{ id: 't1' }, { id: 't2' }],
    [
      { sessionId: 'orca-done-older', agent: 'gemini', updatedAt: 900_000 },
      { sessionId: 'orca-done-newer', agent: 'gemini', updatedAt: 950_000 }
    ],
    localMap,
    new Map()
  )
  assert.equal(pickedHistory.sessionId, 'orca-done-newer')
  assert.deepEqual(pickedHistory.candidateSessionIds, ['orca-done-newer', 'orca-done-older'])

  // 3. Pure non-Gemini workspace returns null sessionId + hasGeminiAgents=false + nonGeminiDominant=true
  const pickedNonGemini = main.selectBestGeminiSession(
    [
      {
        terminalId: 't9',
        title: 'Antigravity',
        agent: 'antigravity',
        state: 'working',
        stateStartedAt: 999_000,
        sessionId: 'agy-1'
      }
    ],
    [{ id: 't9' }],
    [],
    localMap,
    new Map()
  )
  assert.equal(pickedNonGemini.sessionId, null)
  assert.equal(pickedNonGemini.hasGeminiAgents, false)
  assert.equal(pickedNonGemini.hasNonGeminiAgents, true)
  assert.equal(pickedNonGemini.nonGeminiDominant, true)

  // 4. Mixed Bot folder: active Antigravity vs done Gemini -> nonGeminiDominant=true
  const mixedActiveAgy = main.selectBestGeminiSession(
    [
      {
        terminalId: 't-gem',
        title: 'Gemini',
        agent: 'gemini',
        state: 'done',
        stateStartedAt: 900_000,
        sessionId: 'orca-done-newer'
      },
      {
        terminalId: 't-agy',
        title: 'Home',
        agent: 'antigravity',
        state: 'working',
        stateStartedAt: 100_000,
        sessionId: 'agy-home'
      }
    ],
    [{ id: 't-gem' }, { id: 't-agy' }],
    [],
    localMap,
    new Map()
  )
  assert.equal(mixedActiveAgy.sessionId, null)
  assert.equal(mixedActiveAgy.nonGeminiDominant, true)
  assert.equal(mixedActiveAgy.reason, 'mixed-non-gemini-active')

  // 5. Mixed Bot folder: all done, Antigravity more recent (via recentActivityMs) -> nonGeminiDominant=true
  const mixedRecentAgy = main.selectBestGeminiSession(
    [
      {
        terminalId: 't-gem',
        title: 'Gemini',
        agent: 'gemini',
        state: 'done',
        stateStartedAt: 200_000,
        sessionId: 'orca-done-newer'
      },
      {
        terminalId: 't-agy',
        title: 'Home',
        agent: 'antigravity',
        state: 'done',
        stateStartedAt: 100_000,
        sessionId: 'agy-home'
      }
    ],
    [{ id: 't-gem' }, { id: 't-agy' }],
    [],
    localMap,
    new Map([
      ['orca-done-newer', 300_000],
      ['agy-home', 800_000]
    ])
  )
  assert.equal(mixedRecentAgy.sessionId, null)
  assert.equal(mixedRecentAgy.nonGeminiDominant, true)
  assert.equal(mixedRecentAgy.reason, 'mixed-non-gemini-more-recent')

  // 6. Mixed Bot folder: active or more-recent Gemini vs older done Antigravity -> picks Gemini
  const mixedRecentGem = main.selectBestGeminiSession(
    [
      {
        terminalId: 't-gem',
        title: 'Gemini',
        agent: 'gemini',
        state: 'done',
        stateStartedAt: 900_000,
        sessionId: 'orca-done-newer'
      },
      {
        terminalId: 't-agy',
        title: 'Home',
        agent: 'antigravity',
        state: 'done',
        stateStartedAt: 400_000,
        sessionId: 'agy-home'
      }
    ],
    [{ id: 't-gem' }, { id: 't-agy' }],
    [],
    localMap,
    new Map()
  )
  assert.equal(mixedRecentGem.sessionId, 'orca-done-newer')
  assert.equal(mixedRecentGem.nonGeminiDominant, false)
})

test('chrome.openCurrentSession forwards --require-target, guards non-Gemini/mixed Bot folders, and surfaces real CDP errors', async () => {
  const cliInvocations: string[][] = []
  main.setCommandRunner(async (_file, args) => {
    cliInvocations.push(args)
    if (args[0] === 'show-chrome') {
      if (args.includes('orca-gem-active')) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            ok: true,
            window_shown: true,
            matched_session_id: 'int-gem-1',
            orca_session_id: 'orca-gem-active',
            conversation_url: 'https://gemini.google.com/app/chat_active',
            tab_action: 'activated',
            message: 'Restored Chrome and activated tab'
          })
        }
      }
      if (args.includes('orca-gem-cdp-err')) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            ok: true,
            window_shown: true,
            matched_session_id: 'int-cdp-1',
            orca_session_id: 'orca-gem-cdp-err',
            conversation_url: 'https://gemini.google.com/app/chat_cdp_err',
            tab_action: 'none',
            message:
              'Restored 1 dedicated Chrome window(s). Tab switch skipped (CDP error: connection refused on 127.0.0.1:9223)'
          })
        }
      }
      if (args.includes('orca-gem-offline')) {
        return {
          exitCode: 1,
          stderr: '',
          stdout: JSON.stringify({
            ok: false,
            window_shown: false,
            matched_session_id: 'int-off-1',
            orca_session_id: 'orca-gem-offline',
            conversation_url: 'https://gemini.google.com/app/chat_off',
            tab_action: 'none',
            message: 'No dedicated gemini-web-acp Chrome process found for port 9223.'
          })
        }
      }
      if (args.includes('orca-gem-unmatched')) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            ok: true,
            window_shown: false,
            matched_session_id: null,
            orca_session_id: null,
            conversation_url: null,
            tab_action: 'not_found',
            message: 'No matching Gemini session found; Chrome window kept hidden (--require-target).'
          })
        }
      }
      return {
        exitCode: 0,
        stderr: '',
        stdout: JSON.stringify({
          ok: true,
          window_shown: false,
          matched_session_id: null,
          orca_session_id: null,
          conversation_url: null,
          tab_action: 'not_found',
          message: 'No matching Gemini session found (--require-target)'
        })
      }
    }
    return { exitCode: 0, stderr: '', stdout: '' }
  })

  // Case 1: Active Gemini session -> passes --session, --cwd, --require-target, --json -> activated
  const host1 = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        workspaceId: 'ws-1',
        branch: 'main',
        displayName: 'Demo',
        terminals: [{ id: 'term-1', title: 'Gemini' }]
      },
      'agents.list': {
        agents: [
          {
            terminalId: 'term-1',
            title: 'Gemini Chat',
            agent: 'gemini',
            state: 'waiting',
            stateStartedAt: 1_700_000_000_000,
            sessionId: 'orca-gem-active'
          }
        ]
      },
      'workspace.list': {
        workspaces: [
          {
            id: 'ws-1',
            kind: 'worktree',
            name: 'Demo',
            path: 'C:\\Workspaces\\Demo',
            branch: 'main',
            hostId: 'local'
          }
        ],
        truncated: false
      }
    }
  })

  const worker1 = await mountWorker(main, { host: host1 })
  const res1 = await worker1.request('chrome.openCurrentSession')
  assert.equal(res1.ok, true)
  assert.equal(res1.windowShown, true)
  assert.equal(res1.tabAction, 'activated')
  assert.equal(res1.message, '已跳转当前会话标签页')
  assert.deepEqual(cliInvocations[cliInvocations.length - 1], [
    'show-chrome',
    '--session',
    'orca-gem-active',
    '--cwd',
    'C:\\Workspaces\\Demo',
    '--require-target',
    '--json'
  ])

  const cmdMsg = await worker1.command('open-current-session')
  assert.equal(cmdMsg, '已跳转当前会话标签页')
  assert.deepEqual(worker1.refusals, [])
  await worker1.deactivate()

  // Case 2: Pure Antigravity workspace (0 Gemini agents) -> NEVER calls show-chrome, never pops Chrome
  const callsBefore2 = cliInvocations.length
  const host2 = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        workspaceId: 'ws-agy',
        branch: 'main',
        displayName: 'AgyOnly',
        terminals: [{ id: 'term-agy', title: 'Antigravity' }]
      },
      'agents.list': {
        agents: [
          {
            terminalId: 'term-agy',
            title: 'Antigravity',
            agent: 'antigravity',
            state: 'working',
            stateStartedAt: 1_700_000_000_000,
            sessionId: 'agy-session-1'
          }
        ]
      },
      'workspace.list': {
        workspaces: [
          {
            id: 'ws-agy',
            kind: 'folder',
            name: 'AgyOnly',
            path: 'C:\\Workspaces\\AgyOnly',
            branch: null,
            hostId: 'local'
          }
        ],
        truncated: false
      }
    }
  })
  const worker2 = await mountWorker(main, { host: host2 })
  const res2 = await worker2.request('chrome.openCurrentSession')
  assert.equal(res2.ok, true)
  assert.equal(res2.windowShown, false)
  assert.equal(res2.tabAction, 'not_found')
  assert.equal(res2.message, '当前不是 Gemini Web 会话（如需查看后台浏览器，请点「显示 Chrome」）')
  assert.equal(
    cliInvocations.length,
    callsBefore2,
    'pure non-Gemini workspace must NOT invoke show-chrome or fall back to --cwd'
  )
  await worker2.deactivate()

  // Case 3: Mixed Bot folder (active/recent Antigravity + older done Gemini) -> NEVER calls show-chrome
  const callsBefore3 = cliInvocations.length
  const host3 = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        workspaceId: 'ws-bot',
        branch: 'main',
        displayName: 'Bot A',
        terminals: [
          { id: 't-agy', title: 'Home' },
          { id: 't-gem', title: 'Chat' }
        ]
      },
      'agents.list': {
        agents: [
          {
            terminalId: 't-agy',
            title: 'Home',
            agent: 'antigravity',
            state: 'done',
            stateStartedAt: 1_700_000_900_000,
            sessionId: 'agy-home-bot'
          },
          {
            terminalId: 't-gem',
            title: 'Chat',
            agent: 'gemini',
            state: 'done',
            stateStartedAt: 1_700_000_100_000,
            sessionId: 'orca-gem-old'
          }
        ]
      },
      'workspace.list': {
        workspaces: [
          {
            id: 'ws-bot',
            kind: 'folder',
            name: 'Bot A',
            path: 'C:\\Workspaces\\BotA',
            branch: null,
            hostId: 'local'
          }
        ],
        truncated: false
      }
    }
  })
  const worker3 = await mountWorker(main, { host: host3 })
  const res3 = await worker3.request('chrome.openCurrentSession')
  assert.equal(res3.ok, true)
  assert.equal(res3.windowShown, false)
  assert.equal(res3.tabAction, 'not_found')
  assert.equal(
    res3.message,
    '当前活跃会话为非 Gemini 会话，未弹出 Chrome（切到 Gemini 会话后再点，或点「显示 Chrome」）'
  )
  assert.equal(
    cliInvocations.length,
    callsBefore3,
    'mixed Bot folder dominated by Antigravity must NOT invoke show-chrome'
  )
  await worker3.deactivate()

  // Case 4: Mixed Bot folder where Gemini is active -> invokes show-chrome with --require-target
  const host4 = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        workspaceId: 'ws-bot-2',
        branch: 'main',
        displayName: 'Bot B',
        terminals: [
          { id: 't-agy', title: 'Home' },
          { id: 't-gem', title: 'Gemini' }
        ]
      },
      'agents.list': {
        agents: [
          {
            terminalId: 't-agy',
            title: 'Home',
            agent: 'antigravity',
            state: 'done',
            stateStartedAt: 1_700_000_900_000,
            sessionId: 'agy-home-2'
          },
          {
            terminalId: 't-gem',
            title: 'Gemini',
            agent: 'gemini',
            state: 'working',
            stateStartedAt: 1_700_000_100_000,
            sessionId: 'orca-gem-active'
          }
        ]
      },
      'workspace.list': {
        workspaces: [
          {
            id: 'ws-bot-2',
            kind: 'folder',
            name: 'Bot B',
            path: 'C:\\Workspaces\\BotB',
            branch: null,
            hostId: 'local'
          }
        ],
        truncated: false
      }
    }
  })
  const worker4 = await mountWorker(main, { host: host4 })
  const res4 = await worker4.request('chrome.openCurrentSession')
  assert.equal(res4.ok, true)
  assert.equal(res4.windowShown, true)
  assert.equal(res4.tabAction, 'activated')
  assert.ok(cliInvocations[cliInvocations.length - 1].includes('--require-target'))
  await worker4.deactivate()

  // Case 5: CDP error during tab switch -> MUST surface real CDP error, never "当前非 Gemini 会话"
  const host5 = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        workspaceId: 'ws-cdp',
        branch: 'main',
        displayName: 'CdpErr',
        terminals: [{ id: 't-gem', title: 'Gemini' }]
      },
      'agents.list': {
        agents: [
          {
            terminalId: 't-gem',
            title: 'Gemini',
            agent: 'gemini',
            state: 'working',
            stateStartedAt: 1_700_000_100_000,
            sessionId: 'orca-gem-cdp-err'
          }
        ]
      },
      'workspace.list': { workspaces: [], truncated: false }
    }
  })
  const worker5 = await mountWorker(main, { host: host5 })
  const res5 = await worker5.request('chrome.openCurrentSession')
  assert.equal(res5.ok, false)
  assert.match(res5.message, /CDP/)
  assert.doesNotMatch(res5.message, /非 Gemini/)
  await worker5.deactivate()

  // Case 6: Chrome offline (ok: false) -> surfaces real error, never "当前非 Gemini 会话"
  const host6 = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        workspaceId: 'ws-off',
        branch: 'main',
        displayName: 'Offline',
        terminals: [{ id: 't-gem', title: 'Gemini' }]
      },
      'agents.list': {
        agents: [
          {
            terminalId: 't-gem',
            title: 'Gemini',
            agent: 'gemini',
            state: 'working',
            stateStartedAt: 1_700_000_100_000,
            sessionId: 'orca-gem-offline'
          }
        ]
      },
      'workspace.list': { workspaces: [], truncated: false }
    }
  })
  const worker6 = await mountWorker(main, { host: host6 })
  const res6 = await worker6.request('chrome.openCurrentSession')
  assert.equal(res6.ok, false)
  assert.equal(res6.windowShown, false)
  assert.match(res6.message, /9223/)
  assert.doesNotMatch(res6.message, /非 Gemini/)
  await worker6.deactivate()

  // Case 7: --require-target returns window_shown: false / not_found -> reports honest hidden hint
  const host7 = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        workspaceId: 'ws-unmatched',
        branch: 'main',
        displayName: 'Unmatched',
        terminals: [{ id: 't-gem', title: 'Gemini' }]
      },
      'agents.list': {
        agents: [
          {
            terminalId: 't-gem',
            title: 'Gemini',
            agent: 'gemini',
            state: 'working',
            stateStartedAt: 1_700_000_100_000,
            sessionId: 'orca-gem-unmatched'
          }
        ]
      },
      'workspace.list': { workspaces: [], truncated: false }
    }
  })
  const worker7 = await mountWorker(main, { host: host7 })
  const res7 = await worker7.request('chrome.openCurrentSession')
  assert.equal(res7.ok, true)
  assert.equal(res7.windowShown, false)
  assert.equal(res7.tabAction, 'not_found')
  assert.match(res7.message, /未弹出 Chrome/)
  await worker7.deactivate()
})
