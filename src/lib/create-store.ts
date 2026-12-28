// A small store for state that several parts of the page share. `create` makes a store together
// with its React hook, and `persist` keeps the state in localStorage.
import { useSyncExternalStore } from 'react'
import { isRecord } from '@/lib/utils'

type SetState<T> = (partial: Partial<T> | ((state: T) => Partial<T>)) => void

type GetState<T> = () => T

interface StoreApi<T> {
  /** Merges the given fields into the state and tells the listeners. */
  setState: SetState<T>
  getState: GetState<T>
  /** Calls the listener after every change, until the returned function is called. */
  subscribe: (listener: () => void) => () => void
}

type StateCreator<T> = (set: SetState<T>, get: GetState<T>, api: StoreApi<T>) => T

interface StoreHook<T> extends StoreApi<T> {
  (): T
  <U>(select: (state: T) => U): U
}

/** Synchronous string storage, the same shape as the Web Storage API. */
export type StateStorage = Pick<Storage, 'getItem' | 'setItem'>

interface PersistOptions {
  /** the key in the storage */
  name: string
  /** default: localStorage */
  storage?: StateStorage
}

/**
 * Wraps the function that makes the first state: the saved fields replace the ones it returns, and
 * every change is saved as JSON. The page works without its storage, which a browser can block or
 * fill up: then the state only lives as long as the page.
 */
export function persist<T extends object>(
  createState: StateCreator<T>,
  { name, storage }: PersistOptions,
): StateCreator<T> {
  const load = (): object => {
    try {
      const saved: unknown = JSON.parse((storage ?? localStorage).getItem(name) ?? '{}')
      return isRecord(saved) ? saved : {}
    } catch (error) {
      console.warn(`[persist] could not read "${name}"`, error)
      return {}
    }
  }
  const save = (state: T) => {
    try {
      ;(storage ?? localStorage).setItem(name, JSON.stringify(state))
    } catch (error) {
      console.warn(`[persist] could not save "${name}"`, error)
    }
  }
  return (set, get, api) => {
    api.subscribe(() => save(get()))
    return { ...createState(set, get, api), ...load() }
  }
}

/**
 * Creates a store: `const useStore = create<State>()((set, get) => ({ ... }))`. The hook returns the
 * whole state, or the part that a selector picks. A selector must return a part of the state or a
 * plain value, not a new object: React compares the results to know whether to render again.
 */
export function create<T extends object>() {
  return (createState: StateCreator<T>): StoreHook<T> => {
    const listeners = new Set<() => void>()
    const api: StoreApi<T> = {
      setState: (partial) => {
        state = { ...state, ...(typeof partial === 'function' ? partial(state) : partial) }
        listeners.forEach((listener) => listener())
      },
      getState: () => state,
      subscribe: (listener) => {
        listeners.add(listener)
        return () => listeners.delete(listener)
      },
    }
    let state = createState(api.setState, api.getState, api)

    const useStore = <U>(select?: (state: T) => U): T | U =>
      useSyncExternalStore(api.subscribe, () => (select ? select(state) : state))

    return Object.assign(useStore as StoreHook<T>, api)
  }
}
