import { createWriteStream } from 'node:fs'
import { Readable, Transform } from 'node:stream'
import type { ReadableStream as WebReadableStream } from 'node:stream/web'
import { pipeline } from 'node:stream/promises'
import { redactSecrets } from '@/lib/redact'
import type { ConnectionConfig, SslMode } from '@/lib/types'
import {
  EXPORT_CONTENTS,
  EXPORT_FORMATS,
  exportExtension,
  type DatabaseExportRequest,
  type ExportContent,
  type ExportFormat,
  type PgDumpStatus,
} from '@/lib/db-export'
import { authenticate } from './access.server'
import { SESSION_COOKIE } from './auth.server'
import { listConnections } from './store.server'
import { HttpError, badRequest, errorToResponse, guardOrigin, jsonResponse, readCookie } from './http/util.server'
import { StderrTally } from './log-tail.server'

/**
 * Database export: runs pg_dump into a file owned by a background job. Arguments are always an
 * array (never a shell string) and the password only ever travels in PGPASSWORD.
 */

const MAX_LIST_ITEMS = 1000
const MAX_NAME_LENGTH = 255

// ---------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------

/** Where pg_dump connects. The password is kept apart from everything that reaches the argument list. */
export interface DumpTarget {
  host: string
  port: number
  user: string
  database: string
  ssl: SslMode
  password?: string
  /** set through an SSH tunnel: `host` is then the local address and this the real host (TLS name) */
  tlsHost?: string
}

export interface DumpPlan {
  args: string[]
  env: Record<string, string>
}

/** A pg_dump pattern for one name: double quoted, so case, dots and wildcards stay literal. */
export function quotePgName(name: string): string {
  return `"${name.replaceAll('"', '""')}"`
}

/** One libpq keyword value, single quoted with backslash escapes. */
function libpqValue(value: string): string {
  return `'${value.replace(/[\\']/g, (ch) => `\\${ch}`)}'`
}

/**
 * The libpq connection string for a target: host, port, user and database, each single quoted.
 * The password is not part of it (it travels in PGPASSWORD). Through a tunnel, libpq connects to
 * hostaddr (the local end) and checks the certificate against host.
 */
export function conninfo(target: Pick<DumpTarget, 'host' | 'port' | 'user' | 'database' | 'tlsHost'>): string {
  const hostParts = target.tlsHost
    ? [`host=${libpqValue(target.tlsHost)}`, `hostaddr=${libpqValue(target.host)}`]
    : [`host=${libpqValue(target.host)}`]
  return [
    ...hostParts,
    `port=${libpqValue(String(target.port))}`,
    `user=${libpqValue(target.user)}`,
    `dbname=${libpqValue(target.database)}`,
  ].join(' ')
}

/** PATH for the child processes, which get nothing else from the server's environment. */
function childPath(): string {
  return process.env.PATH ?? '/usr/bin:/bin'
}

/** libpq and PostgreSQL client settings for a child process. The password is only ever in PGPASSWORD. */
export function pgClientEnv(target: DumpTarget): Record<string, string> {
  const env: Record<string, string> = {
    PATH: childPath(),
    PGSSLMODE: target.ssl,
    PGCONNECT_TIMEOUT: '10',
    PGAPPNAME: 'powview',
  }
  if (target.password) env.PGPASSWORD = target.password
  return env
}

/**
 * The pg_dump arguments and environment for one export. Pure: no process is started.
 * Content: `schema` dumps structure only, `data` dumps data only, `all` both.
 */
export function buildDumpPlan(
  pgDump: string,
  target: DumpTarget,
  req: Pick<DatabaseExportRequest, 'content' | 'format' | 'schemas' | 'tables'>,
): DumpPlan {
  if (req.schemas?.length && req.tables?.length) {
    throw new Error('Choose schemas or tables, not both.')
  }
  const args = [
    pgDump,
    `--dbname=${conninfo(target)}`,
    '--no-password', // never prompt: a missing password fails instead of hanging
    '--no-owner',
    '--no-privileges',
    req.format === 'custom' ? '--format=custom' : '--format=plain',
  ]
  // pg_dump gzips the plain output itself at level 6 (an integer --compress means gzip in pg_dump 14 through 18).
  if (req.format === 'sql-gz') args.push('--compress=6')
  if (req.content === 'schema') args.push('--schema-only')
  if (req.content === 'data') args.push('--data-only')
  for (const schema of req.schemas ?? []) args.push(`--schema=${quotePgName(schema)}`)
  for (const table of req.tables ?? []) {
    args.push(`--table=${quotePgName(table.schema)}.${quotePgName(table.name)}`)
  }

  return { args, env: pgClientEnv(target) }
}

// ---------------------------------------------------------------------------
// Locating pg_dump
// ---------------------------------------------------------------------------

/** POWVIEW_PG_DUMP when set (a path or a command name), else pg_dump on PATH. Null when missing. */
export function locatePgDump(): string | null {
  const configured = process.env.POWVIEW_PG_DUMP?.trim()
  if (configured) return Bun.which(configured)
  return Bun.which('pg_dump')
}

async function pgDumpVersion(pgDump: string): Promise<string | null> {
  try {
    const proc = Bun.spawn([pgDump, '--version'], {
      env: { PATH: childPath() },
      stdin: 'ignore',
      stdout: 'pipe',
      stderr: 'ignore',
    })
    const out = (await new Response(proc.stdout).text()).trim()
    if ((await proc.exited) !== 0) return null
    // "pg_dump (PostgreSQL) 18.1 (Debian 18.1-1.pgdg120+1)"
    return /\(PostgreSQL\)\s+(\S+)/.exec(out)?.[1] ?? (out || null)
  } catch {
    return null
  }
}

// ---------------------------------------------------------------------------
// Request parsing
// ---------------------------------------------------------------------------

function checkName(value: string, what: string): string {
  if (value.length > MAX_NAME_LENGTH || value.includes('\0')) throw badRequest(`${what} is not a valid name.`)
  return value
}

/** A comma separated list, trimmed, without empty or repeated items. */
function splitList(value: string | null): string[] {
  if (value === null) return []
  const items = [
    ...new Set(
      value
        .split(',')
        .map((s) => s.trim())
        .filter(Boolean),
    ),
  ]
  if (items.length > MAX_LIST_ITEMS) throw badRequest(`Choose at most ${MAX_LIST_ITEMS} schemas or tables.`)
  return items
}

/** "schema.table". The first dot separates, so a table name may contain dots. */
function parseTable(item: string): { schema: string; name: string } {
  const dot = item.indexOf('.')
  if (dot <= 0 || dot === item.length - 1) throw badRequest(`tables must be schema.table (got "${item}").`)
  return {
    schema: checkName(item.slice(0, dot), 'Schema'),
    name: checkName(item.slice(dot + 1), 'Table'),
  }
}

function oneOf<T extends string>(allowed: readonly T[], value: string | null, fallback: T, what: string): T {
  if (value === null || value === '') return fallback
  if ((allowed as readonly string[]).includes(value)) return value as T
  throw badRequest(`${what} must be one of: ${allowed.join(', ')}.`)
}

export function parseExportParams(params: URLSearchParams): DatabaseExportRequest {
  const connection = params.get('connection')?.trim()
  if (!connection) throw badRequest('connection is required.')
  const database = params.get('database')?.trim()
  if (!database) throw badRequest('database is required.')
  const schemas = splitList(params.get('schemas')).map((s) => checkName(s, 'Schema'))
  const tables = splitList(params.get('tables')).map(parseTable)
  if (schemas.length && tables.length) throw badRequest('Choose schemas or tables, not both.')
  return {
    connection,
    database: checkName(database, 'Database'),
    content: oneOf<ExportContent>(EXPORT_CONTENTS, params.get('content'), 'all', 'content'),
    format: oneOf<ExportFormat>(EXPORT_FORMATS, params.get('format'), 'sql', 'format'),
    schemas,
    tables,
  }
}

/** Downloads are named <database>-<YYYYMMDD-HHmm>.sql, .sql.gz or .dump; the name is plain ASCII. */
export function exportFilename(database: string, format: ExportFormat, now = new Date()): string {
  const safe = database.replace(/[^A-Za-z0-9._-]+/g, '_').replace(/^_+|_+$/g, '') || 'database'
  const pad = (n: number) => String(n).padStart(2, '0')
  const stamp = `${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}`
  return `${safe}-${stamp}.${exportExtension(format)}`
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

/**
 * Signed-in users and the local CLI key only; API tokens (agents) are refused. `signIn` names the
 * action in the 401 message, `tokens` is the 403 message.
 */
export async function requireUser(request: Request, signIn: string, tokens: string): Promise<void> {
  const principal = await authenticate(request)
  if (!principal) throw new HttpError(401, 'unauthenticated', `Sign in, or send the local key, to ${signIn}.`)
  if (principal.kind !== 'user') throw new HttpError(403, 'forbidden', tokens)
}

/** A browser session cookie sent from another site is refused. */
export function checkOrigin(request: Request): void {
  if (readCookie(request, SESSION_COOKIE) !== null) guardOrigin(request)
}

export async function loadConnection(id: string): Promise<ConnectionConfig> {
  const conn = (await listConnections()).find((c) => c.id === id)
  if (!conn) throw new HttpError(404, 'not_found', 'Connection not found. It may have been deleted.')
  return conn
}

export const EXPORT_SIGN_IN = 'export a database'
export const EXPORT_TOKENS = 'Database exports are for signed-in users only. API tokens cannot export.'

/** GET /api/export/database/status: whether pg_dump is available, and its version. */
export async function handleDatabaseExportStatus(request: Request): Promise<Response> {
  try {
    await requireUser(request, EXPORT_SIGN_IN, EXPORT_TOKENS)
    const pgDump = locatePgDump()
    const version = pgDump ? await pgDumpVersion(pgDump) : null
    const body: PgDumpStatus = { available: version !== null, version }
    return jsonResponse(body, 200, { 'Cache-Control': 'no-store' })
  } catch (err) {
    return errorToResponse(err)
  }
}

function spawnDump(plan: DumpPlan) {
  try {
    return Bun.spawn(plan.args, { env: plan.env, stdin: 'ignore', stdout: 'pipe', stderr: 'pipe' })
  } catch (err) {
    throw new HttpError(
      500,
      'pg_dump_failed',
      `pg_dump could not start: ${redactSecrets(err instanceof Error ? err.message : String(err), [plan.env.PGPASSWORD])}`,
    )
  }
}

export interface DumpHooks {
  signal: AbortSignal
  /** The job's tally, so the jobs panel can read stderr while pg_dump runs. */
  tally?: StderrTally
  /** Registers the process, so the server can kill it when it exits without waiting for the event loop. */
  onProc?: (proc: { kill(): void }) => void
  onBytes?: (bytes: number) => void
  onLine?: (line: string) => void
}

export interface DumpOutcome {
  exitCode: number
  bytes: number
  log: string
  cancelled: boolean
}

/**
 * Runs pg_dump and writes its stdout to `file`. Nothing is sent to HTTP here: the job owns the file
 * and the process, so closing the browser does not stop the dump. The caller removes the file when
 * the job is cancelled or fails.
 */
export async function runDump(plan: DumpPlan, file: string, hooks: DumpHooks): Promise<DumpOutcome> {
  const proc = spawnDump(plan)
  hooks.onProc?.(proc)
  const tally = hooks.tally ?? new StderrTally()
  const stderrDone = tally.read(proc.stderr.getReader(), hooks.onLine)
  const kill = () => {
    try {
      proc.kill()
    } catch {
      // already exited
    }
  }
  hooks.signal.addEventListener('abort', kill, { once: true })
  if (hooks.signal.aborted) kill()

  let bytes = 0
  const counter = new Transform({
    transform(chunk: Buffer, _encoding, callback) {
      bytes += chunk.byteLength
      hooks.onBytes?.(bytes)
      callback(null, chunk)
    },
  })

  let writeError: Error | null = null
  try {
    await pipeline(
      Readable.fromWeb(proc.stdout as unknown as WebReadableStream<Uint8Array>),
      counter,
      createWriteStream(file, { flags: 'wx', mode: 0o600 }),
    )
  } catch (err) {
    writeError = err instanceof Error ? err : new Error(String(err))
    kill()
  } finally {
    hooks.signal.removeEventListener('abort', kill)
  }

  const exitCode = await proc.exited
  await stderrDone.catch(() => {})
  const cancelled = hooks.signal.aborted
  const log = redactSecrets(tally.log(), [plan.env.PGPASSWORD])
  // A full disk or a closed file is the reason the dump stopped, even when pg_dump itself exited 0.
  if (writeError && !cancelled && exitCode === 0) {
    throw new Error(`Could not write the backup file: ${writeError.message}`)
  }
  return { exitCode, bytes, log, cancelled }
}
