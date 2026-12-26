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

  // 3. Pure non-Gemini workspace returns null sessionId + hasGeminiAgents=false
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

  // 4. Mixed Bot folder: active Antigravity + done Gemini still preserves Gemini fallback hints
  //    (no brittle heuristic blocking before profile-state.db!)
  const mixedActiveAgy = main.selectBestGeminiSession(
    [
      {
        terminalId: 't-gem',
        title: 'Gemini',
        agent: 'gemini',
        state: 'done',
        stateStartedAt: 100_000,
        sessionId: 'orca-done-older'
      },
      {
        terminalId: 't-agy',
        title: 'Home',
        agent: 'antigravity',
        state: 'working',
        stateStartedAt: 900_000,
        sessionId: 'agy-home'
      }
    ],
    [{ id: 't-gem' }, { id: 't-agy' }],
    [],
    localMap,
    new Map()
  )
  assert.equal(mixedActiveAgy.sessionId, 'orca-done-older')
  assert.deepEqual(mixedActiveAgy.candidateSessionIds, ['orca-done-older'])
  assert.equal(mixedActiveAgy.hasGeminiAgents, true)
  assert.equal(mixedActiveAgy.hasNonGeminiAgents, true)
})

test('chrome.openCurrentSession delegates authoritatively via --worktree, handles foreground_verified=false, Scenarios A-H, and pure fallback', async () => {
  const cliInvocations: string[][] = []
  main.setCommandRunner(async (_file, args) => {
    cliInvocations.push(args)
    if (args[0] === 'show-chrome') {
      if (args.includes('ws-1')) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            ok: true,
            window_shown: true,
            foreground_verified: true,
            resolved_from: 'orca_active_tab',
            active_provider: 'gemini',
            matched_session_id: 'int-gem-1',
            orca_session_id: 'orca-gem-active',
            conversation_url: 'https://gemini.google.com/app/chat_active',
            tab_action: 'activated',
            message: 'Restored Chrome and activated tab'
          })
        }
      }
      if (args.includes('ws-agy')) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            ok: true,
            window_shown: false,
            foreground_verified: false,
            resolved_from: 'orca_active_tab',
            active_provider: 'antigravity',
            matched_session_id: null,
            orca_session_id: 'agy-session-1',
            conversation_url: null,
            tab_action: 'non_gemini_session',
            message:
              '当前标签页为 antigravity 会话，非 Gemini Web 会话（如需查看后台浏览器，请点「显示 Chrome」）'
          })
        }
      }
      if (args.includes('ws-bot-mixed-gem')) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            ok: true,
            window_shown: true,
            foreground_verified: true,
            resolved_from: 'orca_active_tab',
            active_provider: 'gemini',
            matched_session_id: 'int-gem-older',
            orca_session_id: 'orca-gem-old',
            conversation_url: 'https://gemini.google.com/app/chat_older',
            tab_action: 'activated',
            message: 'Restored Chrome and activated older Gemini tab'
          })
        }
      }
      if (args.includes('ws-fg-blocked')) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            ok: true,
            window_shown: true,
            foreground_verified: false,
            resolved_from: 'orca_active_tab',
            active_provider: 'gemini',
            matched_session_id: 'int-fg-1',
            orca_session_id: 'orca-fg-1',
            conversation_url: 'https://gemini.google.com/app/chat_fg',
            tab_action: 'activated',
            message: 'Restored Chrome but foreground activation was denied by OS'
          })
        }
      }
      if (args.includes('ws-non-agent-tab')) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            ok: true,
            window_shown: false,
            foreground_verified: false,
            resolved_from: 'orca_active_tab',
            active_provider: null,
            matched_session_id: null,
            orca_session_id: null,
            conversation_url: null,
            tab_action: 'not_agent_tab',
            message: '当前标签页不是 AI 会话标签页（如需查看后台浏览器，请点「显示 Chrome」）'
          })
        }
      }
      if (args.includes('ws-not-started')) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            ok: true,
            window_shown: false,
            foreground_verified: false,
            resolved_from: 'orca_active_tab',
            active_provider: 'gemini',
            matched_session_id: null,
            orca_session_id: 'orca-new-gem',
            conversation_url: null,
            tab_action: 'not_started',
            message: '当前 Gemini 会话尚未开始对话（发一条消息后再试，或点「显示 Chrome」）'
          })
        }
      }
      if (args.includes('ws-live-turn')) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            ok: true,
            window_shown: true,
            foreground_verified: true,
            resolved_from: 'orca_active_tab',
            active_provider: 'gemini',
            matched_session_id: 'int-live-1',
            orca_session_id: 'orca-live-1',
            conversation_url: 'https://gemini.google.com/app',
            tab_action: 'activated_live_turn',
            message: 'Activated live in-progress turn tab'
          })
        }
      }
      if (args.includes('ws-cdp')) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            ok: true,
            window_shown: true,
            foreground_verified: true,
            resolved_from: 'orca_active_tab',
            active_provider: 'gemini',
            matched_session_id: 'int-cdp-1',
            orca_session_id: 'orca-gem-cdp-err',
            conversation_url: 'https://gemini.google.com/app/chat_cdp_err',
            tab_action: 'none',
            message:
              'Restored 1 dedicated Chrome window(s). Tab switch skipped (CDP error: connection refused on 127.0.0.1:9223)'
          })
        }
      }
      if (args.includes('ws-off')) {
        return {
          exitCode: 1,
          stderr: '',
          stdout: JSON.stringify({
            ok: false,
            window_shown: false,
            foreground_verified: false,
            resolved_from: 'orca_active_tab',
            active_provider: 'gemini',
            matched_session_id: 'int-off-1',
            orca_session_id: 'orca-gem-offline',
            conversation_url: 'https://gemini.google.com/app/chat_off',
            tab_action: 'none',
            message: 'No dedicated gemini-web-acp Chrome process found for port 9223.'
          })
        }
      }
      if (args.includes('ws-unmatched')) {
        return {
          exitCode: 0,
          stderr: '',
          stdout: JSON.stringify({
            ok: true,
            window_shown: false,
            foreground_verified: false,
            resolved_from: 'agents_list_fallback',
            active_provider: null,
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
          foreground_verified: false,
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

  // Case 1: Active Gemini session -> passes --worktree, --session, --cwd, --require-target, --json -> activated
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
  assert.equal(res1.foregroundVerified, true)
  assert.equal(res1.resolvedFrom, 'orca_active_tab')
  assert.equal(res1.activeProvider, 'gemini')
  assert.equal(res1.tabAction, 'activated')
  assert.equal(res1.message, '已跳转当前会话标签页')
  assert.deepEqual(cliInvocations[cliInvocations.length - 1], [
    'show-chrome',
    '--worktree',
    'ws-1',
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

  // Case 2: Workspace with workspaceId & 0 Gemini agents still delegates to show-chrome --worktree
  //         so profile-state.db can handle both cold Gemini tabs and non-Gemini tabs deterministically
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
      'workspace.list': { workspaces: [], truncated: false }
    }
  })
  const worker2 = await mountWorker(main, { host: host2 })
  const res2 = await worker2.request('chrome.openCurrentSession')
  assert.equal(res2.ok, true)
  assert.equal(res2.windowShown, false)
  assert.equal(res2.foregroundVerified, false)
  assert.equal(res2.activeProvider, 'antigravity')
  assert.equal(res2.tabAction, 'non_gemini_session')
  assert.match(res2.message, /antigravity/)
  assert.deepEqual(cliInvocations[cliInvocations.length - 1], [
    'show-chrome',
    '--worktree',
    'ws-agy',
    '--require-target',
    '--json'
  ])
  await worker2.deactivate()

  // Case 3: Mixed Bot folder (active/more-recent Antigravity + older done Gemini) -> NO heuristic block!
  //         Delegates to show-chrome --worktree so clicking an older Gemini tab succeeds cleanly.
  const host3 = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        workspaceId: 'ws-bot-mixed-gem',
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
            state: 'working',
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
            id: 'ws-bot-mixed-gem',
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
  assert.equal(res3.windowShown, true)
  assert.equal(res3.foregroundVerified, true)
  assert.equal(res3.tabAction, 'activated')
  assert.equal(res3.matchedSessionId, 'int-gem-older')
  assert.equal(res3.message, '已跳转当前会话标签页')
  assert.ok(cliInvocations[cliInvocations.length - 1].includes('--worktree'))
  assert.ok(cliInvocations[cliInvocations.length - 1].includes('ws-bot-mixed-gem'))
  assert.ok(cliInvocations[cliInvocations.length - 1].includes('--require-target'))
  await worker3.deactivate()

  // Case 4: window_shown=true && foreground_verified=false -> honest OS-blocked foreground message
  const host4 = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        workspaceId: 'ws-fg-blocked',
        branch: 'main',
        displayName: 'FgBlocked',
        terminals: [{ id: 't-gem', title: 'Gemini' }]
      },
      'agents.list': { agents: [] },
      'workspace.list': { workspaces: [], truncated: false }
    }
  })
  const worker4 = await mountWorker(main, { host: host4 })
  const res4 = await worker4.request('chrome.openCurrentSession')
  assert.equal(res4.ok, true)
  assert.equal(res4.windowShown, true)
  assert.equal(res4.foregroundVerified, false)
  assert.equal(
    res4.message,
    '已切好目标标签页，但 Windows 阻止了窗口置顶，请点击任务栏 Chrome 图标'
  )
  await worker4.deactivate()

  // Case 5: Non-AI tab, brand-new unstarted Gemini chat, and live in-progress turn tab (Scenario H)
  const hostNonAgent = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        workspaceId: 'ws-non-agent-tab',
        branch: 'main',
        displayName: 'TerminalTab',
        terminals: []
      },
      'agents.list': { agents: [] },
      'workspace.list': { workspaces: [], truncated: false }
    }
  })
  const wNonAgent = await mountWorker(main, { host: hostNonAgent })
  const rNonAgent = await wNonAgent.request('chrome.openCurrentSession')
  assert.equal(rNonAgent.ok, true)
  assert.equal(rNonAgent.windowShown, false)
  assert.equal(rNonAgent.tabAction, 'not_agent_tab')
  assert.match(rNonAgent.message, /不是 AI 会话标签页/)
  await wNonAgent.deactivate()

  const hostNotStarted = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        workspaceId: 'ws-not-started',
        branch: 'main',
        displayName: 'NewGem',
        terminals: []
      },
      'agents.list': { agents: [] },
      'workspace.list': { workspaces: [], truncated: false }
    }
  })
  const wNotStarted = await mountWorker(main, { host: hostNotStarted })
  const rNotStarted = await wNotStarted.request('chrome.openCurrentSession')
  assert.equal(rNotStarted.ok, true)
  assert.equal(rNotStarted.windowShown, false)
  assert.equal(rNotStarted.tabAction, 'not_started')
  assert.match(rNotStarted.message, /尚未开始对话/)
  await wNotStarted.deactivate()

  const hostLiveTurn = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        workspaceId: 'ws-live-turn',
        branch: 'main',
        displayName: 'LiveTurn',
        terminals: []
      },
      'agents.list': { agents: [] },
      'workspace.list': { workspaces: [], truncated: false }
    }
  })
  const wLiveTurn = await mountWorker(main, { host: hostLiveTurn })
  const rLiveTurn = await wLiveTurn.request('chrome.openCurrentSession')
  assert.equal(rLiveTurn.ok, true)
  assert.equal(rLiveTurn.windowShown, true)
  assert.equal(rLiveTurn.foregroundVerified, true)
  assert.equal(rLiveTurn.tabAction, 'activated_live_turn')
  assert.equal(rLiveTurn.message, '已跳转正在生成的当前会话标签页')
  await wLiveTurn.deactivate()

  // Case 6: Pure fallback when workspaceId is absent AND agents.list() has 0 Gemini agents -> skips CLI
  const callsBeforePureFallback = cliInvocations.length
  const hostNoWs = mockHost({
    results: {
      'statusBar.update': { ok: true },
      'workspace.readContext': {
        branch: 'main',
        displayName: 'NoWsId',
        terminals: []
      },
      'agents.list': {
        agents: [
          {
            terminalId: 't-only-agy',
            title: 'Antigravity',
            agent: 'antigravity',
            state: 'working',
            stateStartedAt: 1_700_000_000_000,
            sessionId: 'agy-no-ws'
          }
        ]
      }
    }
  })
  const wNoWs = await mountWorker(main, { host: hostNoWs })
  const rNoWs = await wNoWs.request('chrome.openCurrentSession')
  assert.equal(rNoWs.ok, true)
  assert.equal(rNoWs.windowShown, false)
  assert.equal(rNoWs.tabAction, 'not_found')
  assert.equal(
    cliInvocations.length,
    callsBeforePureFallback,
    'pure fallback without workspaceId and 0 Gemini agents must skip CLI'
  )
  await wNoWs.deactivate()

  // Case 7: CDP error during tab switch -> MUST surface real CDP error, never "当前非 Gemini 会话"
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

  // Case 8: Chrome offline (ok: false) -> surfaces real error, never "当前非 Gemini 会话"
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

  // Case 9: --require-target returns window_shown: false / not_found -> reports honest hidden hint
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
