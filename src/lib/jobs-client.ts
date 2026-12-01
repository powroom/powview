/** Calls the job routes from the browser. The server owns the jobs; this only reads and controls them. */

import type { DatabaseExportRequest } from './db-export'
import { EXPORT_JOB_PATH, JOBS_PATH, jobCancelPath, jobPath, type Job, type JobSummary } from './jobs'

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  const res = await fetch(path, {
    credentials: 'same-origin',
    ...init,
    headers: { Accept: 'application/json', ...init.headers },
  })
  if (!res.ok) {
    const body = (await res.json().catch(() => null)) as { error?: { message?: string } } | null
    throw new Error(body?.error?.message ?? `The server answered ${res.status}.`)
  }
  return (await res.json()) as T
}

export async function fetchJobs(): Promise<JobSummary[]> {
  return (await request<{ jobs: JobSummary[] }>(JOBS_PATH)).jobs
}

export async function fetchJob(id: string): Promise<Job> {
  return (await request<{ job: Job }>(jobPath(id))).job
}

export async function cancelJob(id: string): Promise<JobSummary> {
  return (
    await request<{ job: JobSummary }>(jobCancelPath(id), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: '{}',
    })
  ).job
}

export async function dismissJob(id: string): Promise<void> {
  const res = await fetch(jobPath(id), {
    method: 'DELETE',
    credentials: 'same-origin',
    headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
    body: '{}',
  })
  if (!res.ok) {
    const body = (await res.json().catch(() => null)) as { error?: { message?: string } } | null
    throw new Error(body?.error?.message ?? `The server answered ${res.status}.`)
  }
}

export async function createExportJob(req: DatabaseExportRequest): Promise<JobSummary> {
  const body = JSON.stringify(req)
  return (
    await request<{ job: JobSummary }>(EXPORT_JOB_PATH, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body,
    })
  ).job
}
