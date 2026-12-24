import { defineCheck } from 'orca/testing'

const NOW = 1_766_600_000_000

export default defineCheck({
  healthy: {
    storage: {
      usageState: {
        snapshot: {
          fetched_at_ms: NOW,
          plan: 'PRO',
          current_usage: { label: 'Current usage', percent: 24, reset_text: 'Resets at 6:59' },
          weekly_limit: { label: 'Weekly limit', percent: 5, reset_text: 'Resets on 29 Dec at 20:59' },
          extra_usage: 'Off',
          source_url: 'https://gemini.google.com/usage',
          stale: false,
          error: null
        },
        refreshing: false,
        lastError: null,
        binaryPath: 'D:\\Other\\projects\\gemini-web-acp\\target\\release\\gemini-web-acp.exe'
      }
    }
  },
  warning: {
    storage: {
      usageState: {
        snapshot: {
          fetched_at_ms: NOW - 180_000,
          plan: 'PRO',
          current_usage: { label: 'Current usage', percent: 72, reset_text: 'Resets at 14:30' },
          weekly_limit: { label: 'Weekly limit', percent: 35, reset_text: 'Resets on 29 Dec at 20:59' },
          extra_usage: 'Off',
          source_url: 'https://gemini.google.com/usage',
          stale: false,
          error: null
        },
        refreshing: false,
        lastError: null,
        binaryPath: null
      }
    }
  },
  offline: {
    storage: {
      usageState: {
        snapshot: {
          fetched_at_ms: NOW - 600_000,
          plan: 'PRO',
          current_usage: { label: 'Current usage', percent: 88, reset_text: 'Resets at 14:30' },
          weekly_limit: { label: 'Weekly limit', percent: 40, reset_text: 'Resets on 29 Dec at 20:59' },
          extra_usage: 'Off',
          source_url: 'https://gemini.google.com/usage',
          stale: true,
          error: 'Chrome CDP unreachable at http://127.0.0.1:9223'
        },
        refreshing: false,
        lastError: 'Chrome CDP unreachable at http://127.0.0.1:9223',
        binaryPath: null
      }
    }
  }
})
