import { describe, expect, test } from 'bun:test'
import { createMemoryHistory, createRootRoute, createRoute, createRouter } from '@tanstack/react-router'
import { apiGet, apiSend, pathSegment } from './client'

/**
 * Object names that must reach the server and the router unchanged. A trailing space, a slash, a
 * percent sign, a question mark and a hash all end up in a URL. "." and ".." are left out: a browser
 * resolves them as path segments before the router sees them.
 */
const NAMES = ['shop ', ' shop', 'a/b', 'a%b', '100%25', 'x%2Fy', 'what?', 'a#b', 'a b', 'tab\tx', 'é ü', '"q"', 'a\\b']

/** The table route of the app, with the same path. Only the path matters for names. */
const root = createRootRoute()
const table = createRoute({ getParentRoute: () => root, path: '/c/$connId/$db/t/$schema/$table' })
const routeTree = root.addChildren([table])

describe('names in router links', () => {
  test.each(NAMES)('the table name %p comes back from the router unchanged', async (name) => {
    const router = createRouter({
      routeTree,
      history: createMemoryHistory({ initialEntries: ['/c/c1/x/t/public/x'] }),
    })
    const location = router.buildLocation({
      to: '/c/$connId/$db/t/$schema/$table',
      params: { connId: 'c1', db: name, schema: 'public', table: name },
    })
    router.history.push(location.href)
    await router.load()
    expect(router.state.matches.at(-1)?.params).toMatchObject({ db: name, table: name })
  })
})

describe('names in API calls', () => {
  // Records the URL of each request and answers with an empty list.
  const requests: string[] = []
  const realFetch = globalThis.fetch
  const recordFetch = (async (input: RequestInfo | URL) => {
    requests.push(String(input))
    return new Response('[]', { headers: { 'content-type': 'application/json' } })
  }) as typeof fetch

  test.each(NAMES)('the database name %p is sent in the query string and in the path', async (name) => {
    requests.length = 0
    globalThis.fetch = recordFetch
    try {
      await apiGet('/api/databases', { connectionId: 'c1', scope: name })
      await apiSend('PUT', `/api/databases/${pathSegment(name)}`, { connectionId: 'c1' })
    } finally {
      globalThis.fetch = realFetch
    }
    const [query, put] = requests.map((r) => new URL(r, 'http://localhost'))
    expect(query.searchParams.get('scope')).toBe(name)
    expect(decodeURIComponent(put.pathname.slice('/api/databases/'.length))).toBe(name)
  })
})
