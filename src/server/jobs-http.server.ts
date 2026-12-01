import { stat } from 'node:fs/promises'
import { s, type Infer } from '@/lib/schema'
import { EXPORT_CONTENTS, EXPORT_FORMATS, PG_DUMP_MISSING_MESSAGE } from '@/lib/db-export'
import { isJobId } from '@/lib/jobs'
import {
  EXPORT_SIGN_IN,
  EXPORT_TOKENS,
  checkOrigin,
  loadConnection,
  locatePgDump,
  parseExportParams,
  requireUser,
} from './dump.server'
import {
  HttpError,
  checkDeclaredSize,
  errorToResponse,
  guardMutation,
  jsonResponse,
  parseBody,
} from './http/util.server'
import { jobStore } from './jobs.server'
import {
  parseRestoreParams,
  receiveUpload,
  requireTool,
  restoreLimitMb,
  targetPredatesTransactionTimeout,
  toolFor,
} from './restore.server'

/**
 * HTTP for backups, restores and the jobs panel. Creating a job returns 202 at once; the browser
 * then watches the job with the jobs routes. The restore upload is the only request that stays
 * open, because the file is still arriving, and cancelling that request cancels the upload.
 */

const exportBodySchema = s.object({
  connection: s.string().min(1),
  database: s.string().min(1),
  content: s.enum(EXPORT_CONTENTS),
  format: s.enum(EXPORT_FORMATS),
  schemas: s.array(s.string()).optional(),
  tables: s.array(s.object({ schema: s.string(), name: s.string() })).optional(),
})

function exportParams(body: Infer<typeof exportBodySchema>): URLSearchParams {
  const params = new URLSearchParams({
    connection: body.connection,
    database: body.database,
    content: body.content,
    format: body.format,
  })
  if (body.schemas?.length) params.set('schemas', body.schemas.join(','))
  if (body.tables?.length) params.set('tables', body.tables.map((table) => `${table.schema}.${table.name}`).join(','))
  return params
}

/** POST /api/export/database: start a backup and return its job. */
export async function handleExportJobCreate(request: Request): Promise<Response> {
  try {
    await requireUser(request, EXPORT_SIGN_IN, EXPORT_TOKENS)
    guardMutation(request)
    const body = await parseBody(request, exportBodySchema)
    const req = parseExportParams(exportParams(body))
    const connection = await loadConnection(req.connection)
    const pgDump = locatePgDump()
    if (!pgDump) throw new HttpError(501, 'pg_dump_missing', PG_DUMP_MISSING_MESSAGE)
    const job = await jobStore().createExport({ connection, database: req.database, request: req, pgDump })
    return jsonResponse({ job }, 202, { 'Cache-Control': 'no-store' })
  } catch (err) {
    return errorToResponse(err)
  }
}

/** POST /api/import/restore: upload the file, then run the restore as a job. */
export async function handleRestoreUpload(request: Request): Promise<Response> {
  try {
    await requireUser(request, 'restore a database', 'Restore is for signed-in users only. API tokens cannot restore.')
    checkOrigin(request)
    const params = parseRestoreParams(new URL(request.url).searchParams)
    const connection = await loadConnection(params.connection)
    if (connection.readOnly) throw new HttpError(403, 'read_only', 'This connection is read-only.')
    const limitMb = restoreLimitMb()
    checkDeclaredSize(request, limitMb, 'POWVIEW_MAX_RESTORE_MB')
    const legacy = await targetPredatesTransactionTimeout(connection.id, params.database)
    const binary = requireTool(toolFor(params.format))
    // a custom file on an older server goes through psql, which reads pg_restore's script
    const psql = legacy && params.format === 'custom' ? requireTool('psql') : undefined

    const begun = await jobStore().beginRestore({ connection, params, binary, psql })
    const joined = joinedSignal(request.signal, begun.signal)
    try {
      await receiveUpload(
        request,
        begun.file,
        params.format,
        limitMb,
        legacy && params.format !== 'custom',
        joined.signal,
      )
      const size = (await stat(begun.file)).size
      const job = await jobStore().uploadComplete(begun.job.id, size)
      return jsonResponse({ job }, 202, { 'Cache-Control': 'no-store' })
    } catch (err) {
      await jobStore().uploadFailed(begun.job.id, err)
      throw err
    } finally {
      joined.dispose()
    }
  } catch (err) {
    return errorToResponse(err)
  }
}

/**
 * A signal that aborts when either input does. The upload ends on a closed tab or a cancel.
 * dispose() removes the listeners once the upload is over; the job signal can outlive the request.
 */
function joinedSignal(first: AbortSignal, second: AbortSignal): { signal: AbortSignal; dispose: () => void } {
  const controller = new AbortController()
  const abort = () => controller.abort()
  const signals = [first, second]
  for (const signal of signals) {
    if (signal.aborted) {
      abort()
      break
    }
    signal.addEventListener('abort', abort, { once: true })
  }
  return {
    signal: controller.signal,
    dispose: () => {
      for (const signal of signals) signal.removeEventListener('abort', abort)
    },
  }
}

/**
 * /api/jobs and everything under it:
 *   GET    /api/jobs              list
 *   GET    /api/jobs/:id          one job, with its log
 *   POST   /api/jobs/:id/cancel   stop it
 *   DELETE /api/jobs/:id          remove a finished job and its files
 *   GET    /api/jobs/:id/download the finished export
 */
export async function handleJobsRequest(request: Request, splat: string): Promise<Response> {
  try {
    const parts = splat.split('/').filter(Boolean)
    if (parts.length === 0) {
      if (request.method !== 'GET') throw methodNotAllowed('GET')
      await requireUser(request, 'see jobs', 'Jobs are for signed-in users only. API tokens cannot see them.')
      return jsonResponse({ jobs: await jobStore().list() }, 200, { 'Cache-Control': 'no-store' })
    }

    const id = parts[0]!
    if (!isJobId(id)) throw notFound()

    if (parts.length === 1) {
      if (request.method === 'GET') {
        await requireUser(request, 'see jobs', 'Jobs are for signed-in users only. API tokens cannot see them.')
        const job = await jobStore().get(id)
        if (!job) throw notFound()
        return jsonResponse({ job }, 200, { 'Cache-Control': 'no-store' })
      }
      if (request.method === 'DELETE') {
        await requireUser(request, 'manage jobs', 'Jobs are for signed-in users only. API tokens cannot manage them.')
        guardMutation(request)
        if (!(await jobStore().get(id))) throw notFound()
        if (!(await jobStore().dismiss(id))) {
          throw new HttpError(409, 'not_finished', 'Only a finished job can be removed.')
        }
        return new Response(null, { status: 204 })
      }
      throw methodNotAllowed('GET, DELETE')
    }

    if (parts.length !== 2) throw notFound()
    const action = parts[1]

    if (action === 'cancel') {
      if (request.method !== 'POST') throw methodNotAllowed('POST')
      await requireUser(request, 'manage jobs', 'Jobs are for signed-in users only. API tokens cannot manage them.')
      guardMutation(request)
      const job = await jobStore().cancel(id)
      if (!job) throw notFound()
      return jsonResponse({ job }, 200, { 'Cache-Control': 'no-store' })
    }

    if (action === 'download') {
      if (request.method !== 'GET') throw methodNotAllowed('GET')
      await requireUser(
        request,
        'download a backup',
        'Backups are for signed-in users only. API tokens cannot download them.',
      )
      const job = await jobStore().get(id)
      if (!job) throw notFound()
      if (job.status !== 'done' || job.kind !== 'export') {
        throw new HttpError(409, 'not_ready', 'This backup is not ready to download.')
      }
      const found = await jobStore().download(id)
      if (!found) throw new HttpError(410, 'file_gone', 'The backup file is no longer on the server.')
      return await sendFile(request, found.file, found.filename)
    }

    throw notFound()
  } catch (err) {
    return errorToResponse(err)
  }
}

async function sendFile(request: Request, file: string, filename: string): Promise<Response> {
  const size = (await stat(file)).size
  const range = parseRange(request.headers.get('range'), size)
  const headers: Record<string, string> = {
    // An attachment: the browser uses Content-Disposition, and this type is never compressed, so a
    // Range response stays the byte range the client asked for.
    'Content-Type': 'application/octet-stream',
    'Content-Disposition': `attachment; filename="${filename}"`,
    'Cache-Control': 'no-store',
    'X-Content-Type-Options': 'nosniff',
    'Accept-Ranges': 'bytes',
  }
  if (range === 'invalid') {
    return new Response(null, { status: 416, headers: { 'Content-Range': `bytes */${size}` } })
  }
  if (range !== null) {
    headers['Content-Range'] = `bytes ${range.start}-${range.end}/${size}`
    headers['Content-Length'] = String(range.end - range.start + 1)
    return new Response(Bun.file(file).slice(range.start, range.end + 1), { status: 206, headers })
  }
  headers['Content-Length'] = String(size)
  return new Response(Bun.file(file), { status: 200, headers })
}

/** One byte range, as a download manager sends when it resumes. Multi-range requests are refused. */
export function parseRange(header: string | null, size: number): { start: number; end: number } | 'invalid' | null {
  if (header === null) return null
  const match = /^bytes=(\d*)-(\d*)$/.exec(header.trim())
  if (!match) return 'invalid'
  const [, startText, endText] = match
  if (startText === '' && endText === '') return 'invalid'
  if (size === 0) return 'invalid'

  let start: number
  let end: number
  if (startText === '') {
    const suffix = Number(endText)
    if (!Number.isInteger(suffix) || suffix <= 0) return 'invalid'
    start = Math.max(0, size - suffix)
    end = size - 1
  } else {
    start = Number(startText)
    end = endText === '' ? size - 1 : Number(endText)
    if (!Number.isInteger(start) || !Number.isInteger(end)) return 'invalid'
  }
  if (start < 0 || start >= size || end < start) return 'invalid'
  return { start, end: Math.min(end, size - 1) }
}

function notFound(): HttpError {
  return new HttpError(404, 'not_found', 'Job not found.')
}

function methodNotAllowed(allow: string): HttpError {
  return new HttpError(405, 'method_not_allowed', 'Method not allowed.', { Allow: allow })
}
