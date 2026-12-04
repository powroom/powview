/**
 * The browser's transport to the pow/view server: plain `fetch` calls to the REST routes under
 * `/api`, replacing the former TanStack server-function transport. Every `*.functions.ts` export
 * keeps the same `{ data }` call shape and the same resolved value, so components never see the
 * change.
 *
 * Errors carry the server's own message. A 401 from a private route is the session gate's answer,
 * so it becomes the `UNAUTHENTICATED` sentinel the query client already watches for; sign-in keeps
 * the server's message, because a wrong password is also a 401.
 */

/** The arguments a former server function took. */
export interface FnArgs<T> {
  data: T
}

/** Query-string values; `undefined` and `null` are left out. */
export type QueryParams = Record<string, string | number | boolean | null | undefined>

interface RequestOptions {
  /** Keep the server's message on 401 (sign-in), instead of the `UNAUTHENTICATED` sentinel. */
  keepAuthMessage?: boolean
}

/** The sentinel `src/integrations/tanstack-query/root-provider.tsx` redirects on. */
const UNAUTHENTICATED = 'UNAUTHENTICATED'

function withQuery(path: string, query: QueryParams | undefined): string {
  if (!query) return path
  const search = new URLSearchParams()
  for (const [key, value] of Object.entries(query)) {
    if (value !== undefined && value !== null) search.set(key, String(value))
  }
  const text = search.toString()
  return text ? `${path}?${text}` : path
}

/** Reads the response, or throws the error the UI shows. `204` and an empty body resolve to `undefined` (void). */
async function answer<T>(response: Response, options: RequestOptions): Promise<T> {
  if (response.ok) {
    if (response.status === 204 || response.headers.get('content-length') === '0') return undefined as T
    return (await response.json()) as T
  }
  const body = (await response.json().catch(() => null)) as { error?: { message?: string } } | null
  if (response.status === 401 && !options.keepAuthMessage) throw new Error(UNAUTHENTICATED)
  throw new Error(body?.error?.message ?? `The server answered ${response.status}.`)
}

/** One `GET` of a REST route. */
export async function apiGet<T>(path: string, query?: QueryParams): Promise<T> {
  const response = await fetch(withQuery(path, query), {
    credentials: 'same-origin',
    headers: { Accept: 'application/json' },
  })
  return answer<T>(response, {})
}

/**
 * One mutating REST call. The JSON content type is always sent: the server refuses a cookie-bearing
 * mutation without it, and the routes that read a body need it.
 */
export async function apiSend<T>(
  method: 'POST' | 'PUT' | 'DELETE',
  path: string,
  body?: unknown,
  options: RequestOptions = {},
): Promise<T> {
  const response = await fetch(path, {
    method,
    credentials: 'same-origin',
    headers: { Accept: 'application/json', 'Content-Type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  return answer<T>(response, options)
}

/** A path segment, percent-encoded; names may hold spaces, `#`, `?` and the like. */
export function pathSegment(value: string): string {
  return encodeURIComponent(value)
}
