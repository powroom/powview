import { describe, expect, test } from 'bun:test'
import {
  formatJobFormat,
  isActiveJob,
  isJobId,
  isTerminalJob,
  jobDurationMs,
  jobTitle,
  JOB_STATUSES,
  type Job,
} from './jobs'

describe('isJobId', () => {
  test('accepts the UUID the server makes', () => {
    expect(isJobId('11111111-1111-4111-8111-111111111111')).toBe(true)
    expect(isJobId(crypto.randomUUID())).toBe(true)
  })

  test('refuses anything else, so a path can never escape the jobs folder', () => {
    expect(isJobId('')).toBe(false)
    expect(isJobId('..')).toBe(false)
    expect(isJobId('../../etc/passwd')).toBe(false)
    expect(isJobId('11111111-1111-4111-8111-11111111111Z')).toBe(false)
    expect(isJobId('11111111111141118111111111111111')).toBe(false)
  })
})

describe('status helpers', () => {
  test('uploading, queued and running are active; the rest are terminal', () => {
    for (const status of JOB_STATUSES) {
      expect(isActiveJob(status)).toBe(status === 'uploading' || status === 'queued' || status === 'running')
      expect(isTerminalJob(status)).toBe(!isActiveJob(status))
    }
  })
})

describe('labels', () => {
  test('the job title names the kind and the database', () => {
    expect(jobTitle({ kind: 'export', database: 'shop' })).toBe('Backup shop')
    expect(jobTitle({ kind: 'restore', database: 'shop' })).toBe('Restore shop')
  })

  test('the format names are the same words the dialogs use', () => {
    expect(formatJobFormat('sql')).toBe('SQL')
    expect(formatJobFormat('sql-gz')).toBe('Compressed SQL')
    expect(formatJobFormat('custom')).toBe('pg_dump custom')
    expect(formatJobFormat('other')).toBe('other')
  })
})

describe('jobDurationMs', () => {
  const job = (patch: Partial<Job>): Pick<Job, 'status' | 'startedAt' | 'finishedAt'> => ({
    status: 'running',
    startedAt: '2026-01-01T00:00:00.000Z',
    ...patch,
  })

  test('a running job ends at the given time', () => {
    expect(jobDurationMs(job({}), Date.parse('2026-01-01T00:00:02.000Z'))).toBe(2_000)
  })

  test('a finished job uses its finish time', () => {
    expect(jobDurationMs(job({ status: 'done', finishedAt: '2026-01-01T00:00:05.000Z' }), 0)).toBe(5_000)
  })

  test('a job that has not started has no duration', () => {
    expect(jobDurationMs(job({ status: 'queued', startedAt: undefined }))).toBeNull()
  })
})
