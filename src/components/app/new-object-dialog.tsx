/**
 * The New database and New role dialogs. `NewObjectDialog` is the dialog and its popup. The form
 * goes inside the popup, so its state starts empty at each opening. `NewObjectForm` is the frame of
 * that form: the fields in the middle, the box with the SQL that will run, the failure of the last
 * try, and the Cancel and Create buttons. Create is off while `change.blocked` says why. Enter in a
 * field then counts as a try, and the reason shows above the buttons.
 */
import type { ReactNode } from 'react'
import { FailureAlert } from '@/components/app/database-form-parts'
import { Problem } from '@/components/app/problem'
import { SqlCodeView } from '@/components/sql/codemirror'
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
import { Tooltip, TooltipPopup, TooltipTrigger } from '@/components/ui/tooltip'
import type { usePlannedChange } from '@/hooks/use-planned-change'

/** The dialog and its popup. The children are the form, which mounts with the popup. */
export function NewObjectDialog({
  open,
  onOpenChange,
  children,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  children: ReactNode
}) {
  return (
    <Dialog onOpenChange={onOpenChange} open={open}>
      <DialogPopup className="sm:max-w-2xl">{children}</DialogPopup>
    </Dialog>
  )
}

/** The frame of a New dialog's form, with the change it makes. Rendered inside the popup. */
export function NewObjectForm({
  title,
  description,
  submitLabel,
  change,
  children,
}: {
  title: string
  description: string
  submitLabel: string
  change: ReturnType<typeof usePlannedChange>
  children: ReactNode
}) {
  return (
    <form className="contents" {...change.formProps}>
      <DialogHeader>
        <DialogTitle>{title}</DialogTitle>
        <DialogDescription>{description}</DialogDescription>
      </DialogHeader>

      {/* fixed height: the dialog keeps its size while typing and while the options load */}
      <div className="h-[min(33rem,calc(100dvh-21rem))]">
        <DialogPanel className="flex flex-col gap-5">{children}</DialogPanel>
      </div>

      <div className="flex flex-col gap-1.5 px-6 pt-1 pb-4">
        <span className="text-muted-foreground text-xs">SQL that will run</span>
        <div className="h-20 shrink-0 overflow-hidden rounded-lg border bg-muted/30 sm:h-24">
          <SqlCodeView className="h-full" value={change.sql} />
        </div>
        {change.failure && <FailureAlert failure={change.failure} />}
        {change.attempted && <Problem>{change.blocked}</Problem>}
      </div>

      {/* one row on phones too: Cancel and Create side by side */}
      <DialogFooter className="flex-row justify-end">
        <DialogClose render={<Button type="button" variant="ghost" />}>Cancel</DialogClose>
        <Tooltip>
          <TooltipTrigger
            render={
              // a disabled button gets no pointer events: the wrapper shows why
              <span className="inline-flex" />
            }
          >
            <Button disabled={Boolean(change.blocked)} loading={change.pending} type="submit">
              {submitLabel}
            </Button>
          </TooltipTrigger>
          {change.blocked && <TooltipPopup>{change.blocked}</TooltipPopup>}
        </Tooltip>
      </DialogFooter>
    </form>
  )
}
