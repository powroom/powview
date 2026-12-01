import { mkdir, readFile, readdir, rename, rm, stat } from 'node:fs/promises'
import { readdirSync, renameSync, rmSync, writeFileSync } from 'node:fs'
import path from 'node:path'
import { s } from '@/lib/schema'
import type { ConnectionConfig } from '@/lib/types'
import type { DatabaseExportRequest } from '@/lib/db-export'
import {
  JOBS_STOP,
  JOB_ID_PATTERN,
  JOB_KINDS,
  JOB_STATUSES,
  isJobId,
  isTerminalJob,
  type Job,
  type JobStatus,
  type JobSummary,
} from '@/lib/jobs'
import { buildDumpPlan, exportFilename, runDump } from './dump.server'
import { writeJsonFile } from './json-file.server'
import { StderrTally } from './log-tail.server'
import { pgTarget } from './pg-target.server'
import { buildRestorePlan, buildScriptRestorePlan, runRestore, tidyLog, type RestoreParams } from './restore.server'
import { dataDir } from './store.server'

/**
 * Backups and restores run in the pow/view server, not in the browser. A job owns its child
 * process and its files; closing the page only stops watching it. Metadata lives in
 * $POWVIEW_DATA_DIR/jobs/<id>/, so the jobs panel still lists a job after a reload.
 */

const DEFAULT_MAX_RUNNING = 3
const MAX_RUNNING_LIMIT = 10
const DEFAULT_RETENTION_HOURS = 24
const KEEP_FINISHED = 50
const META_FILE = 'meta.json'
const EMBEDDED_LOG_CHARS = 4_000
const PROGRESS_WRITE_MS = 1_000
const HOUR_MS = 60 * 60 * 1000

const jobSchema = s.object({
  id: s.string().regex(JOB_ID_PATTERN),
  kind: s.enum(JOB_KINDS),
  status: s.enum(JOB_STATUSES),
  connectionId: s.string(),
  connectionName: s.string(),
  database: s.string(),
  format: s.string(),
  content: s.enum(['all', 'schema', 'data']).optional(),
  atomic: s.boolean().optional(),
  clean: s.boolean().optional(),
  createdAt: s.string(),
  startedAt: s.string().optional(),
  finishedAt: s.string().optional(),
  bytes: s.number().optional(),
  errors: s.number().optional(),
  exitCode: s.number().optional(),
  message: s.string().optional(),
  filename: s.string().optional(),
  log: s.string().optional(),
})

export interface ExportJobInput {
  connection: ConnectionConfig
  database: string
  request: DatabaseExportRequest
  pgDump: string
}

export interface RestoreJobInput {
  connection: ConnectionConfig
  params: RestoreParams
  binary: string
  /** set for a custom file on a server older than 17, which runs through psql */
  psql?: string
}

export interface JobStoreOptions {
  dir?: string
  maxRunning?: number
  retentionMs?: number
  keep?: number
}

interface Runtime {
  meta: Job
  controller: AbortController
  tally: StderrTally
  kills: Set<() => void>
  run: (runtime: Runtime) => Promise<void>
  lastPersist: number
  done: Promise<void> | null
  uploadFile: string | null
}

function now(): string {
  return new Date().toISOString()
}

/** A public copy, without the log. */
function jobSummary(job: Job): JobSummary {
  const { log: _log, ...summary } = job
  return summary
}

function messageOf(err: unknown): string {
  const message = err instanceof Error ? err.message : String(err)
  return message.length > 2_000 ? `${message.slice(0, 2_000)}...` : message
}

function envInt(name: string, fallback: number): number {
  const value = Number(process.env[name])
  return Number.isInteger(value) && value > 0 ? value : fallback
}

export class JobStore {
  readonly dir: string
  private readonly maxRunning: number
  private readonly retentionMs: number
  private readonly keep: number
  private readonly jobs = new Map<string, Job>()
  private readonly active = new Map<string, Runtime>()
  private queue: string[] = []
  private running = 0
  private initPromise: Promise<void> | null = null
  private loaded = false
  private timer: ReturnType<typeof setInterval> | null = null
  private stopped = false

  constructor(options: JobStoreOptions = {}) {
    this.dir = options.dir ?? path.join(dataDir(), 'jobs')
    this.maxRunning = Math.min(MAX_RUNNING_LIMIT, Math.max(1, options.maxRunning ?? DEFAULT_MAX_RUNNING))
    this.retentionMs = Math.max(0, options.retentionMs ?? DEFAULT_RETENTION_HOURS * HOUR_MS)
    this.keep = Math.max(1, options.keep ?? KEEP_FINISHED)
  }

  /** Loads the finished jobs and marks any job left running by a previous process as interrupted. */
  init(): Promise<void> {
    if (!this.initPromise) {
      this.initPromise = this.load().catch((err) => {
        // A transient disk error must not turn every later job call into the same failure.
        this.initPromise = null
        throw err
      })
    }
    return this.initPromise
  }

  private async load(): Promise<void> {
    await mkdir(this.dir, { recursive: true, mode: 0o700 })
    const entries = await readdir(this.dir, { withFileTypes: true })
    for (const entry of entries) {
      if (!entry.isDirectory() || !isJobId(entry.name)) continue
      let meta: Job | null
      try {
        meta = await this.readMeta(entry.name)
      } catch (err) {
        // A permission or disk error is not a reason to delete a job folder.
        console.error(`[powview] job ${entry.name}: could not read meta.json:`, messageOf(err))
        continue
      }
      if (!meta) {
        // A directory without readable metadata has no useful state; it is only a job's temp files.
        await rm(this.jobDir(entry.name), { recursive: true, force: true })
        continue
      }
      if (!isTerminalJob(meta.status)) {
        meta.status = 'interrupted'
        meta.message = 'pow/view stopped before the job finished.'
        meta.finishedAt = now()
        await this.removeJobFiles(meta.id)
        await this.persist(meta)
      } else if (meta.status === 'interrupted') {
        // A graceful stop marks the job and removes its payload; a crash may have left it behind.
        await this.removeJobFiles(meta.id)
      }
      this.jobs.set(meta.id, meta)
    }
    this.loaded = true
    await this.cleanup()
    this.timer = setInterval(() => void this.cleanup(), HOUR_MS)
    this.timer.unref?.()
  }

  async list(): Promise<JobSummary[]> {
    await this.init()
    return [...this.jobs.values()]
      .sort((a, b) => b.createdAt.localeCompare(a.createdAt) || a.id.localeCompare(b.id))
      .map(jobSummary)
  }

  async get(id: string): Promise<Job | null> {
    await this.init()
    const meta = this.jobs.get(id)
    if (!meta) return null
    const runtime = this.active.get(id)
    return runtime ? { ...meta, log: meta.log ?? runtime.tally.log() } : { ...meta }
  }

  async createExport(input: ExportJobInput): Promise<JobSummary> {
    await this.init()
    const meta: Job = {
      id: crypto.randomUUID(),
      kind: 'export',
      status: 'queued',
      connectionId: input.connection.id,
      connectionName: input.connection.name,
      database: input.database,
      format: input.request.format,
      content: input.request.content,
      createdAt: now(),
      filename: exportFilename(input.database, input.request.format),
    }
    await mkdir(this.jobDir(meta.id), { recursive: true, mode: 0o700 })
    await this.persist(meta)
    this.jobs.set(meta.id, meta)
    this.add(meta, (runtime) => this.runExport(runtime, input))
    this.queue.push(meta.id)
    this.pump()
    return jobSummary(meta)
  }

  /**
   * Creates the job and the file the upload goes into. The route writes the body, then calls
   * uploadComplete(). The returned signal aborts when the job is cancelled from the jobs panel.
   */
  async beginRestore(input: RestoreJobInput): Promise<{ job: JobSummary; file: string; signal: AbortSignal }> {
    await this.init()
    const meta: Job = {
      id: crypto.randomUUID(),
      kind: 'restore',
      status: 'uploading',
      connectionId: input.connection.id,
      connectionName: input.connection.name,
      database: input.params.database,
      format: input.params.format,
      atomic: input.params.atomic,
      clean: input.params.clean,
      createdAt: now(),
    }
    const dir = this.jobDir(meta.id)
    await mkdir(dir, { recursive: true, mode: 0o700 })
    const file = path.join(dir, input.params.format === 'custom' ? 'dump.dump' : 'dump.sql')
    await this.persist(meta)
    this.jobs.set(meta.id, meta)
    const runtime = this.add(meta, (rt) => this.runRestore(rt, input))
    runtime.uploadFile = file
    return { job: jobSummary(meta), file, signal: runtime.controller.signal }
  }

  /** The upload is on disk; queue the restore for a free slot. */
  async uploadComplete(id: string, bytes: number): Promise<JobSummary | null> {
    await this.init()
    const runtime = this.active.get(id)
    const stored = this.jobs.get(id)
    if (!runtime || runtime.meta.status !== 'uploading') return stored ? jobSummary(stored) : null
    runtime.meta.bytes = bytes
    runtime.meta.status = 'queued'
    await this.persist(runtime.meta)
    this.queue.push(id)
    this.pump()
    return jobSummary(runtime.meta)
  }

  /** The upload failed or was aborted. The job stays in the list so the reason is visible. */
  async uploadFailed(id: string, err: unknown): Promise<void> {
    await this.init()
    const runtime = this.active.get(id)
    if (!runtime) return
    if (runtime.meta.status === 'uploading') {
      runtime.meta.status = runtime.controller.signal.aborted ? 'cancelled' : 'failed'
      runtime.meta.message = runtime.controller.signal.aborted ? 'The upload was cancelled.' : messageOf(err)
      runtime.meta.finishedAt = now()
      await this.persist(runtime.meta)
    }
    this.active.delete(id)
    if (runtime.uploadFile) await rm(runtime.uploadFile, { force: true })
  }

  /** Stops a queued, uploading or running job. The process is killed and its temp file removed. */
  async cancel(id: string): Promise<JobSummary | null> {
    await this.init()
    const runtime = this.active.get(id)
    const meta = runtime?.meta ?? this.jobs.get(id)
    if (!meta) return null
    if (isTerminalJob(meta.status)) return jobSummary(meta)

    meta.status = 'cancelled'
    meta.message = 'The job was cancelled.'
    meta.finishedAt = now()
    runtime?.controller.abort()

    if (runtime) {
      this.queue = this.queue.filter((queued) => queued !== id)
      if (!runtime.meta.startedAt) {
        // Nothing started: no process or upload reader will clean up after itself.
        if (runtime.uploadFile) await rm(runtime.uploadFile, { force: true })
        this.active.delete(id)
      }
      await this.persist(runtime.meta)
    }
    return jobSummary(meta)
  }

  /** Removes a finished job and its files. */
  async dismiss(id: string): Promise<boolean> {
    await this.init()
    const meta = this.jobs.get(id)
    if (!meta || !isTerminalJob(meta.status)) return false
    // The runner may have set the final status just before its finally block clears the runtime.
    const runtime = this.active.get(id)
    if (runtime?.done) await runtime.done
    if (this.active.has(id)) return false
    await rm(this.jobDir(id), { recursive: true, force: true })
    this.jobs.delete(id)
    return true
  }

  /** The finished export file, or null when the job is not a finished export or the file is gone. */
  async download(id: string): Promise<{ file: string; filename: string } | null> {
    await this.init()
    const meta = this.jobs.get(id)
    if (!meta || meta.kind !== 'export' || meta.status !== 'done' || !meta.filename) return null
    const file = path.join(this.jobDir(id), meta.filename)
    try {
      await stat(file)
      return { file, filename: meta.filename }
    } catch {
      return null
    }
  }

  /** Deletes finished jobs past the retention time or over the keep count. */
  async cleanup(): Promise<void> {
    if (!this.loaded) await this.init()
    const finished = [...this.jobs.values()]
      .filter((job) => isTerminalJob(job.status))
      .sort((a, b) => (b.finishedAt ?? b.createdAt).localeCompare(a.finishedAt ?? a.createdAt))
    for (const job of finished) {
      const runtime = this.active.get(job.id)
      if (runtime?.done) await runtime.done
    }
    const cutoff = Date.now() - this.retentionMs
    const remove: string[] = []
    finished.forEach((job, index) => {
      if (this.active.has(job.id)) return
      const finishedAt = Date.parse(job.finishedAt ?? job.createdAt)
      if (index >= this.keep || (Number.isFinite(finishedAt) && finishedAt < cutoff)) remove.push(job.id)
    })
    for (const id of remove) {
      try {
        await rm(this.jobDir(id), { recursive: true, force: true })
        this.jobs.delete(id)
      } catch (err) {
        // Keep the record and try again on the next cleanup.
        this.persistFailed(err)
      }
    }
  }

  /**
   * Marks running jobs interrupted, then kills their child processes. The production server calls
   * this on SIGTERM; the writes are synchronous because the process is about to exit.
   */
  stopSync(): void {
    this.stopped = true
    for (const runtime of this.active.values()) {
      if (!isTerminalJob(runtime.meta.status)) {
        runtime.meta.status = 'interrupted'
        runtime.meta.message = 'pow/view stopped before the job finished.'
        runtime.meta.finishedAt = now()
        this.removeJobFilesSync(runtime.meta.id)
        this.persistSync(runtime.meta)
      }
      for (const kill of runtime.kills) {
        try {
          kill()
        } catch {
          // already exited
        }
      }
    }
  }

  /** Stops the store and waits for the running jobs to settle. Used by tests and shutdown paths. */
  async stop(): Promise<void> {
    this.stopped = true
    if (this.timer) clearInterval(this.timer)
    this.timer = null
    for (const runtime of this.active.values()) runtime.controller.abort()
    const pending = [...this.active.values()]
      .map((runtime) => runtime.done)
      .filter((done): done is Promise<void> => done !== null)
    await Promise.allSettled(pending)
  }

  // -------------------------------------------------------------------------
  // Running
  // -------------------------------------------------------------------------

  private add(meta: Job, run: (runtime: Runtime) => Promise<void>): Runtime {
    const runtime: Runtime = {
      meta,
      controller: new AbortController(),
      tally: new StderrTally(),
      kills: new Set(),
      run,
      lastPersist: 0,
      done: null,
      uploadFile: null,
    }
    this.active.set(meta.id, runtime)
    return runtime
  }

  private pump(): void {
    while (!this.stopped && this.running < this.maxRunning) {
      const id = this.queue.shift()
      if (!id) break
      const runtime = this.active.get(id)
      if (!runtime || runtime.meta.status !== 'queued') continue
      this.running++
      runtime.done = this.execute(runtime).finally(() => {
        this.running--
        this.pump()
      })
    }
  }

  private async execute(runtime: Runtime): Promise<void> {
    runtime.meta.status = 'running'
    runtime.meta.startedAt = now()
    await this.persist(runtime.meta).catch((err) => this.persistFailed(err))
    try {
      await runtime.run(runtime)
    } catch (err) {
      this.finish(runtime, runtime.controller.signal.aborted ? 'cancelled' : 'failed', messageOf(err))
    } finally {
      if (runtime.meta.status === 'running') {
        runtime.meta.status = 'failed'
        runtime.meta.message = 'The job stopped without a result.'
      }
      if (!runtime.meta.finishedAt) runtime.meta.finishedAt = now()
      if (runtime.meta.log === undefined) runtime.meta.log = runtime.tally.log()
      await this.persist(runtime.meta).catch((err) => this.persistFailed(err))
      this.active.delete(runtime.meta.id)
    }
  }

  private async runExport(runtime: Runtime, input: ExportJobInput): Promise<void> {
    const dir = this.jobDir(runtime.meta.id)
    const part = path.join(dir, 'export.part')
    try {
      const target = await pgTarget(input.connection, input.database)
      const plan = buildDumpPlan(input.pgDump, target, input.request)
      const outcome = await runDump(plan, part, {
        signal: runtime.controller.signal,
        onProc: (proc) =>
          runtime.kills.add(() => {
            try {
              proc.kill()
            } catch {
              // already exited
            }
          }),
        onBytes: (bytes) => {
          runtime.meta.bytes = bytes
          this.maybePersist(runtime)
        },
      })
      runtime.meta.bytes = outcome.bytes
      runtime.meta.exitCode = outcome.exitCode
      if (outcome.cancelled || runtime.controller.signal.aborted) {
        this.finish(runtime, 'cancelled', 'The backup was cancelled.')
        await rm(part, { force: true })
        return
      }
      if (outcome.exitCode !== 0) {
        this.finish(runtime, 'failed', `pg_dump failed (exit ${outcome.exitCode}).`, outcome.log)
        await rm(part, { force: true })
        return
      }
      const filename = runtime.meta.filename ?? exportFilename(input.database, input.request.format)
      runtime.meta.filename = filename
      await rename(part, path.join(dir, filename))
      this.finish(runtime, 'done', undefined, outcome.log)
    } catch (err) {
      await rm(part, { force: true })
      this.finish(
        runtime,
        runtime.controller.signal.aborted ? 'cancelled' : 'failed',
        runtime.controller.signal.aborted ? 'The backup was cancelled.' : messageOf(err),
      )
    }
  }

  private async runRestore(runtime: Runtime, input: RestoreJobInput): Promise<void> {
    const file = runtime.uploadFile
    if (!file) {
      this.finish(runtime, 'failed', 'The uploaded file is missing.')
      return
    }
    try {
      const target = await pgTarget(input.connection, input.params.database)
      const plan = input.psql
        ? buildScriptRestorePlan(input.binary, input.psql, target, input.params, file)
        : buildRestorePlan(input.binary, target, input.params, file)
      const outcome = await runRestore(plan, {
        signal: runtime.controller.signal,
        tally: runtime.tally,
        onProc: (proc) =>
          runtime.kills.add(() => {
            try {
              proc.kill()
            } catch {
              // already exited
            }
          }),
      })
      outcome.log = tidyLog(outcome.log, file)
      runtime.meta.errors = outcome.errors
      runtime.meta.exitCode = outcome.exitCode
      if (outcome.cancelled || runtime.controller.signal.aborted) {
        this.finish(
          runtime,
          'cancelled',
          input.params.atomic
            ? 'The restore was cancelled. Nothing was changed.'
            : 'The restore was cancelled. Some changes may have been applied.',
          outcome.log,
        )
        return
      }
      if (outcome.exitCode !== 0) {
        this.finish(
          runtime,
          'failed',
          input.params.atomic
            ? 'The restore stopped with an error. Nothing was changed.'
            : 'The restore finished with errors.',
          outcome.log,
        )
        return
      }
      this.finish(runtime, 'done', undefined, outcome.log)
    } catch (err) {
      this.finish(
        runtime,
        runtime.controller.signal.aborted ? 'cancelled' : 'failed',
        runtime.controller.signal.aborted ? 'The restore was cancelled.' : messageOf(err),
      )
    } finally {
      await rm(file, { force: true })
    }
  }

  private finish(runtime: Runtime, status: JobStatus, message?: string, log?: string): void {
    // A cancel or shutdown that arrived while the tool was stopping stays what it was.
    if (
      (runtime.meta.status === 'cancelled' || runtime.meta.status === 'interrupted') &&
      status !== runtime.meta.status
    ) {
      return
    }
    runtime.meta.status = status
    runtime.meta.message = message
    runtime.meta.finishedAt = now()
    if (log !== undefined) runtime.meta.log = log
  }

  // -------------------------------------------------------------------------
  // Storage
  // -------------------------------------------------------------------------

  private jobDir(id: string): string {
    return path.join(this.dir, id)
  }

  private metaFile(id: string): string {
    return path.join(this.jobDir(id), META_FILE)
  }

  private async readMeta(id: string): Promise<Job | null> {
    let raw: string
    try {
      raw = await readFile(this.metaFile(id), 'utf8')
    } catch (err) {
      if ((err as NodeJS.ErrnoException).code === 'ENOENT') return null
      // A permission or disk error is not proof that the job is gone; keep the folder for the next start.
      throw err
    }
    let value: unknown
    try {
      value = JSON.parse(raw)
    } catch {
      console.error(`[powview] job ${id}: meta.json is not valid JSON; the folder is removed.`)
      return null
    }
    const parsed = jobSchema.safeParse(value)
    if (!parsed.success || parsed.data.id !== id) {
      console.error(`[powview] job ${id}: meta.json is not valid; the folder is removed.`)
      return null
    }
    return parsed.data as Job
  }

  private async persist(meta: Job): Promise<void> {
    const log = meta.log ? meta.log.slice(-EMBEDDED_LOG_CHARS) : undefined
    await writeJsonFile(this.metaFile(meta.id), { ...meta, log })
  }

  /** The same write as persist(), for the shutdown path where there is no time for the event loop. */
  private persistSync(meta: Job): void {
    const file = this.metaFile(meta.id)
    const log = meta.log ? meta.log.slice(-EMBEDDED_LOG_CHARS) : undefined
    try {
      writeFileSync(`${file}.${process.pid}.tmp`, JSON.stringify({ ...meta, log }, null, 2), { mode: 0o600 })
      renameSync(`${file}.${process.pid}.tmp`, file)
    } catch (err) {
      this.persistFailed(err)
    }
  }

  private maybePersist(runtime: Runtime): void {
    const time = Date.now()
    if (time - runtime.lastPersist < PROGRESS_WRITE_MS) return
    runtime.lastPersist = time
    void this.persist(runtime.meta).catch((err) => this.persistFailed(err))
  }

  private persistFailed(err: unknown): void {
    console.error('[powview] could not save a job:', messageOf(err))
  }

  /** Removes the payload files of a job, keeping meta.json. */
  private async removeJobFiles(id: string): Promise<void> {
    const dir = this.jobDir(id)
    const entries = await readdir(dir, { withFileTypes: true }).catch(() => [])
    for (const entry of entries) {
      if (entry.name === META_FILE) continue
      await rm(path.join(dir, entry.name), { recursive: true, force: true }).catch(() => {})
    }
  }

  /** The same cleanup for stopSync(), where the event loop is about to end. */
  private removeJobFilesSync(id: string): void {
    const dir = this.jobDir(id)
    let entries: string[]
    try {
      entries = readdirSync(dir)
    } catch {
      return
    }
    for (const name of entries) {
      if (name === META_FILE) continue
      try {
        rmSync(path.join(dir, name), { recursive: true, force: true })
      } catch {
        // nothing else to do while stopping
      }
    }
  }
}

const STORE_KEY = Symbol.for('powview.jobs.store')
const EXIT_KEY = Symbol.for('powview.jobs.exit-hook')
const globals = globalThis as unknown as Record<symbol, unknown>

/** The one store of this process. Kept on globalThis so a dev reload cannot start a second one. */
export function jobStore(): JobStore {
  let store = globals[STORE_KEY] as JobStore | undefined
  if (!store) {
    store = new JobStore({
      maxRunning: envInt('POWVIEW_MAX_JOBS', DEFAULT_MAX_RUNNING),
      retentionMs: envInt('POWVIEW_JOB_RETENTION_HOURS', DEFAULT_RETENTION_HOURS) * HOUR_MS,
    })
    globals[STORE_KEY] = store
  }
  globals[JOBS_STOP] ??= () => {
    ;(globals[STORE_KEY] as JobStore | undefined)?.stopSync()
  }
  if (!globals[EXIT_KEY]) {
    globals[EXIT_KEY] = true
    process.once('exit', () => {
      ;(globals[STORE_KEY] as JobStore | undefined)?.stopSync()
    })
  }
  return store
}
