import { afterEach, describe, expect, test } from 'bun:test'
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import type { ConnectionConfig } from '@/lib/types'
import { isActiveJob, type Job } from '@/lib/jobs'
import { JobStore } from './jobs.server'
import { parseRange } from './jobs-http.server'

const ROOT = mkdtempSync(join(tmpdir(), 'powview-jobs-'))
const stores: JobStore[] = []

afterEach(async () => {
  await Promise.all(stores.splice(0).map((store) => store.stop()))
  rmSync(ROOT, { recursive: true, force: true })
  mkdirSync(ROOT, { recursive: true })
})

function connection(overrides: Partial<ConnectionConfig> = {}): ConnectionConfig {
  return {
    id: 'c1',
    name: 'Demo',
    color: 'blue',
    host: '127.0.0.1',
    port: 5432,
    database: 'shop',
    user: 'demo',
    ssl: 'disable',
    readOnly: false,
    production: false,
    aiAccess: 'off',
    createdAt: '2026-01-01T00:00:00.000Z',
    ...overrides,
  }
}

function store(options: ConstructorParameters<typeof JobStore>[0] = {}): JobStore {
  const created = new JobStore({ dir: join(ROOT, 'jobs'), ...options })
  stores.push(created)
  return created
}

/** A fake tool with the given body, executable by the job's Bun.spawn. */
function tool(name: string, body: string): string {
  const file = join(ROOT, name)
  writeFileSync(file, `#!/bin/sh\n${body}\n`, { mode: 0o755 })
  chmodSync(file, 0o755)
  return file
}

async function waitFor(store: JobStore, id: string, done: (job: Job) => boolean, timeout = 5_000): Promise<Job> {
  const end = Date.now() + timeout
  for (;;) {
    const job = await store.get(id)
    if (!job) throw new Error('The job disappeared.')
    if (done(job)) return job
    if (Date.now() > end) throw new Error(`The job stayed ${job.status}.`)
    await Bun.sleep(20)
  }
}

function request(overrides: Partial<{ content: 'all' | 'schema' | 'data'; format: 'sql' | 'sql-gz' | 'custom' }> = {}) {
  return { connection: 'c1', database: 'shop', content: 'all' as const, format: 'sql' as const, ...overrides }
}

describe('export jobs', () => {
  test('writes the dump to a file and marks the job done', async () => {
    const pgDump = tool('pg_dump-ok', "printf 'hello-dump'")
    const jobs = store()
    const created = await jobs.createExport({
      connection: connection(),
      database: 'shop',
      request: request(),
      pgDump,
    })
    const job = await waitFor(jobs, created.id, (next) => next.status === 'done')

    expect(job.kind).toBe('export')
    expect(job.bytes).toBe(10)
    expect(job.exitCode).toBe(0)
    expect(job.filename).toMatch(/^shop-.*\.sql$/)
    const download = await jobs.download(job.id)
    expect(download?.filename).toBe(job.filename)
    expect(download === null ? '' : readFileSync(download.file, 'utf8')).toBe('hello-dump')
  })

  test('keeps the last stderr lines and removes the partial file when pg_dump fails', async () => {
    const pgDump = tool('pg_dump-fail', "printf 'partial'\necho 'pg_dump: error: boom' >&2\nexit 3")
    const jobs = store()
    const created = await jobs.createExport({
      connection: connection(),
      database: 'shop',
      request: request(),
      pgDump,
    })
    const job = await waitFor(jobs, created.id, (next) => next.status === 'failed')

    expect(job.exitCode).toBe(3)
    expect(job.errors).toBeUndefined()
    expect(job.message).toContain('pg_dump failed (exit 3)')
    expect(job.log).toContain('pg_dump: error: boom')
    expect(await jobs.download(job.id)).toBeNull()
    expect(existsSync(join(ROOT, 'jobs', job.id, 'export.part'))).toBe(false)
  })

  test('cancel stops a running pg_dump and removes its file', async () => {
    const pgDump = tool('pg_dump-slow', "printf 'start'\nsleep 5\nprintf 'end'")
    const jobs = store()
    const created = await jobs.createExport({
      connection: connection(),
      database: 'shop',
      request: request(),
      pgDump,
    })
    await waitFor(jobs, created.id, (next) => next.status === 'running')

    const cancelled = await jobs.cancel(created.id)
    expect(cancelled?.status).toBe('cancelled')
    await jobs.stop()
    expect(existsSync(join(ROOT, 'jobs', created.id, 'export.part'))).toBe(false)
  })

  test('runs one job at a time when maxRunning is 1', async () => {
    const pgDump = tool('pg_dump-delay', "sleep 0.2\nprintf 'done'")
    const jobs = store({ maxRunning: 1 })
    const first = await jobs.createExport({ connection: connection(), database: 'one', request: request(), pgDump })
    const second = await jobs.createExport({ connection: connection(), database: 'two', request: request(), pgDump })

    const secondNow = await jobs.get(second.id)
    expect(secondNow === null ? '' : isActiveJob(secondNow.status)).toBe(true)
    await waitFor(jobs, first.id, (next) => next.status === 'done')
    const secondDone = await waitFor(jobs, second.id, (next) => next.status === 'done')
    expect(secondDone.database).toBe('two')
  })
})

describe('restore jobs', () => {
  test('runs psql on the uploaded file, then deletes the upload', async () => {
    const psql = tool('psql-ok', "echo 'restore ok' >&2")
    const jobs = store()
    const begun = await jobs.beginRestore({
      connection: connection(),
      params: { connection: 'c1', database: 'shop', format: 'sql', atomic: true, clean: false },
      binary: psql,
    })
    writeFileSync(begun.file, 'select 1;')
    await jobs.uploadComplete(begun.job.id, 9)

    const job = await waitFor(jobs, begun.job.id, (next) => next.status === 'done')
    expect(job.kind).toBe('restore')
    expect(job.errors).toBe(0)
    expect(job.bytes).toBe(9)
    expect(job.log).toContain('restore ok')
    expect(existsSync(begun.file)).toBe(false)
  })

  test('counts error lines and keeps the tool log when the restore fails', async () => {
    const psql = tool('psql-fail', "echo 'ERROR: boom' >&2\necho 'ERROR: more' >&2\nexit 1")
    const jobs = store()
    const begun = await jobs.beginRestore({
      connection: connection(),
      params: { connection: 'c1', database: 'shop', format: 'sql', atomic: true, clean: false },
      binary: psql,
    })
    writeFileSync(begun.file, 'select 1;')
    await jobs.uploadComplete(begun.job.id, 9)

    const job = await waitFor(jobs, begun.job.id, (next) => next.status === 'failed')
    expect(job.errors).toBe(2)
    expect(job.exitCode).toBe(1)
    expect(job.message).toBe('The restore stopped with an error. Nothing was changed.')
    expect(job.log).toContain('ERROR: boom')
  })

  test('cancel during the upload marks the job cancelled and removes the file', async () => {
    const psql = tool('psql-never', 'exit 0')
    const jobs = store()
    const begun = await jobs.beginRestore({
      connection: connection(),
      params: { connection: 'c1', database: 'shop', format: 'sql', atomic: true, clean: false },
      binary: psql,
    })
    writeFileSync(begun.file, 'partial upload')
    const cancelled = await jobs.cancel(begun.job.id)
    expect(cancelled?.status).toBe('cancelled')
    await jobs.uploadFailed(begun.job.id, new Error('the client went away'))
    const job = await jobs.get(begun.job.id)
    expect(job?.status).toBe('cancelled')
    expect(existsSync(begun.file)).toBe(false)
  })
})

describe('storage', () => {
  test('a job left running by a previous process becomes interrupted and loses its files', async () => {
    const id = '11111111-1111-4111-8111-111111111111'
    const dir = join(ROOT, 'jobs', id)
    mkdirSync(dir, { recursive: true })
    writeFileSync(
      join(dir, 'meta.json'),
      JSON.stringify({
        id,
        kind: 'export',
        status: 'running',
        connectionId: 'c1',
        connectionName: 'Demo',
        database: 'shop',
        format: 'sql',
        createdAt: '2026-01-01T00:00:00.000Z',
        startedAt: '2026-01-01T00:00:01.000Z',
        filename: 'shop.sql',
      }),
    )
    writeFileSync(join(dir, 'export.part'), 'partial')
    const jobs = store()
    const list = await jobs.list()
    expect(list).toHaveLength(1)
    expect(list[0]?.status).toBe('interrupted')
    expect(list[0]?.message).toBe('pow/view stopped before the job finished.')
    expect(existsSync(join(dir, 'export.part'))).toBe(false)
    expect(existsSync(join(dir, 'meta.json'))).toBe(true)
  })

  test('dismiss removes a finished job and its folder', async () => {
    const pgDump = tool('pg_dump-dismiss', "printf 'x'")
    const jobs = store()
    const created = await jobs.createExport({ connection: connection(), database: 'shop', request: request(), pgDump })
    await waitFor(jobs, created.id, (next) => next.status === 'done')

    expect(await jobs.dismiss(created.id)).toBe(true)
    expect(await jobs.get(created.id)).toBeNull()
    expect(await jobs.list()).toEqual([])
    expect(existsSync(join(ROOT, 'jobs', created.id))).toBe(false)
  })

  test('cleanup removes jobs past their retention time', async () => {
    const pgDump = tool('pg_dump-clean', "printf 'x'")
    const jobs = store({ retentionMs: 0 })
    const created = await jobs.createExport({ connection: connection(), database: 'shop', request: request(), pgDump })
    await waitFor(jobs, created.id, (next) => next.status === 'done')

    await jobs.cleanup()
    expect(await jobs.get(created.id)).toBeNull()
  })

  test('a running job cannot be dismissed', async () => {
    const pgDump = tool('pg_dump-hold', 'sleep 5')
    const jobs = store()
    const created = await jobs.createExport({ connection: connection(), database: 'shop', request: request(), pgDump })
    await waitFor(jobs, created.id, (next) => next.status === 'running')
    expect(await jobs.dismiss(created.id)).toBe(false)
    await jobs.cancel(created.id)
  })
})

describe('parseRange', () => {
  test('reads the byte ranges a download manager sends', () => {
    expect(parseRange(null, 100)).toBeNull()
    expect(parseRange('bytes=0-9', 100)).toEqual({ start: 0, end: 9 })
    expect(parseRange('bytes=10-', 100)).toEqual({ start: 10, end: 99 })
    expect(parseRange('bytes=-10', 100)).toEqual({ start: 90, end: 99 })
    expect(parseRange('bytes=0-999', 100)).toEqual({ start: 0, end: 99 })
  })

  test('refuses a range that cannot be served', () => {
    expect(parseRange('bytes=100-', 100)).toBe('invalid')
    expect(parseRange('bytes=5-4', 100)).toBe('invalid')
    expect(parseRange('bytes=0-1,3-4', 100)).toBe('invalid')
    expect(parseRange('bytes=-0', 100)).toBe('invalid')
    expect(parseRange('bytes=0-', 0)).toBe('invalid')
    expect(parseRange('items=0-1', 100)).toBe('invalid')
  })
})
