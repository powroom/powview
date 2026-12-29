import { describe, expect, test } from 'bun:test'
import { createSavedQuery, updateSavedQuery } from './saved-queries'

/** The bodies of the requests that a call sends. Each request answers with the same query. */
const sent: { method: string; path: string; body: unknown }[] = []
const realFetch = globalThis.fetch
const recordFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
  sent.push({
    method: String(init?.method),
    path: String(input),
    body: init?.body === undefined ? undefined : JSON.parse(String(init.body)),
  })
  const query = { id: 'a1b2c3d4', name: 'Q', sql: 'select 1', connectionId: null, database: null, check: true }
  return new Response(JSON.stringify(query), { headers: { 'content-type': 'application/json' } })
}) as typeof fetch

async function record(call: () => Promise<unknown>): Promise<unknown> {
  sent.length = 0
  globalThis.fetch = recordFetch
  try {
    await call()
  } finally {
    globalThis.fetch = realFetch
  }
  expect(sent).toHaveLength(1)
  return sent[0]?.body
}

describe('the check mark of saved queries', () => {
  test('a new query is sent with its check mark', async () => {
    const body = await record(() =>
      createSavedQuery({ name: 'Q', sql: 'select 1', connectionId: null, database: null, check: true }),
    )
    expect(body).toEqual({ name: 'Q', sql: 'select 1', connectionId: null, database: null, check: true })
  })

  test('a patch sends the mark only when it changes it', async () => {
    const marked = await record(() => updateSavedQuery({ id: 'a1b2c3d4', patch: { check: false } }))
    expect(marked).toEqual({ patch: { check: false } })

    const renamed = await record(() => updateSavedQuery({ id: 'a1b2c3d4', patch: { sql: 'select 2' } }))
    expect(renamed).toEqual({ patch: { sql: 'select 2' } })
    expect(Object.keys((renamed as { patch: object }).patch)).not.toContain('check')
  })
})
