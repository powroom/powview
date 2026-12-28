/**
 * New role dialog. Name and type come first, then the password for a user. Permissions,
 * membership, limits and advanced options sit in collapsible sections. The SQL box shows the
 * statements the server will run, as the server plans them while the form changes, with the
 * password masked.
 */
import { useQueryClient } from '@tanstack/react-query'
import { useState } from 'react'
import { createRole } from '@/api/explorer'
import { NewObjectDialog, NewObjectForm } from '@/components/app/new-object-dialog'
import { Problem } from '@/components/app/problem'
import {
  EMPTY_ROLE_FORM,
  RolePasswordField,
  RoleSections,
  RoleTypeField,
  type RoleForm,
  roleDraftOf,
} from '@/components/app/role-form-parts'
import { Field, FieldLabel } from '@/components/ui/field'
import { Input } from '@/components/ui/input'
import { toastManager } from '@/components/ui/toast'
import { usePlannedChange } from '@/hooks/use-planned-change'
import { roleNameProblem } from '@/lib/ddl'
import { maskedRoleDraft } from '@/lib/plan'
import { useProductionGuard } from '@/lib/production-guard'
import { keys } from '@/lib/queries'

export function CreateRoleDialog({
  connectionId,
  database,
  names,
  open,
  onOpenChange,
}: {
  connectionId: string
  /** the database open in the app, for the production guard */
  database: string
  /** every role name on the server, or undefined while the list loads */
  names: string[] | undefined
  open: boolean
  onOpenChange: (open: boolean) => void
}) {
  return (
    <NewObjectDialog onOpenChange={onOpenChange} open={open}>
      <CreateRoleForm connectionId={connectionId} database={database} names={names} onOpenChange={onOpenChange} />
    </NewObjectDialog>
  )
}

/** The form of the New role dialog. It mounts with the popup, so each opening starts empty. */
function CreateRoleForm({
  connectionId,
  database,
  names,
  onOpenChange,
}: {
  connectionId: string
  database: string
  names: string[] | undefined
  onOpenChange: (open: boolean) => void
}) {
  const queryClient = useQueryClient()
  const guard = useProductionGuard(connectionId, database)
  const [f, setForm] = useState<RoleForm>(EMPTY_ROLE_FORM)
  // the name was typed in, so its problem may show
  const [nameTouched, setNameTouched] = useState(false)
  const patch = (changes: Partial<RoleForm>) => setForm((prev) => ({ ...prev, ...changes }))

  const taken = names ?? []
  const draft = roleDraftOf(f)
  // the plan of the draft, with the password masked: the password never reaches a request or the cache
  const planDraft = maskedRoleDraft(draft)
  const change = usePlannedChange({
    incomplete: draft.name ? null : 'Enter a name',
    key: ['create-role', connectionId, planDraft],
    plan: () => createRole({ connectionId, draft: planDraft, dryRun: true }),
    run: () => createRole({ connectionId, draft, dryRun: false }),
    confirm: (sql) => guard({ action: 'Create a role', sql }),
    // a partly applied create also created the role
    onAnswer: () => void queryClient.invalidateQueries({ queryKey: keys.roles(connectionId) }),
    onDone: () => {
      toastManager.add({ type: 'success', title: 'Role created', description: draft.name })
      onOpenChange(false)
    },
  })

  const shownNameIssue = nameTouched || change.attempted ? roleNameProblem(f.name, taken) : null

  return (
    <NewObjectForm
      change={change}
      description="Only the name is needed. The other options are optional."
      submitLabel="Create role"
      title="New role"
    >
      <Field>
        <FieldLabel>Name</FieldLabel>
        <Input
          aria-invalid={Boolean(shownNameIssue) || undefined}
          autoFocus
          className="font-mono text-[13px]"
          onChange={(e) => {
            patch({ name: e.target.value })
            setNameTouched(true)
          }}
          placeholder="e.g. analyst"
          size="sm"
          spellCheck={false}
          value={f.name}
        />
        <Problem>{shownNameIssue}</Problem>
      </Field>

      <RoleTypeField canLogin={f.canLogin} disabled={false} onChange={(canLogin) => patch({ canLogin })} />

      {f.canLogin && (
        <RolePasswordField
          disabled={false}
          onChange={(password) => patch({ password })}
          placeholder="Leave empty for no password"
          value={f.password ?? ''}
        />
      )}

      <RoleSections disabled={false} form={f} options={taken} patch={patch} />
    </NewObjectForm>
  )
}
