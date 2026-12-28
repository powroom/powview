import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { type FormEvent, type KeyboardEvent, useState } from 'react'
import { type Failure, failureOf, resultFailure } from '@/lib/admin-result'
import { type PlannedChange, planQuery, planView, runPlanned } from '@/lib/plan'
import type { DatabaseAdminResult } from '@/lib/types'

/**
 * One change of a database or a role in a form: the server's plan of the draft while the person
 * types, and the change itself when they press the button. Every dialog of databases and roles works
 * this way, so they all show the statements, the refusals and the failures alike.
 *
 * `onAnswer` gets every answer of the server, also when the form is closed by then: refresh the lists
 * there, because a change that stopped halfway changed something too. `onDone` runs after a
 * change that went through, while the form is still open: close it there.
 */
export function usePlannedChange({
  onAnswer,
  onDone,
  ...change
}: PlannedChange & { onAnswer: (result: DatabaseAdminResult) => void; onDone: () => void }) {
  const queryClient = useQueryClient()
  // a try while the change is blocked, so the reason may show; it never shows before that
  const [attempted, setAttempted] = useState(false)
  const options = planQuery(change)
  const view = planView(change.incomplete, useQuery(options))
  const mutation = useMutation({
    mutationFn: () => runPlanned(change),
    onSuccess: (result) => {
      if (!result) return
      onAnswer(result)
      // some statements may have run, so the plan of the same draft is another one now
      if (!result.ok) void queryClient.invalidateQueries({ queryKey: options.queryKey })
    },
  })

  const submit = () => {
    if (view.blocked) setAttempted(true)
    else if (!mutation.isPending) mutation.mutate(undefined, { onSuccess: (result) => result?.ok && onDone() })
  }
  const failure: Failure | null = mutation.error
    ? failureOf(mutation.error)
    : mutation.data && !mutation.data.ok
      ? resultFailure(mutation.data)
      : null

  return {
    ...view,
    /** a try was made while the change was blocked: every problem of the form may show */
    attempted,
    /** why the last try did not go through, or null */
    failure,
    pending: mutation.isPending,
    submit,
    /** the handlers of the form around the fields */
    formProps: {
      onSubmit: (event: FormEvent) => {
        event.preventDefault()
        submit()
      },
      // Enter in a field does not submit a form whose button is off, so that try is caught here.
      // Enter that picks from an open list or ends an input method is no try.
      onKeyDown: (event: KeyboardEvent) => {
        const field = event.target as HTMLElement
        if (event.key !== 'Enter' || !view.blocked || event.nativeEvent.isComposing || field.tagName !== 'INPUT') return
        if (field.getAttribute('aria-expanded') === 'true') return
        event.preventDefault()
        submit()
      },
    },
  }
}
