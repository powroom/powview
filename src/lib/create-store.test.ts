import { describe, expect, test } from 'bun:test'
import { create, persist, type StateStorage } from './create-store'

interface Counter {
  count: number
  items: string[]
  label: string
  inc: () => void
  add: (item: string) => void
  setLabel: (label: string) => void
}

function counterInit(set: (partial: Partial<Counter>) => void, get: () => Counter): Counter {
  return {
    count: 0,
    items: [],
    label: 'start',
    inc: () => set({ count: get().count + 1 }),
    add: (item) => set({ items: [...get().items, item] }),
    setLabel: (label) => set({ label }),
  }
}

/** A string storage that keeps what was written, so tests can read the saved format. */
function fakeStorage(initial?: Record<string, string>) {
  const data = new Map<string, string>(Object.entries(initial ?? {}))
  const storage: StateStorage = {
    getItem: (name) => data.get(name) ?? null,
    setItem: (name, value) => {
      data.set(name, value)
    },
  }
  return { storage, data }
}

describe('create: set, get and subscribe', () => {
  test('object set merges into the state', () => {
    const useStore = create<Counter>()(counterInit)
    useStore.getState().setLabel('next')
    expect(useStore.getState().label).toBe('next')
    expect(useStore.getState().count).toBe(0)
    expect(typeof useStore.getState().inc).toBe('function')
  })

  test('function updater receives the current state', () => {
    const useStore = create<Counter>()(counterInit)
    useStore.getState().inc()
    useStore.setState((s) => ({ count: s.count + 10 }))
    expect(useStore.getState().count).toBe(11)
  })

  test('listeners run after the state changed', () => {
    const useStore = create<Counter>()(counterInit)
    const seen: number[] = []
    useStore.subscribe(() => seen.push(useStore.getState().count))
    useStore.getState().inc()
    useStore.getState().inc()
    expect(seen).toEqual([1, 2])
  })

  test('unsubscribe stops the listener', () => {
    const useStore = create<Counter>()(counterInit)
    let calls = 0
    const unsubscribe = useStore.subscribe(() => calls++)
    useStore.getState().inc()
    unsubscribe()
    useStore.getState().inc()
    expect(calls).toBe(1)
    expect(useStore.getState().count).toBe(2)
  })
})

describe('persist', () => {
  test('saves the state as JSON after each set, without functions', () => {
    const { storage, data } = fakeStorage()
    const useStore = create<Counter>()(persist(counterInit, { name: 'counter', storage }))
    useStore.getState().setLabel('saved')
    const raw = JSON.parse(data.get('counter') ?? 'null')
    expect(raw.label).toBe('saved')
    expect(raw.count).toBe(0)
    expect(typeof raw.inc).toBe('undefined')
  })

  test('a fresh store hydrates from what the first one saved', () => {
    const { storage } = fakeStorage()
    const first = create<Counter>()(persist(counterInit, { name: 'counter', storage }))
    first.getState().inc()
    first.getState().add('a')
    const second = create<Counter>()(persist(counterInit, { name: 'counter', storage }))
    expect(second.getState().count).toBe(1)
    expect(second.getState().items).toEqual(['a'])
  })

  test('saved keys are merged over the defaults', () => {
    const { storage } = fakeStorage({ counter: '{"count":3}' })
    const useStore = create<Counter>()(persist(counterInit, { name: 'counter', storage }))
    expect(useStore.getState().count).toBe(3)
    expect(useStore.getState().label).toBe('start')
  })

  test.each(['{not json', '"text"', '[1]', 'null'])('a saved %p leaves the defaults', (saved) => {
    const { storage } = fakeStorage({ counter: saved })
    const useStore = create<Counter>()(persist(counterInit, { name: 'counter', storage }))
    expect(Object.keys(useStore.getState())).toEqual(['count', 'items', 'label', 'inc', 'add', 'setLabel'])
    expect(useStore.getState().count).toBe(0)
  })

  test('setState saves too', () => {
    const { storage, data } = fakeStorage()
    const useStore = create<Counter>()(persist(counterInit, { name: 'counter', storage }))
    useStore.setState({ count: 7 })
    expect(JSON.parse(data.get('counter') ?? 'null').count).toBe(7)
  })

  test('a storage that throws does not break set or creation', () => {
    const broken: StateStorage = {
      getItem: () => {
        throw new Error('blocked')
      },
      setItem: () => {
        throw new Error('quota')
      },
    }
    const useStore = create<Counter>()(persist(counterInit, { name: 'counter', storage: broken }))
    expect(() => useStore.getState().inc()).not.toThrow()
    expect(useStore.getState().count).toBe(1)
  })
})
