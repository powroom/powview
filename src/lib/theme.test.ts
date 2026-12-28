import { describe, expect, test } from 'bun:test'
import { readFileSync } from 'node:fs'
import { THEME_KEY } from './theme'

// index.html applies the theme before the first paint, so it repeats the rules of theme.ts.
// These tests run that inline script and check that it agrees with the app.
const html = readFileSync(new URL('../../index.html', import.meta.url), 'utf8')
let script = ''
new HTMLRewriter()
  .on('script:not([src])', {
    text(chunk) {
      script += chunk.text
    },
  })
  .transform(html)
if (!script) throw new Error('index.html has no inline theme script')

/** Runs the inline script with a stored value (`THROW`: storage is blocked) and a system preference. */
function boot(stored: string | null | 'THROW', systemDark: boolean) {
  const keys: string[] = []
  const classes = new Set<string>()
  const storage = {
    getItem(key: string) {
      keys.push(key)
      if (stored === 'THROW') throw new Error('storage is blocked')
      return stored
    },
  }
  const documentStub = {
    documentElement: {
      classList: {
        toggle(name: string, on: boolean) {
          if (on) classes.add(name)
          else classes.delete(name)
        },
      },
    },
  }
  const matchMediaStub = (query: string) => ({ matches: query === '(prefers-color-scheme: dark)' && systemDark })
  new Function('localStorage', 'document', 'matchMedia', script)(storage, documentStub, matchMediaStub)
  return { dark: classes.has('dark'), keys }
}

describe('the inline theme script', () => {
  test('reads the same key as theme.ts', () => {
    expect(boot(null, false).keys).toEqual([THEME_KEY])
  })

  test.each([
    ['dark', true, true],
    ['dark', false, true],
    ['light', true, false],
    ['system', true, true],
    ['system', false, false],
    [null, true, true],
    ['sepia', true, true],
    ['THROW', true, true],
    ['THROW', false, false],
  ] as const)('stored %p with a dark system (%p) is dark: %p', (stored, systemDark, dark) => {
    expect(boot(stored, systemDark).dark).toBe(dark)
  })
})
