import { afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { ApiError } from '@/api/client'
import { fetchJobs } from '@/api/jobs'
import { createQueryClient } from './query-client'

type Retry = (failureCount: number, error: Error) => boolean

const realFetch = globalThis.fetch
let assigned: string[] = []

/** A browser window that only has what the redirect reads and writes. */
function stubWindow() {
  assigned = []
  Object.assign(globalThis, {
    window: {
      location: {
        pathname: '/c/shop',
        search: '?t=1',
        assign: (url: string) => assigned.push(url),
      },
    },
  })
}

function answerWith(status: number, body: unknown) {
  globalThis.fetch = (async (_request: RequestInfo | URL) =>
    new Response(JSON.stringify(body), {
      status,
      headers: { 'content-type': 'application/json' },
    })) as typeof fetch
}

beforeEach(stubWindow)

afterEach(() => {
  globalThis.fetch = realFetch
  delete (globalThis as { window?: unknown }).window
})

describe('an expired session', () => {
  test('in the job list that is polled leads to the sign-in page', async () => {
    answerWith(401, { error: { code: 'unauthenticated', message: 'Sign in to continue.' } })
    const client = createQueryClient()
    const failure = await client.fetchQuery({ queryKey: ['jobs'], queryFn: fetchJobs }).catch((e: unknown) => e)
    expect(failure).toBeInstanceOf(ApiError)
    expect(failure).toMatchObject({ status: 401, code: 'unauthenticated', message: 'Sign in to continue.' })
    expect(assigned).toEqual(['/login?redirect=%2Fc%2Fshop%3Ft%3D1'])
  })

  test('is not a redirect on the sign-in page itself', async () => {
    answerWith(401, { error: { code: 'unauthenticated', message: 'Wrong username or password.' } })
    ;(globalThis as { window: { location: { pathname: string } } }).window.location.pathname = '/login'
    const client = createQueryClient()
    await client.fetchQuery({ queryKey: ['jobs'], queryFn: fetchJobs }).catch(() => undefined)
    expect(assigned).toEqual([])
  })
})

describe('retries', () => {
  const retryOf = (client = createQueryClient()) => client.getDefaultOptions().queries?.retry as Retry

  test('a 4xx answer is never tried again, whatever its text', () => {
    const retry = retryOf()
    expect(retry(0, new ApiError(404, 'not_found', 'No such table.'))).toBe(false)
    expect(retry(0, new ApiError(400, 'database_error', 'permission denied for table t'))).toBe(false)
    expect(retry(0, new ApiError(401, 'unauthenticated', 'Sign in to continue.'))).toBe(false)
  })

  test('a server error or a call without an answer is tried once', () => {
    const retry = retryOf()
    expect(retry(0, new ApiError(500, 'internal', 'Something broke.'))).toBe(true)
    expect(retry(1, new ApiError(500, 'internal', 'Something broke.'))).toBe(false)
    expect(retry(0, new TypeError('Failed to fetch'))).toBe(true)
    expect(retry(1, new TypeError('Failed to fetch'))).toBe(false)
  })
})
