/**
 * Pieces the database sheet, the New database dialog and the role forms share: the failure alert
 * and the settings editor (name and value rows for ALTER DATABASE ... SET and ALTER ROLE ... SET).
 */
import { CircleAlertIcon, PlusIcon, Trash2Icon } from 'lucide-react'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import type { Failure } from '@/lib/admin-result'
import { randomId } from '@/lib/utils'

// the notice sits below the fields of a long form, so it can start outside the visible part
const showNotice = (notice: HTMLDivElement | null) => notice?.scrollIntoView({ block: 'nearest' })

/** Why a change did not go through. It scrolls into view when it appears. */
export function FailureAlert({ failure }: { failure: Failure }) {
  return (
    <div className="p-0.5" ref={showNotice}>
      <Alert variant="error">
        <CircleAlertIcon />
        <AlertTitle>{failure.title}</AlertTitle>
        <AlertDescription className="whitespace-pre-wrap break-words">
          {failure.message}
          {failure.statement && <code className="mt-1 block font-mono text-xs">{failure.statement}</code>}
        </AlertDescription>
      </Alert>
    </div>
  )
}

export interface SettingRow {
  id: string
  name: string
  value: string
}

/**
 * Setting rows. The server judges the names and values, and its refusal shows in the SQL box.
 */
export function DatabaseSettingsEditor({
  rows,
  onChange,
  disabled = false,
  help = 'Defaults for every session in this database, such as search_path or statement_timeout.',
}: {
  rows: SettingRow[]
  onChange: (rows: SettingRow[]) => void
  disabled?: boolean
  /** the line above the rows: what the settings apply to */
  help?: string
}) {
  const update = (id: string, patch: Partial<Omit<SettingRow, 'id'>>) =>
    onChange(rows.map((r) => (r.id === id ? { ...r, ...patch } : r)))

  return (
    <div className="flex flex-col gap-3">
      <p className="text-muted-foreground text-xs">{help}</p>
      {rows.map((row) => {
        return (
          <div className="flex flex-col gap-1" key={row.id}>
            <div className="grid grid-cols-[minmax(0,1fr)_minmax(0,1fr)_auto] items-center gap-2">
              <Input
                aria-label="Setting name"
                autoComplete="off"
                className="font-mono text-[13px]"
                disabled={disabled}
                onChange={(e) => update(row.id, { name: e.target.value })}
                placeholder="search_path"
                size="sm"
                spellCheck={false}
                value={row.name}
              />
              <Input
                aria-label="Setting value"
                autoComplete="off"
                className="font-mono text-[13px]"
                disabled={disabled}
                onChange={(e) => update(row.id, { value: e.target.value })}
                placeholder="value"
                size="sm"
                spellCheck={false}
                value={row.value}
              />
              <Button
                aria-label="Remove setting"
                disabled={disabled}
                onClick={() => onChange(rows.filter((r) => r.id !== row.id))}
                size="icon-sm"
                type="button"
                variant="ghost"
              >
                <Trash2Icon aria-hidden="true" />
              </Button>
            </div>
          </div>
        )
      })}
      <div>
        <Button
          disabled={disabled}
          onClick={() => onChange([...rows, { id: randomId(), name: '', value: '' }])}
          size="sm"
          type="button"
          variant="outline"
        >
          <PlusIcon aria-hidden="true" />
          Add setting
        </Button>
      </div>
    </div>
  )
}
