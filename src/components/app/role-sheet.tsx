/**
 * The role sheet. The General tab edits the role: name, type, password, permissions,
 * membership, limits and advanced options. The Access tab sets what the role may do in the open
 * database. Each change shows the SQL it will run before it runs. Delete asks for the name first.
 */
import { useQueryClient } from '@tanstack/react-query'
import { Trash2Icon } from 'lucide-react'
import { useState } from 'react'
import { alterRole, dropRole } from '@/api/explorer'
import { AlertPanel } from '@/components/app/alert-panel'
import { FailureAlert } from '@/components/app/database-form-parts'
import { PickSelect, SwitchRow } from '@/components/app/form-parts'
import { RoleAccess } from '@/components/app/role-access'
import {
  type RoleForm,
  RolePasswordField,
  RoleSections,
  RoleTypeField,
  roleDraftOf,
  roleFormOf,
} from '@/components/app/role-form-parts'
import { Problem } from '@/components/app/problem'
import { SqlCodeView } from '@/components/sql/codemirror'
import {
  AlertDialog,
  AlertDialogClose,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogPopup,
  AlertDialogTitle,
} from '@/components/ui/alert-dialog'
import { Button } from '@/components/ui/button'
import { Field, FieldDescription, FieldLabel } from '@/components/ui/field'
import { Input } from '@/components/ui/input'
import {
  Sheet,
  SheetClose,
  SheetDescription,
  SheetFooter,
  SheetHeader,
  SheetPanel,
  SheetPopup,
  SheetTitle,
} from '@/components/ui/sheet'
import { Tabs, TabsList, TabsPanel, TabsTab } from '@/components/ui/tabs'
import { toastManager } from '@/components/ui/toast'
import { Tooltip, TooltipPopup, TooltipTrigger } from '@/components/ui/tooltip'
import { usePlannedChange } from '@/hooks/use-planned-change'
import { useRetained } from '@/hooks/use-retained'
import { roleNameProblem } from '@/lib/ddl'
import { maskedRoleDraft } from '@/lib/plan'
import { useProductionGuard } from '@/lib/production-guard'
import { keys } from '@/lib/queries'
import type { RoleInfo } from '@/lib/types'

type RoleTab = 'general' | 'access'

export function RoleSheet({
  connectionId,
  database,
  role,
  names,
  currentUser,
  readOnly,
  onClose,
}: {
  connectionId: string
  /** the database open in the app: the Access tab applies here */
  database: string
  /** the role to edit; null while the sheet is closed */
  role: RoleInfo | null
  /** every role name on the server */
  names: string[]
  /** the user pow/view connects as */
  currentUser: string
  readOnly: boolean
  onClose: () => void
}) {
  // keeps the last role while the sheet slides out
  const shown = useRetained(role)
  return (
    <Sheet
      onOpenChange={(open) => {
        if (!open) onClose()
      }}
      open={role !== null}
    >
      {/* the popup unmounts when the sheet closes, so each opening starts from the saved state */}
      <SheetPopup className="max-sm:w-full">
        {shown && (
          <RoleEditor
            connectionId={connectionId}
            currentUser={currentUser}
            database={database}
            names={names}
            onClose={onClose}
            readOnly={readOnly}
            role={shown}
          />
        )}
      </SheetPopup>
    </Sheet>
  )
}

/** Why the role cannot be changed from here, or null. The connection comes first, then the name. */
function roleEditIncomplete(readOnly: boolean, name: string): string | null {
  if (readOnly) return 'This connection is read-only.'
  return name ? null : 'Enter a name'
}

function RoleEditor({
  connectionId,
  database,
  role,
  names,
  currentUser,
  readOnly,
  onClose,
}: {
  connectionId: string
  database: string
  role: RoleInfo
  names: string[]
  currentUser: string
  readOnly: boolean
  onClose: () => void
}) {
  const queryClient = useQueryClient()
  const guard = useProductionGuard(connectionId, database)
  const [f, setForm] = useState<RoleForm>(() => roleFormOf(role))
  // a name shows its problem once it was typed in, or after a Save attempt; never on blur
  const [nameTouched, setNameTouched] = useState(false)
  const [tab, setTab] = useState<RoleTab>('general')
  const [deleteOpen, setDeleteOpen] = useState(false)

  const patch = (changes: Partial<RoleForm>) => setForm((prev) => ({ ...prev, ...changes }))
  // pow/view's own user cannot be renamed, changed to a group, or deleted from here
  const isSelf = role.isCurrentUser
  const locked = readOnly
  const identityLocked = readOnly || isSelf
  const others = names.filter((n) => n !== role.name)

  const draft = roleDraftOf(f, role)
  // the plan of the draft, with the password masked: the password never reaches a request or the cache
  const planDraft = maskedRoleDraft(draft)
  const change = usePlannedChange({
    incomplete: roleEditIncomplete(readOnly, draft.name),
    key: ['alter-role', connectionId, role.name, planDraft],
    plan: () => alterRole({ connectionId, name: role.name, draft: planDraft, dryRun: true }),
    run: () => alterRole({ connectionId, name: role.name, draft, dryRun: false }),
    confirm: (sql) => guard({ action: 'Change a role', sql }),
    // a partly applied change also changed the roles
    onAnswer: () => void queryClient.invalidateQueries({ queryKey: keys.roles(connectionId) }),
    onDone: () => {
      toastManager.add({ type: 'success', title: 'Role updated' })
      onClose()
    },
  })

  const shownNameIssue = nameTouched || change.attempted ? roleNameProblem(f.name, others, role.name) : null
  const kind = role.canLogin ? 'User' : 'Group'
  const sessions = `${role.sessions} ${role.sessions === 1 ? 'session' : 'sessions'}`

  return (
    <Tabs className="flex min-h-0 flex-1 flex-col gap-0" onValueChange={(v) => setTab(v as RoleTab)} value={tab}>
      <SheetHeader>
        <SheetTitle className="truncate pe-8">{role.name}</SheetTitle>
        <SheetDescription className="truncate">{`${kind} · ${sessions}`}</SheetDescription>
      </SheetHeader>
      <div className="px-6 pb-3">
        <TabsList>
          <TabsTab value="general">General</TabsTab>
          <TabsTab value="access">Access</TabsTab>
        </TabsList>
      </div>

      <TabsPanel className="flex min-h-0 flex-1 flex-col" keepMounted value="general">
        <form className="contents" {...change.formProps}>
          <SheetPanel className="flex flex-col gap-5">
            {readOnly ? (
              <p className="text-muted-foreground text-sm">This connection is read-only.</p>
            ) : (
              isSelf && (
                <p className="text-muted-foreground text-sm">
                  This is the user pow/view connects as. Its name and type cannot change here.
                </p>
              )
            )}

            <Field>
              <FieldLabel>Name</FieldLabel>
              <Input
                aria-invalid={Boolean(shownNameIssue) || undefined}
                autoComplete="off"
                className="font-mono text-[13px]"
                disabled={identityLocked}
                onChange={(e) => {
                  patch({ name: e.target.value })
                  setNameTouched(true)
                }}
                size="sm"
                spellCheck={false}
                value={f.name}
              />
              <Problem>{shownNameIssue}</Problem>
              <FieldDescription>
                {isSelf ? 'The connection logs in as this role, so it cannot be renamed.' : 'Renames the role on save.'}
              </FieldDescription>
            </Field>

            <RoleTypeField
              canLogin={f.canLogin}
              disabled={identityLocked}
              onChange={(canLogin) => patch({ canLogin })}
            />

            {f.canLogin && (
              <div className="flex flex-col gap-2">
                {role.hasPassword !== null && (
                  <p className="text-muted-foreground text-xs">{role.hasPassword ? 'Has a password' : 'No password'}</p>
                )}
                {f.password === null ? (
                  <div>
                    <Button disabled={locked} onClick={() => patch({ password: '' })} size="sm" variant="outline">
                      Change password
                    </Button>
                  </div>
                ) : (
                  <RolePasswordField
                    disabled={locked}
                    onChange={(password) => patch({ password })}
                    placeholder="Leave empty to keep it"
                    value={f.password}
                  />
                )}
              </div>
            )}

            <RoleSections disabled={locked} form={f} options={others} patch={patch} />

            <div className="flex flex-col gap-1.5">
              <span className="text-muted-foreground text-xs">SQL that will run</span>
              {/* fixed height: the sheet keeps its size as the SQL changes, and the box scrolls */}
              <div className="h-40 shrink-0 overflow-hidden rounded-lg border bg-muted/30">
                <SqlCodeView className="h-full" value={change.sql} />
              </div>
            </div>

            {change.failure && <FailureAlert failure={change.failure} />}
            {change.attempted && <Problem>{change.blocked}</Problem>}
          </SheetPanel>

          <SheetFooter className="flex-row items-center justify-between sm:justify-between">
            {locked ? (
              <SheetClose render={<Button variant="ghost" />}>Close</SheetClose>
            ) : (
              <>
                <Tooltip>
                  <TooltipTrigger render={<span className="inline-flex" />}>
                    <Button
                      disabled={isSelf}
                      onClick={() => setDeleteOpen(true)}
                      type="button"
                      variant="destructive-outline"
                    >
                      <Trash2Icon aria-hidden="true" />
                      {/* on phones only the icon fits next to Cancel and Save */}
                      <span className="max-sm:sr-only">Delete role</span>
                    </Button>
                  </TooltipTrigger>
                  {isSelf && (
                    <TooltipPopup>This is the user pow/view connects as, so it cannot be deleted.</TooltipPopup>
                  )}
                </Tooltip>
                <div className="flex items-center gap-2">
                  <SheetClose render={<Button variant="ghost" />}>Cancel</SheetClose>
                  <Tooltip>
                    <TooltipTrigger render={<span className="inline-flex" />}>
                      <Button disabled={Boolean(change.blocked)} loading={change.pending} type="submit">
                        Save changes
                      </Button>
                    </TooltipTrigger>
                    {change.blocked && <TooltipPopup>{change.blocked}</TooltipPopup>}
                  </Tooltip>
                </div>
              </>
            )}
          </SheetFooter>
        </form>

        {/* outside the form, so typing in the dialog never reaches the form's keyboard handling */}
        {!locked && (
          <DeleteRoleDialog
            connectionId={connectionId}
            currentUser={currentUser}
            database={database}
            name={role.name}
            onDeleted={onClose}
            onOpenChange={setDeleteOpen}
            open={deleteOpen}
            others={others}
          />
        )}
      </TabsPanel>

      <TabsPanel className="flex min-h-0 flex-1 flex-col" keepMounted value="access">
        <RoleAccess connectionId={connectionId} database={database} readOnly={readOnly} role={role.name} />
      </TabsPanel>
    </Tabs>
  )
}

function DeleteRoleDialog({
  connectionId,
  database,
  name,
  others,
  currentUser,
  open,
  onOpenChange,
  onDeleted,
}: {
  connectionId: string
  /** the database open in the app, for the production guard and the privileges note */
  database: string
  name: string
  /** the other roles, for the owner of the objects */
  others: string[]
  /** the default owner of the objects the role leaves behind */
  currentUser: string
  open: boolean
  onOpenChange: (open: boolean) => void
  onDeleted: () => void
}) {
  return (
    <AlertDialog onOpenChange={onOpenChange} open={open}>
      <AlertDialogPopup>
        <DeleteRoleForm
          connectionId={connectionId}
          currentUser={currentUser}
          database={database}
          name={name}
          onDeleted={onDeleted}
          onOpenChange={onOpenChange}
          others={others}
        />
      </AlertDialogPopup>
    </AlertDialog>
  )
}

/** The body of the delete dialog. It mounts with the popup, so each opening starts empty. */
function DeleteRoleForm({
  connectionId,
  database,
  name,
  others,
  currentUser,
  onOpenChange,
  onDeleted,
}: {
  connectionId: string
  database: string
  name: string
  others: string[]
  currentUser: string
  onOpenChange: (open: boolean) => void
  onDeleted: () => void
}) {
  const queryClient = useQueryClient()
  const guard = useProductionGuard(connectionId, database)
  const [typed, setTyped] = useState('')
  const [reassign, setReassign] = useState(currentUser)
  const [dropOwned, setDropOwned] = useState(false)
  const reassignTo = reassign || null
  const change = usePlannedChange({
    incomplete: null,
    key: ['drop-role', connectionId, name, reassignTo, dropOwned],
    plan: () => dropRole({ connectionId, name, reassignTo, dropOwned, dryRun: true }),
    run: () => dropRole({ connectionId, name, reassignTo, dropOwned, dryRun: false }),
    confirm: (sql) => guard({ action: 'Delete a role', sql, destructive: true }),
    onAnswer: () => void queryClient.invalidateQueries({ queryKey: keys.roles(connectionId) }),
    onDone: () => {
      toastManager.add({ type: 'success', title: 'Role deleted', description: name })
      onOpenChange(false)
      onDeleted()
    },
  })
  const choices = [{ label: 'Nobody', value: '' }, ...others.map((r) => ({ label: r, value: r }))]

  return (
    <>
      <AlertDialogHeader>
        <AlertDialogTitle>{`Delete role ${name}?`}</AlertDialogTitle>
        <AlertDialogDescription>This removes the role. It cannot be undone.</AlertDialogDescription>
      </AlertDialogHeader>
      <AlertPanel>
        <Field>
          <FieldLabel className="font-normal text-muted-foreground">
            Type <span className="font-medium font-mono text-foreground">{name}</span> to confirm
          </FieldLabel>
          <Input
            autoFocus
            className="font-mono text-[13px]"
            onChange={(e) => setTyped(e.target.value)}
            spellCheck={false}
            value={typed}
          />
        </Field>
        <Field>
          <FieldLabel>Give its objects to</FieldLabel>
          <PickSelect choices={choices} onChange={setReassign} value={reassign} />
          <FieldDescription>{`Objects it owns in ${database} go to this role.`}</FieldDescription>
        </Field>
        <SwitchRow
          checked={dropOwned}
          help={`Also removes what it was granted, in ${database}.`}
          onChange={setDropOwned}
          title="Remove its privileges"
        />
        <p className="text-muted-foreground text-xs">Objects and privileges in other databases are not touched.</p>
        <div className="flex flex-col gap-1.5">
          <span className="text-muted-foreground text-xs">SQL that will run</span>
          <div className="h-20 shrink-0 overflow-hidden rounded-lg border bg-muted/30">
            <SqlCodeView className="h-full" value={change.sql} />
          </div>
        </div>
        {change.failure && <FailureAlert failure={change.failure} />}
      </AlertPanel>
      <AlertDialogFooter>
        <AlertDialogClose render={<Button variant="ghost" />}>Cancel</AlertDialogClose>
        <Tooltip>
          <TooltipTrigger render={<span className="inline-flex" />}>
            <Button
              disabled={typed !== name || Boolean(change.blocked)}
              loading={change.pending}
              onClick={change.submit}
              variant="destructive"
            >
              Delete role
            </Button>
          </TooltipTrigger>
          {change.blocked && <TooltipPopup>{change.blocked}</TooltipPopup>}
        </Tooltip>
      </AlertDialogFooter>
    </>
  )
}
