import { useQuery, useQueryClient } from '@tanstack/react-query'
import { CircleCheckIcon, TriangleAlertIcon } from 'lucide-react'
import { useEffect, useRef } from 'react'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Spinner } from '@/components/ui/spinner'
import { toastManager } from '@/components/ui/toast'
import { countLabel, formatBytes } from '@/lib/format'
import { isActiveJob, isTerminalJob, jobTitle, type JobStatus, type JobSummary } from '@/lib/jobs'
import { useJobsDialog } from '@/lib/jobs-dialog'
import { authStateQuery, jobsQuery, keys } from '@/lib/queries'

/**
 * A small pill with the jobs that are running or finished. It sits in the root layout, so it
 * survives navigation and a reload; the server keeps the job alive when the page is closed.
 */
export function JobsIndicator() {
  const { data: auth } = useQuery(authStateQuery())
  const enabled = Boolean(auth && (auth.authenticated || !auth.authEnabled))
  const { data: jobs } = useQuery({ ...jobsQuery(), enabled })
  const setOpen = useJobsDialog((s) => s.setOpen)
  const queryClient = useQueryClient()
  const previous = useRef<Map<string, JobStatus> | null>(null)

  useEffect(() => {
    if (!enabled || !jobs) return
    const before = previous.current
    const next = new Map(jobs.map((job) => [job.id, job.status]))
    // Before the first answer there is nothing to compare: seed the map without a burst of toasts.
    if (before !== null) {
      for (const job of jobs) {
        if (!isTerminalJob(job.status)) continue
        const was = before.get(job.id)
        if (was === undefined || isActiveJob(was)) notify(job, setOpen, queryClient)
      }
    }
    previous.current = next
  }, [enabled, jobs, queryClient, setOpen])

  if (!enabled || !jobs?.length) return null
  const active = jobs.filter((job) => isActiveJob(job.status))
  const failed = jobs.some((job) => job.status === 'failed' || job.status === 'interrupted')

  return (
    <div className="pointer-events-none fixed inset-x-0 bottom-4 z-40 flex justify-center print:hidden">
      <Button
        aria-label="Show backups and restores"
        className="pointer-events-auto h-9 gap-2 rounded-full bg-popover ps-3 pe-3.5 shadow-lg/5 dark:bg-popover"
        onClick={() => setOpen(true)}
        variant="outline"
      >
        {active.length > 0 ? (
          <Spinner className="size-3.5" />
        ) : failed ? (
          <TriangleAlertIcon aria-hidden="true" className="size-3.5 text-warning" />
        ) : (
          <CircleCheckIcon aria-hidden="true" className="size-3.5 text-success" />
        )}
        <span>{active.length > 0 ? `${active.length} ${active.length === 1 ? 'job' : 'jobs'} running` : 'Jobs'}</span>
        {active.length === 0 && (
          <Badge size="sm" variant="secondary">
            {jobs.length}
          </Badge>
        )}
      </Button>
    </div>
  )
}

function notify(
  job: JobSummary,
  setOpen: (open: boolean) => void,
  queryClient: ReturnType<typeof useQueryClient>,
): void {
  const errors = job.errors ?? 0
  const done = job.status === 'done'
  const ok = done && errors === 0
  const type = ok ? 'success' : job.status === 'cancelled' ? 'warning' : done ? 'warning' : 'error'

  let title: string
  if (job.kind === 'export') {
    title = ok ? 'Backup ready' : job.status === 'cancelled' ? 'Backup cancelled' : 'Backup failed'
  } else if (ok) {
    title = 'Restore finished'
  } else if (done) {
    title = `Restore finished with ${countLabel(errors, 'error')}`
  } else {
    title = job.status === 'cancelled' ? 'Restore cancelled' : 'Restore failed'
  }

  const description =
    job.message ??
    (job.kind === 'export' && ok && job.bytes !== undefined
      ? `${jobTitle(job)} · ${formatBytes(job.bytes)}`
      : `${jobTitle(job)} · ${job.connectionName}`)

  toastManager.add({
    type,
    title,
    description,
    actionProps: { children: 'View', onClick: () => setOpen(true) },
  })

  if (job.kind === 'restore') {
    void queryClient.invalidateQueries({ queryKey: keys.db(job.connectionId, job.database) })
  }
}
