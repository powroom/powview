/** The job records as the server sends them, and the helpers that the jobs panel and the dialogs use. */

import type { DumpFormat, ExportContent } from './db-export'

const JOB_KINDS = ['export', 'restore'] as const
type JobKind = (typeof JOB_KINDS)[number]

export const JOB_STATUSES = ['uploading', 'queued', 'running', 'done', 'failed', 'cancelled', 'interrupted'] as const
export type JobStatus = (typeof JOB_STATUSES)[number]

export interface Job {
  id: string
  kind: JobKind
  status: JobStatus
  connectionId: string
  /** the name at the time the job was created; the connection may be renamed or deleted later */
  connectionName: string
  database: string
  /** the dump format: sql, sql-gz or custom, for a backup or a restore */
  format: DumpFormat
  /** exports only */
  content?: ExportContent
  /** restores only */
  atomic?: boolean
  clean?: boolean
  createdAt: string
  startedAt?: string
  finishedAt?: string
  /** bytes written by pg_dump for an export, or the uploaded file size for a restore */
  bytes?: number
  /** error lines in the tool's stderr, for a restore */
  errors?: number
  exitCode?: number
  /** why the job failed, was cancelled or was interrupted */
  message?: string
  /** the download name of a finished export */
  filename?: string
  /** the end of the tool's stderr */
  log?: string
}

/** What the list returns: the same record without the log, which can be large. */
export type JobSummary = Omit<Job, 'log'>

export const JOBS_PATH = '/api/jobs'
export const JOB_POLL_MS = 1500

export const jobPath = (id: string) => `${JOBS_PATH}/${id}`
export const jobCancelPath = (id: string) => `${jobPath(id)}/cancel`
export const jobDownloadPath = (id: string) => `${jobPath(id)}/download`
export const EXPORT_JOB_PATH = '/api/export/database'

export function isActiveJob(status: JobStatus): boolean {
  return status === 'uploading' || status === 'queued' || status === 'running'
}

export function isTerminalJob(status: JobStatus): boolean {
  return !isActiveJob(status)
}

/** "Backup shop" or "Restore shop", for the jobs panel and its messages. */
export function jobTitle(job: Pick<Job, 'kind' | 'database'>): string {
  return `${job.kind === 'export' ? 'Backup' : 'Restore'} ${job.database}`
}

export const JOB_STATUS_LABELS: Record<JobStatus, string> = {
  uploading: 'Uploading',
  queued: 'Queued',
  running: 'Running',
  done: 'Done',
  failed: 'Failed',
  cancelled: 'Cancelled',
  interrupted: 'Interrupted',
}

/** The time a running job has taken, or the time it took when it finished. */
export function jobDurationMs(job: Pick<Job, 'status' | 'startedAt' | 'finishedAt'>, now = Date.now()): number | null {
  if (!job.startedAt) return null
  const end = job.finishedAt ? Date.parse(job.finishedAt) : now
  const start = Date.parse(job.startedAt)
  return Number.isFinite(start) && Number.isFinite(end) ? Math.max(0, end - start) : null
}
