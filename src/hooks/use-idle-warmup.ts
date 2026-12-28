import { useEffect } from 'react'

/**
 * Calls `warm` when the browser is idle, so that code or data the user is likely to need is ready
 * before they ask for it. Returns a function that cancels the call. Browsers without
 * requestIdleCallback (Safari) call `warm` after `fallbackMs` instead.
 */
export function scheduleIdle(warm: () => void, fallbackMs: number): () => void {
  if (typeof window.requestIdleCallback === 'function') {
    const id = window.requestIdleCallback(warm)
    return () => window.cancelIdleCallback(id)
  }
  const timer = window.setTimeout(warm, fallbackMs)
  return () => window.clearTimeout(timer)
}

/**
 * Runs `scheduleIdle` once per mount. `warm` must be a stable function (a module-level one), so
 * that the call is not made again on each render.
 */
export function useIdleWarmup(warm: () => void, fallbackMs: number): void {
  useEffect(() => scheduleIdle(warm, fallbackMs), [warm, fallbackMs])
}
