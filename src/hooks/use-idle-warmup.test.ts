import { afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { scheduleIdle } from './use-idle-warmup'

// The scheduling reads `window`, which bun does not have: a stand-in with the calls under test.
const hadWindow = 'window' in globalThis
const realWindow = (globalThis as { window?: unknown }).window
const setWindow = (fake: object) => {
  ;(globalThis as { window?: unknown }).window = fake
}

let calls: string[]

beforeEach(() => {
  calls = []
})
afterEach(() => {
  if (hadWindow) (globalThis as { window?: unknown }).window = realWindow
  else delete (globalThis as { window?: unknown }).window
})

describe('scheduleIdle', () => {
  test('uses requestIdleCallback when the browser has it', () => {
    setWindow({
      requestIdleCallback: (cb: () => void) => {
        calls.push('request')
        cb()
        return 7
      },
      cancelIdleCallback: (id: number) => calls.push(`cancel ${id}`),
      setTimeout: () => {
        calls.push('timeout')
        return 0
      },
      clearTimeout: () => undefined,
    })
    const cancel = scheduleIdle(() => calls.push('warm'), 1500)
    cancel()
    expect(calls).toEqual(['request', 'warm', 'cancel 7'])
  })

  test('falls back to a timer where requestIdleCallback is missing (Safari)', () => {
    let delay = -1
    let fire: (() => void) | undefined
    setWindow({
      setTimeout: (cb: () => void, ms: number) => {
        delay = ms
        fire = cb
        return 3
      },
      clearTimeout: (id: number) => calls.push(`clear ${id}`),
    })
    const cancel = scheduleIdle(() => calls.push('warm'), 1000)
    expect(delay).toBe(1000)
    fire!()
    expect(calls).toEqual(['warm'])
    cancel()
    expect(calls).toEqual(['warm', 'clear 3'])
  })
})
