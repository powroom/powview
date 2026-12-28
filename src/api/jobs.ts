import type { DatabaseExportRequest } from '@/lib/db-export'
import { EXPORT_JOB_PATH, JOBS_PATH, jobCancelPath, jobPath, type Job, type JobSummary } from '@/lib/jobs'
import { apiGet, apiSend } from './client'

/** The job routes. The server owns the backups and restores; the browser lists and controls them. */

export async function fetchJobs(): Promise<JobSummary[]> {
  return (await apiGet<{ jobs: JobSummary[] }>(JOBS_PATH)).jobs
}

export async function fetchJob(id: string): Promise<Job> {
  return (await apiGet<{ job: Job }>(jobPath(id))).job
}

export async function cancelJob(id: string): Promise<JobSummary> {
  return (await apiSend<{ job: JobSummary }>('POST', jobCancelPath(id), {})).job
}

export async function dismissJob(id: string): Promise<void> {
  await apiSend<void>('DELETE', jobPath(id), {})
}

export async function createExportJob(req: DatabaseExportRequest): Promise<JobSummary> {
  return (await apiSend<{ job: JobSummary }>('POST', EXPORT_JOB_PATH, req)).job
}
