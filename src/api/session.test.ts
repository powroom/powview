import { afterEach, expect, spyOn, test } from 'bun:test'
import { readFileSync } from 'node:fs'
import { authState } from './session'

const fetched = spyOn(globalThis, 'fetch')
afterEach(() => fetched.mockReset())

// The browser uses a preloaded answer only for a request with the same URL, mode and credentials.
// With any other one it would ask the server twice.
test('index.html preloads the request of authState', async () => {
  fetched.mockResolvedValue(Response.json({ authenticated: false }))
  await authState()
  const [url, init] = fetched.mock.calls[0]!
  const html = readFileSync(new URL('../../index.html', import.meta.url), 'utf8')
  expect(html).toContain(`<link rel="preload" href="${url}" as="fetch" crossorigin="anonymous" />`)
  // crossorigin="anonymous" is the mode `cors`, which is the default of fetch, with these credentials
  expect(init?.credentials).toBe('same-origin')
  expect(init?.mode).toBeUndefined()
})
