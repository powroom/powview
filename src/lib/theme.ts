import { useSyncExternalStore } from 'react'

export type Theme = 'light' | 'dark' | 'system'

export const THEME_KEY = 'dbx-theme'
const listeners = new Set<() => void>()

function read(): Theme {
  try {
    const t = localStorage.getItem(THEME_KEY)
    return t === 'light' || t === 'dark' ? t : 'system'
  } catch {
    return 'system'
  }
}

function apply(theme: Theme) {
  const dark = theme === 'dark' || (theme === 'system' && window.matchMedia('(prefers-color-scheme: dark)').matches)
  document.documentElement.classList.toggle('dark', dark)
}

export function setTheme(theme: Theme) {
  try {
    localStorage.setItem(THEME_KEY, theme)
  } catch {
    // storage unavailable: still apply for this session
  }
  apply(theme)
  listeners.forEach((l) => l())
}

/** Keeps the page in the system's scheme while the theme is "system". Called once, when the app starts. */
export function followSystemTheme() {
  window.matchMedia('(prefers-color-scheme: dark)').addEventListener('change', () => apply(read()))
}

function subscribe(cb: () => void) {
  listeners.add(cb)
  return () => listeners.delete(cb)
}

export function useTheme(): { theme: Theme } {
  return { theme: useSyncExternalStore(subscribe, read) }
}
