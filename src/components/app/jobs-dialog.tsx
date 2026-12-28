import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ChevronDownIcon, CircleAlertIcon, DownloadIcon, ListChecksIcon, UploadIcon } from 'lucide-react'
import { useState } from 'react'
import { ConfirmDialog } from '@/components/app/confirm-dialog'
import { CopyButton } from '@/components/app/copy-button'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import {
  Dialog,
  DialogClose,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogPanel,
  DialogPopup,
  DialogTitle,
} from '@/components/ui/dialog'
import { Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle } from '@/components/ui/empty'
import { Skeleton } from '@/components/ui/skeleton'
import { Spinner } from '@/components/ui/spinner'
import { toastManager } from '@/components/ui/toast'
import { DUMP_FORMAT_LABELS } from '@/lib/db-export'
import { countLabel, formatBytes, formatDuration } from '@/lib/format'
import {
  JOB_STATUS_LABELS,
  isActiveJob,
  isTerminalJob,
  jobDownloadPath,
  jobDurationMs,
  jobTitle,
  type JobStatus,
  type JobSummary,
} from '@/lib/jobs'
import { cancelJob, dismissJob } from '@/api/jobs'
import { useJobsDialog } from '@/lib/jobs-dialog'
import { jobQuery, jobsQuery } from '@/lib/queries'
import { cn } from '@/lib/utils'

type Confirm = { kind: 'cancel' | 'dismiss'; job: JobSummary }

/** Every backup and restore of this server, newest first. */
export function JobsDialog() {
  const open = useJobsDialog((s) => s.open)
  const setOpen = useJobsDialog((s) => s.setOpen)
  const [expanded, setExpanded] = useState<string | null>(null)
  const [confirm, setConfirm] = useState<Confirm | null>(null)
  const queryClient = useQueryClient()
  const jobs = useQuery({ ...jobsQuery(), enabled: open })

  const cancel = useMutation({
    mutationFn: cancelJob,
    onSuccess: () => void queryClient.invalidateQueries({ queryKey: ['jobs'] }),
    onError: (err) => toastManager.add({ type: 'error', title: 'Could not cancel', description: err.message }),
  })
  const dismiss = useMutation({
    mutationFn: dismissJob,
    onSuccess: (_, id) => {
      if (expanded === id) setExpanded(null)
      void queryClient.invalidateQueries({ queryKey: ['jobs'] })
    },
    onError: (err) => toastManager.add({ type: 'error', title: 'Could not remove the job', description: err.message }),
  })

  const runConfirm = () => {
    if (!confirm) return
    if (confirm.kind === 'cancel') cancel.mutate(confirm.job.id)
    else dismiss.mutate(confirm.job.id)
    setConfirm(null)
  }

  return (
    <>
      <Dialog onOpenChange={setOpen} open={open}>
        <DialogPopup className="sm:max-w-2xl">
          <DialogHeader>
            <DialogTitle>Jobs</DialogTitle>
            <DialogDescription>
              Backups and restores run on the server, so you can close this page while they work. Finished jobs are
              removed automatically.
            </DialogDescription>
          </DialogHeader>

          <DialogPanel className="flex min-h-40 flex-col gap-2">
            {jobs.isPending ? (
              <>
                <Skeleton className="h-24 w-full" />
                <Skeleton className="h-24 w-full" />
              </>
            ) : jobs.error ? (
              <Alert variant="error">
                <CircleAlertIcon />
                <AlertDescription>{jobs.error.message}</AlertDescription>
              </Alert>
            ) : jobs.data.length === 0 ? (
              <Empty className="min-h-40">
                <EmptyHeader>
                  <EmptyMedia variant="icon">
                    <ListChecksIcon />
                  </EmptyMedia>
                  <EmptyTitle>No jobs yet</EmptyTitle>
                  <EmptyDescription>Start a backup or a restore and it shows up here.</EmptyDescription>
                </EmptyHeader>
              </Empty>
            ) : (
              jobs.data.map((job) => (
                <JobRow
                  expanded={expanded === job.id}
                  job={job}
                  key={job.id}
                  onConfirm={setConfirm}
                  onToggle={() => setExpanded(expanded === job.id ? null : job.id)}
                />
              ))
            )}
          </DialogPanel>

          <DialogFooter>
            <DialogClose render={<Button type="button" variant="ghost" />}>Close</DialogClose>
          </DialogFooter>
        </DialogPopup>
      </Dialog>

      <ConfirmDialog
        confirmLabel={confirm?.kind === 'cancel' ? 'Cancel the job' : 'Remove'}
        description={
          confirm?.kind === 'cancel'
            ? confirm.job.kind === 'restore' && confirm.job.atomic
              ? 'The restore stops and rolls back, so nothing is changed.'
              : confirm?.job.kind === 'restore'
                ? 'The restore stops. Some changes may already have been applied.'
                : 'The backup stops and its partial file is deleted.'
            : 'The job and any backup file it still holds are deleted from the server.'
        }
        destructive
        loading={cancel.isPending || dismiss.isPending}
        onConfirm={runConfirm}
        onOpenChange={(next) => {
          if (!next) setConfirm(null)
        }}
        open={confirm !== null}
        title={
          confirm?.kind === 'cancel'
            ? `Cancel ${confirm.job.kind === 'export' ? 'backup' : 'restore'} ${confirm.job.database}?`
            : 'Remove this job?'
        }
      />
    </>
  )
}

function JobRow({
  job,
  expanded,
  onToggle,
  onConfirm,
}: {
  job: JobSummary
  expanded: boolean
  onToggle: () => void
  onConfirm: (confirm: Confirm) => void
}) {
  const duration = jobDurationMs(job)
  const errors = job.errors ?? 0
  const doneWithErrors = job.status === 'done' && errors > 0

  return (
    <div className={cn('rounded-lg border bg-card/40 p-3', expanded && 'bg-card/70')}>
      <div className="flex items-start gap-3">
        <div className="mt-0.5 flex size-8 shrink-0 items-center justify-center rounded-md border bg-muted/40">
          {isActiveJob(job.status) ? (
            <Spinner className="size-4" />
          ) : job.kind === 'export' ? (
            <DownloadIcon aria-hidden="true" className="size-4 text-muted-foreground" />
          ) : (
            <UploadIcon aria-hidden="true" className="size-4 text-muted-foreground" />
          )}
        </div>

        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-2">
            <span className="font-medium text-sm">{jobTitle(job)}</span>
            <StatusBadge job={job} />
          </div>
          <div className="mt-0.5 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-muted-foreground text-xs tabular-nums">
            <span>{job.connectionName}</span>
            <span aria-hidden="true">·</span>
            <span>{DUMP_FORMAT_LABELS[job.format]}</span>
            {duration !== null && (
              <>
                <span aria-hidden="true">·</span>
                <span>{formatDuration(duration)}</span>
              </>
            )}
            {job.bytes !== undefined && (
              <>
                <span aria-hidden="true">·</span>
                <span>{formatBytes(job.bytes)}</span>
              </>
            )}
            {errors > 0 && (
              <>
                <span aria-hidden="true">·</span>
                <span className={doneWithErrors ? 'text-warning-foreground' : undefined}>
                  {countLabel(errors, 'error')}
                </span>
              </>
            )}
          </div>

          {job.message && (
            <p
              className={cn(
                'mt-1 text-xs',
                job.status === 'failed' ? 'text-destructive-foreground' : 'text-muted-foreground',
              )}
            >
              {job.message}
            </p>
          )}

          <div className="mt-2 flex flex-wrap items-center gap-1.5">
            {job.kind === 'export' && job.status === 'done' && (
              <Button render={<a href={jobDownloadPath(job.id)} />} size="sm" variant="outline">
                <DownloadIcon aria-hidden="true" />
                Download
              </Button>
            )}
            {isActiveJob(job.status) && (
              <Button onClick={() => onConfirm({ kind: 'cancel', job })} size="sm" variant="outline">
                Cancel
              </Button>
            )}
            {isTerminalJob(job.status) && (
              <Button onClick={() => onConfirm({ kind: 'dismiss', job })} size="sm" variant="ghost">
                Remove
              </Button>
            )}
            <Button aria-expanded={expanded} onClick={onToggle} size="sm" variant="ghost">
              Log
              <ChevronDownIcon aria-hidden="true" className={cn('transition-transform', expanded && 'rotate-180')} />
            </Button>
          </div>

          {expanded && <JobLog id={job.id} terminal={isTerminalJob(job.status)} />}
        </div>
      </div>
    </div>
  )
}

function StatusBadge({ job }: { job: JobSummary }) {
  const errors = job.errors ?? 0
  const label =
    job.status === 'done' && errors > 0 ? `Done with ${countLabel(errors, 'error')}` : JOB_STATUS_LABELS[job.status]
  return <Badge variant={badgeVariant(job.status, errors)}>{label}</Badge>
}

function badgeVariant(status: JobStatus, errors: number): 'success' | 'error' | 'warning' | 'info' | 'secondary' {
  if (status === 'done') return errors > 0 ? 'warning' : 'success'
  if (status === 'failed') return 'error'
  if (status === 'cancelled' || status === 'interrupted') return 'warning'
  if (status === 'running' || status === 'uploading') return 'info'
  return 'secondary'
}

function JobLog({ id, terminal }: { id: string; terminal: boolean }) {
  const detail = useQuery(jobQuery(id))
  const text = detail.data?.log ?? ''
  return (
    <div className="mt-2 overflow-hidden rounded-md border bg-muted/30">
      <div className="flex items-center justify-between gap-2 border-b px-2 py-1">
        <span className="text-muted-foreground text-xs">Log</span>
        {text !== '' && (
          <CopyButton size="sm" text={text} variant="ghost">
            Copy
          </CopyButton>
        )}
      </div>
      <pre className="max-h-48 overflow-auto whitespace-pre-wrap break-words p-2 font-mono text-[11px] leading-relaxed">
        {detail.error
          ? detail.error.message
          : detail.isPending
            ? 'Loading…'
            : text || (terminal ? 'No log.' : 'No log yet.')}
      </pre>
    </div>
  )
}
