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

  // 3. Non-Gemini workspace returns null sessionId + hasNonGeminiAgents=true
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
  assert.equal(pickedNonGemini.hasNonGeminiAgents, true)
})

test('chrome.openCurrentSession and open-current-session command pass --session, --cwd fallback, and handle non-Gemini gracefully', async () => {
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
      if (args.includes('--cwd') && args.includes('C:\\Workspaces\\FallbackRepo')) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            ok: true,
            window_shown: true,
            matched_session_id: 'int-cwd-1',
            orca_session_id: 'orca-cwd-1',
            conversation_url: 'https://gemini.google.com/app/chat_cwd',
            tab_action: 'opened',
            message: 'Restored Chrome and opened tab'
          })
        }
      }
      return {
        exitCode: 0,
        stderr: '',
        stdout: JSON.stringify({
          ok: true,
          window_shown: true,
          matched_session_id: null,
          orca_session_id: null,
          conversation_url: null,
          tab_action: 'not_found',
          message: 'Restored Chrome; no session matched'
        })
      }
    }
    return { exitCode: 0, stderr: '', stdout: '' }
  })

  // Case 1: Active Gemini session -> --session + --cwd + --json -> activated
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
      'agent.listSessions': {
        sessions: [
          {
            sessionId: 'orca-gem-active',
            agent: 'gemini',
            title: 'Gemini Chat',
            workspaceId: 'ws-1',
            hostId: 'local',
            branch: 'main',
            createdAt: 1_700_000_000_000,
            updatedAt: 1_700_000_100_000,
            messageCount: 2,
            totalTokens: 100,
            running: true
          }
        ],
        truncated: false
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
    '--json'
  ])

  const cmdMsg = await worker1.command('open-current-session')
  assert.equal(cmdMsg, '已跳转当前会话标签页')
  assert.deepEqual(worker1.refusals, [])
  await worker1.deactivate()

  // Case 2: No Gemini session in agents.list -> falls back to --cwd from workspace.list() -> opened
  const host2 = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        workspaceId: 'ws-2',
        branch: 'main',
        displayName: 'FallbackRepo',
        terminals: []
      },
      'agents.list': { agents: [] },
      'agent.listSessions': { sessions: [], truncated: false },
      'workspace.list': {
        workspaces: [
          {
            id: 'ws-2',
            kind: 'folder',
            name: 'FallbackRepo',
            path: 'C:\\Workspaces\\FallbackRepo',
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
  assert.equal(res2.tabAction, 'opened')
  assert.equal(res2.message, '已在新标签页打开当前会话')
  assert.deepEqual(cliInvocations[cliInvocations.length - 1], [
    'show-chrome',
    '--cwd',
    'C:\\Workspaces\\FallbackRepo',
    '--json'
  ])
  assert.deepEqual(worker2.refusals, [])
  await worker2.deactivate()

  // Case 3: Non-Gemini chat (Antigravity) with no matching workspace session -> shows Chrome with honest hint
  const host3 = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        workspaceId: 'ws-3',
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
      'agent.listSessions': { sessions: [], truncated: false },
      'workspace.list': { workspaces: [], truncated: false }
    }
  })
  const worker3 = await mountWorker(main, { host: host3 })
  const res3 = await worker3.request('chrome.openCurrentSession')
  assert.equal(res3.ok, true)
  assert.equal(res3.windowShown, true)
  assert.equal(res3.message, '当前非 Gemini 会话，已显示 Chrome')
  assert.deepEqual(cliInvocations[cliInvocations.length - 1], ['show-chrome', '--json'])
  assert.deepEqual(worker3.refusals, [])
  await worker3.deactivate()
})
