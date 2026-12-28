/**
 * The browser's one transport to the pow/view server: `fetch` calls to the REST routes under `/api`,
 * and one upload with progress. Every module in `src/api/` goes through these helpers, so every
 * request and every error takes the same path.
 *
 * A failed call throws an `ApiError` with the HTTP status and the server's `code` (such as
 * `unauthenticated`) next to the message the server sent. Callers decide on the status and the code,
 * never on the text of the message.
 */

/** Query-string values; `undefined` and `null` are left out. */
export type QueryParams = Record<string, string | number | boolean | null | undefined>

/** A call that the server answered with an error, or that did not get an answer in the expected form. */
export class ApiError extends Error {
  readonly status: number
  /** The server's stable code, such as `not_found` or `unauthenticated`; null when the reply has none. */
  readonly code: string | null

  constructor(status: number, code: string | null, message: string) {
    super(message)
    this.name = 'ApiError'
    this.status = status
    this.code = code
  }
}

/** The error body of the API: `{ error: { code, message } }`. */
interface ErrorBody {
  error?: { code?: string; message?: string }
}

function withQuery(path: string, query: QueryParams | undefined): string {
  if (!query) return path
  const search = new URLSearchParams()
  for (const [key, value] of Object.entries(query)) {
    if (value !== undefined && value !== null) search.set(key, String(value))
  }
  const text = search.toString()
  return text ? `${path}?${text}` : path
}

/** The error for a reply that is not a success. A body without the error shape still gives a message. */
function failure(status: number, body: unknown): ApiError {
  const error = (body as ErrorBody | null)?.error
  return new ApiError(status, error?.code ?? null, error?.message ?? `The server answered ${status}.`)
}

/** Reads a successful reply, or throws the failure. `204` and an empty body resolve to `undefined` (void). */
async function answer<T>(response: Response): Promise<T> {
  if (response.ok) {
    if (response.status === 204 || response.headers.get('content-length') === '0') return undefined as T
    return (await response.json()) as T
  }
  throw failure(response.status, await response.json().catch(() => null))
}

/** One `GET` of a REST route. */
export async function apiGet<T>(path: string, query?: QueryParams): Promise<T> {
  const response = await fetch(withQuery(path, query), {
    credentials: 'same-origin',
    headers: { Accept: 'application/json' },
  })
  return answer<T>(response)
}

/**
 * One mutating REST call. The JSON content type is always sent: the server refuses a cookie-bearing
 * mutation without it, and the routes that read a body need it.
 */
export async function apiSend<T>(method: 'POST' | 'PUT' | 'DELETE', path: string, body?: unknown): Promise<T> {
  const response = await fetch(path, {
    method,
    credentials: 'same-origin',
    headers: { Accept: 'application/json', 'Content-Type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  return answer<T>(response)
}

/**
 * Sends a file as the raw request body and reports the part sent, from 0 to 100. XMLHttpRequest,
 * because fetch cannot report how much of a request body has gone out. A cancelled upload rejects
 * with an `AbortError`; a reply is read the same way as in `apiSend`.
 */
export function apiUpload<T>(
  path: string,
  file: Blob,
  options: { query?: QueryParams; signal?: AbortSignal; onProgress?: (percent: number) => void } = {},
): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    const cancelled = () => new DOMException('The upload was cancelled.', 'AbortError')
    if (options.signal?.aborted) {
      reject(cancelled())
      return
    }
    const xhr = new XMLHttpRequest()
    xhr.open('POST', withQuery(path, options.query))
    xhr.setRequestHeader('Accept', 'application/json')
    xhr.setRequestHeader('Content-Type', 'application/octet-stream')
    xhr.upload.onprogress = (e) => {
      if (e.lengthComputable && e.total > 0) options.onProgress?.(Math.floor((e.loaded / e.total) * 100))
    }
    xhr.upload.onload = () => options.onProgress?.(100)
    const abort = () => xhr.abort()
    options.signal?.addEventListener('abort', abort, { once: true })
    const finish = () => options.signal?.removeEventListener('abort', abort)
    xhr.onload = () => {
      finish()
      let body: unknown = null
      try {
        body = JSON.parse(xhr.responseText) as unknown
      } catch {
        body = null
      }
      if (xhr.status >= 200 && xhr.status < 300) resolve(body as T)
      else reject(failure(xhr.status, body))
    }
    xhr.onerror = () => {
      finish()
      reject(new Error('Could not reach pow/view.'))
    }
    xhr.onabort = () => {
      finish()
      reject(cancelled())
    }
    xhr.send(file)
  })
}

/** A path segment, percent-encoded; names may hold spaces, `#`, `?` and the like. */
export function pathSegment(value: string): string {
  return encodeURIComponent(value)
}
