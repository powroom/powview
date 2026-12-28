/**
 * New database dialog. The name comes first, then what to start from. Owner, encoding and
 * locale, access and advanced options sit in collapsible sections, and each option shows only
 * when this server takes it. The SQL box shows the statements the server will run, as the server
 * plans them while the form changes.
 */
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { useNavigate } from '@tanstack/react-router'
import { useState } from 'react'
import { createDatabase } from '@/api/explorer'
import { PickSelect, SectionTitle, Segments, SwitchRow, WholeNumberField } from '@/components/app/form-parts'
import { DatabaseSettingsEditor } from '@/components/app/database-form-parts'
import { NewObjectDialog, NewObjectForm } from '@/components/app/new-object-dialog'
import { Problem } from '@/components/app/problem'
import { Accordion, AccordionItem, AccordionPanel, AccordionTrigger } from '@/components/ui/accordion'
import {
  Autocomplete,
  AutocompleteInput,
  AutocompleteItem,
  AutocompleteList,
  AutocompletePopup,
} from '@/components/ui/autocomplete'
import { Field, FieldDescription, FieldLabel } from '@/components/ui/field'
import { Input } from '@/components/ui/input'
import { Skeleton } from '@/components/ui/skeleton'
import { Textarea } from '@/components/ui/textarea'
import { toastManager } from '@/components/ui/toast'
import { nameProblem } from '@/lib/ddl'
import { usePlannedChange } from '@/hooks/use-planned-change'
import { useProductionGuard } from '@/lib/production-guard'
import { allDatabasesQuery, databaseCreateOptionsQuery, keys, rolesQuery, serverInfoQuery } from '@/lib/queries'
import {
  databaseDraftOf,
  type FormState,
  initialForm,
  newDatabaseIncomplete,
  type Provider,
  type StartFrom,
  type Strategy,
} from '@/lib/new-database'
import type { CreateSupport, DatabaseCreateOptions, DatabaseInfo } from '@/lib/types'

const PROVIDER_LABELS: Record<Provider, string> = { libc: 'libc', icu: 'ICU', builtin: 'Builtin' }

const START_HINTS: Record<StartFrom, string> = {
  empty: 'A new database like template1, the server default.',
  clean: 'A bare database from template0. Lets you pick another encoding and locale.',
  copy: 'Copies every table and row. Nobody may be connected to it while it copies; pow/view closes its own connections first.',
}

const START_CHOICES: { label: string; value: StartFrom }[] = [
  { label: 'Empty', value: 'empty' },
  { label: 'Clean', value: 'clean' },
  { label: 'Copy', value: 'copy' },
]

const SKELETON_FIELD = 'h-8 w-full rounded-lg'

function encodingSummary(f: FormState): string {
  if (f.startFrom !== 'clean') return ''
  let locale = ''
  if (f.provider === 'icu') locale = f.icuLocale.trim() && `${f.icuLocale.trim()} (ICU)`
  else if (f.provider === 'builtin') locale = `${f.builtinLocale} (builtin)`
  else if (f.splitLocale) locale = [f.lcCollate.trim(), f.lcCtype.trim()].filter(Boolean).join(' / ')
  else locale = f.locale.trim()
  return [f.encoding, locale].filter(Boolean).join(' · ')
}

function accessSummary(f: FormState): string {
  const changed = [f.comment.trim() !== '', f.limit !== null, !f.allowConnections, f.tablespace !== ''].filter(Boolean)
  return changed.length === 0 ? '' : `${changed.length} changed`
}

function advancedSummary(f: FormState): string {
  const changed = [
    f.strategy !== '',
    f.isTemplate,
    f.oid !== null,
    f.startFrom === 'clean' && f.collationVersion.trim() !== '',
  ].filter(Boolean)
  const count = changed.length + f.settings.length
  return count === 0 ? '' : `${count} changed`
}

/** A text box with suggestions. It also accepts any text the suggestions do not list. */
function SuggestInput({
  value,
  suggestions,
  placeholder,
  onChange,
}: {
  value: string
  suggestions: string[]
  placeholder?: string
  onChange: (value: string) => void
}) {
  return (
    <Autocomplete items={suggestions} onValueChange={(v) => onChange(v)} openOnInputClick value={value}>
      <AutocompleteInput className="font-mono text-[13px]" placeholder={placeholder} size="sm" spellCheck={false} />
      <AutocompletePopup>
        <AutocompleteList>
          {(item: string) => (
            <AutocompleteItem className="font-mono text-[13px]" key={item} value={item}>
              {item}
            </AutocompleteItem>
          )}
        </AutocompleteList>
      </AutocompletePopup>
    </Autocomplete>
  )
}

type Patch = (changes: Partial<FormState>) => void

/** The settings the new database takes from its source: the template's, or the copied database's. */
function sourceSummary(
  f: FormState,
  options: DatabaseCreateOptions | undefined,
  databases: DatabaseInfo[] | undefined,
): string {
  if (f.startFrom === 'empty') {
    if (!options) return ''
    const t = options.templateDefaults
    return `${t.encoding} · ${t.collate} · ${t.localeProvider}`
  }
  const source = databases?.find((d) => d.name === f.copyFrom)
  return source ? `${source.encoding} · ${source.collate}` : ''
}

function EncodingSection({
  f,
  patch,
  options,
  databases,
}: {
  f: FormState
  patch: Patch
  options: DatabaseCreateOptions | undefined
  databases: DatabaseInfo[] | undefined
}) {
  if (f.startFrom !== 'clean') {
    const from = sourceSummary(f, options, databases)
    return (
      <>
        <p className="min-h-5 text-sm">{from && `From the template: ${from}`}</p>
        <p className="text-muted-foreground text-xs">Choose Clean to pick another encoding or locale.</p>
      </>
    )
  }

  const supports = options?.supports
  // the provider is chosen only when the server offers more than one; otherwise libc applies
  const providerChoice = supports !== undefined && supports.localeProviders.length > 1
  const provider: Provider = providerChoice ? f.provider : 'libc'
  const providers = (supports?.localeProviders ?? []).map((p) => ({ label: PROVIDER_LABELS[p], value: p }))
  const builtinLocales = (supports?.builtinLocales ?? []).map((l) => ({ label: l, value: l }))

  return (
    <>
      <Field>
        <FieldLabel>Encoding</FieldLabel>
        {options ? (
          <PickSelect
            choices={options.encodings.map((e) => ({ label: e, value: e }))}
            onChange={(encoding) => patch({ encoding })}
            value={f.encoding}
          />
        ) : (
          <Skeleton className={SKELETON_FIELD} />
        )}
      </Field>

      {providerChoice && (
        <Field>
          <FieldLabel>Locale provider</FieldLabel>
          <Segments<Provider>
            choices={providers}
            label="Locale provider"
            onChange={(next) => patch({ provider: next })}
            value={f.provider}
          />
        </Field>
      )}

      {provider === 'libc' && (
        <>
          {!f.splitLocale && (
            <Field>
              <FieldLabel>Locale</FieldLabel>
              {options ? (
                <SuggestInput
                  onChange={(locale) => patch({ locale })}
                  placeholder="Server default"
                  suggestions={options.libcLocales}
                  value={f.locale}
                />
              ) : (
                <Skeleton className={SKELETON_FIELD} />
              )}
            </Field>
          )}
          <SwitchRow
            checked={f.splitLocale}
            help="Sets LC_COLLATE and LC_CTYPE separately."
            onChange={(splitLocale) => patch({ splitLocale })}
            title="Set collation and character type separately"
          />
          {f.splitLocale && (
            <>
              <Field>
                <FieldLabel>LC_COLLATE</FieldLabel>
                {options ? (
                  <SuggestInput
                    onChange={(lcCollate) => patch({ lcCollate })}
                    placeholder="Server default"
                    suggestions={options.libcLocales}
                    value={f.lcCollate}
                  />
                ) : (
                  <Skeleton className={SKELETON_FIELD} />
                )}
              </Field>
              <Field>
                <FieldLabel>LC_CTYPE</FieldLabel>
                {options ? (
                  <SuggestInput
                    onChange={(lcCtype) => patch({ lcCtype })}
                    placeholder="Server default"
                    suggestions={options.libcLocales}
                    value={f.lcCtype}
                  />
                ) : (
                  <Skeleton className={SKELETON_FIELD} />
                )}
              </Field>
            </>
          )}
        </>
      )}

      {provider === 'icu' && (
        <>
          <Field>
            <FieldLabel>ICU locale</FieldLabel>
            {options ? (
              <SuggestInput
                onChange={(icuLocale) => patch({ icuLocale })}
                placeholder="e.g. de-DE"
                suggestions={options.icuLocales}
                value={f.icuLocale}
              />
            ) : (
              <Skeleton className={SKELETON_FIELD} />
            )}
          </Field>
          {supports?.icuRules && (
            <Field>
              <FieldLabel>ICU rules</FieldLabel>
              <Textarea
                onChange={(e) => patch({ icuRules: e.target.value })}
                rows={2}
                spellCheck={false}
                value={f.icuRules}
              />
              <FieldDescription>{'Extra collation rules, for example &a < b'}</FieldDescription>
            </Field>
          )}
        </>
      )}

      {provider === 'builtin' && (
        <Field>
          <FieldLabel>Builtin locale</FieldLabel>
          <PickSelect
            choices={builtinLocales}
            onChange={(builtinLocale) => patch({ builtinLocale })}
            value={f.builtinLocale}
          />
        </Field>
      )}
    </>
  )
}

function AccessSection({
  f,
  patch,
  options,
}: {
  f: FormState
  patch: Patch
  options: DatabaseCreateOptions | undefined
}) {
  return (
    <>
      <Field>
        <FieldLabel>Comment</FieldLabel>
        <Textarea
          onChange={(e) => patch({ comment: e.target.value })}
          placeholder="What this database is for"
          rows={2}
          value={f.comment}
        />
      </Field>
      <Field>
        <FieldLabel>Connection limit</FieldLabel>
        <WholeNumberField min={0} onChange={(limit) => patch({ limit })} placeholder="No limit" value={f.limit} />
      </Field>
      <SwitchRow
        checked={f.allowConnections}
        help="When off, nobody can connect to the new database."
        onChange={(allowConnections) => patch({ allowConnections })}
        title="Allow connections"
      />
      {options && options.tablespaces.length > 1 && (
        <Field>
          <FieldLabel>Tablespace</FieldLabel>
          <PickSelect
            choices={[{ label: 'Default', value: '' }, ...options.tablespaces.map((t) => ({ label: t, value: t }))]}
            onChange={(tablespace) => patch({ tablespace })}
            value={f.tablespace}
          />
        </Field>
      )}
    </>
  )
}

function AdvancedSection({ f, patch, supports }: { f: FormState; patch: Patch; supports: CreateSupport | undefined }) {
  return (
    <>
      {supports?.strategy && (
        <Field>
          <FieldLabel>Strategy</FieldLabel>
          <Segments<Strategy>
            choices={[
              { label: 'Default', value: '' },
              { label: 'WAL log', value: 'wal_log' },
              { label: 'File copy', value: 'file_copy' },
            ]}
            label="Strategy"
            onChange={(strategy) => patch({ strategy })}
            value={f.strategy}
          />
          <FieldDescription>
            How the files are copied from the template. File copy is faster for big templates but writes a checkpoint.
          </FieldDescription>
        </Field>
      )}
      <SwitchRow
        checked={f.isTemplate}
        help="Lets others create databases from this one."
        onChange={(isTemplate) => patch({ isTemplate })}
        title="Is template"
      />
      {supports?.oid && (
        <Field>
          <FieldLabel>OID</FieldLabel>
          <WholeNumberField min={1} onChange={(oid) => patch({ oid })} placeholder="Automatic" value={f.oid} />
          <FieldDescription>Leave empty. Only for special cases such as matching another server.</FieldDescription>
        </Field>
      )}
      {supports?.collationVersion && f.startFrom === 'clean' && (
        <Field>
          <FieldLabel>Collation version</FieldLabel>
          <Input
            className="font-mono text-[13px]"
            onChange={(e) => patch({ collationVersion: e.target.value })}
            placeholder="Automatic"
            size="sm"
            spellCheck={false}
            value={f.collationVersion}
          />
          <FieldDescription>Leave empty to use the version the system reports.</FieldDescription>
        </Field>
      )}
      <div className="flex flex-col gap-2">
        <span className="font-medium text-sm">Database settings</span>
        <DatabaseSettingsEditor onChange={(settings) => patch({ settings })} rows={f.settings} />
      </div>
    </>
  )
}

export function CreateDatabaseDialog({
  connectionId,
  database,
  open,
  onOpenChange,
}: {
  connectionId: string
  database: string
  open: boolean
  onOpenChange: (open: boolean) => void
}) {
  return (
    <NewObjectDialog onOpenChange={onOpenChange} open={open}>
      <CreateDatabaseForm connectionId={connectionId} database={database} onOpenChange={onOpenChange} />
    </NewObjectDialog>
  )
}

/** The form of the New database dialog. It mounts with the popup, so each opening starts empty. */
function CreateDatabaseForm({
  connectionId,
  database,
  onOpenChange,
}: {
  connectionId: string
  database: string
  onOpenChange: (open: boolean) => void
}) {
  const navigate = useNavigate()
  const queryClient = useQueryClient()
  const guard = useProductionGuard(connectionId, database)
  const options = useQuery(databaseCreateOptionsQuery(connectionId)).data
  const databases = useQuery(allDatabasesQuery(connectionId)).data
  const roles = useQuery(rolesQuery(connectionId)).data
  const user = useQuery(serverInfoQuery(connectionId, database)).data?.user

  const [f, setForm] = useState<FormState>(initialForm)
  const patch: Patch = (changes) => setForm((prev) => ({ ...prev, ...changes }))

  const name = f.name.trim()
  const takenNames = (databases ?? []).map((d) => d.name)
  const supports = options?.supports
  const draft = databaseDraftOf(f, supports)
  const change = usePlannedChange({
    incomplete: newDatabaseIncomplete(f, supports),
    key: ['create-database', connectionId, draft],
    plan: () => createDatabase({ connectionId, draft, dryRun: true }),
    run: () => createDatabase({ connectionId, draft, dryRun: false }),
    confirm: (sql) => guard({ action: 'Create a database', sql }),
    // a partly applied create also changed the list
    onAnswer: () => void queryClient.invalidateQueries({ queryKey: keys.databases(connectionId) }),
    onDone: () => {
      toastManager.add({ type: 'success', title: 'Database created', description: name })
      onOpenChange(false)
      void navigate({ to: '/c/$connId/$db', params: { connId: connectionId, db: name } })
    },
  })

  const nameIssue = nameProblem(f.name, takenNames)
  const shownNameIssue = f.nameTouched || change.attempted ? nameIssue : null
  const roleChoices = [
    { label: user ? `You (${user})` : 'You', value: '' },
    ...(roles ?? []).map((r) => ({ label: r, value: r })),
  ]
  const copyChoices = (databases ?? []).filter((d) => d.name !== name).map((d) => ({ label: d.name, value: d.name }))
  const encodingDetail = encodingSummary(f)
  const accessDetail = accessSummary(f)
  const advancedDetail = advancedSummary(f)

  return (
    <NewObjectForm
      change={change}
      description="Only the name is needed. The other options are optional."
      submitLabel="Create database"
      title="New database"
    >
      <Field>
        <FieldLabel>Name</FieldLabel>
        <Input
          aria-invalid={Boolean(shownNameIssue) || undefined}
          autoFocus
          className="font-mono text-[13px]"
          onChange={(e) => patch({ name: e.target.value, nameTouched: true })}
          placeholder="e.g. analytics"
          size="sm"
          spellCheck={false}
          value={f.name}
        />
        <Problem>{shownNameIssue}</Problem>
      </Field>

      <Field>
        <FieldLabel>Start from</FieldLabel>
        <Segments<StartFrom>
          choices={START_CHOICES}
          label="Start from"
          onChange={(startFrom) => patch({ startFrom })}
          value={f.startFrom}
        />
        <FieldDescription>{START_HINTS[f.startFrom]}</FieldDescription>
        {f.startFrom === 'copy' &&
          (databases ? (
            <PickSelect
              choices={copyChoices}
              onChange={(copyFrom) => patch({ copyFrom })}
              placeholder="Choose a database"
              value={f.copyFrom || null}
            />
          ) : (
            <Skeleton className={SKELETON_FIELD} />
          ))}
      </Field>

      <Field>
        <FieldLabel>Owner</FieldLabel>
        {roles ? (
          <PickSelect choices={roleChoices} onChange={(owner) => patch({ owner })} value={f.owner} />
        ) : (
          <Skeleton className={SKELETON_FIELD} />
        )}
      </Field>

      <Accordion multiple>
        <AccordionItem value="encoding">
          <AccordionTrigger>
            <SectionTitle summary={encodingDetail} title="Encoding and locale" />
          </AccordionTrigger>
          <AccordionPanel className="flex flex-col gap-4">
            <EncodingSection databases={databases} f={f} options={options} patch={patch} />
          </AccordionPanel>
        </AccordionItem>
        <AccordionItem value="access">
          <AccordionTrigger>
            <SectionTitle summary={accessDetail} title="Access" />
          </AccordionTrigger>
          <AccordionPanel className="flex flex-col gap-4">
            <AccessSection f={f} options={options} patch={patch} />
          </AccordionPanel>
        </AccordionItem>
        <AccordionItem value="advanced">
          <AccordionTrigger>
            <SectionTitle summary={advancedDetail} title="Advanced" />
          </AccordionTrigger>
          <AccordionPanel className="flex flex-col gap-4">
            <AdvancedSection f={f} patch={patch} supports={supports} />
          </AccordionPanel>
        </AccordionItem>
      </Accordion>
    </NewObjectForm>
  )
}
