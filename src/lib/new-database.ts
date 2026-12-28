/** The New database form: the draft it becomes for this server, and why it cannot be sent yet. */
import type { CreateSupport, DatabaseCreateDraft } from './types'

export type StartFrom = 'empty' | 'clean' | 'copy'
export type Provider = 'libc' | 'icu' | 'builtin'
export type Strategy = '' | 'wal_log' | 'file_copy'

/** Everything the New database dialog edits. Text fields stay strings; blank means "leave the clause out". */
export interface FormState {
  name: string
  /** the name was typed in, so its problem may show */
  nameTouched: boolean
  startFrom: StartFrom
  copyFrom: string
  /** '' is the current user */
  owner: string
  encoding: string
  provider: Provider
  locale: string
  /** LC_COLLATE and LC_CTYPE instead of LOCALE */
  splitLocale: boolean
  lcCollate: string
  lcCtype: string
  icuLocale: string
  icuRules: string
  builtinLocale: string
  collationVersion: string
  comment: string
  limit: number | null
  allowConnections: boolean
  /** '' is the default tablespace */
  tablespace: string
  strategy: Strategy
  isTemplate: boolean
  oid: number | null
  settings: { id: string; name: string; value: string }[]
}

/** The empty form: a new database from template1, owned by the current user. */
export const initialForm: FormState = {
  name: '',
  nameTouched: false,
  startFrom: 'empty',
  copyFrom: '',
  owner: '',
  encoding: 'UTF8',
  provider: 'libc',
  locale: '',
  splitLocale: false,
  lcCollate: '',
  lcCtype: '',
  icuLocale: '',
  icuRules: '',
  builtinLocale: 'C.UTF-8',
  collationVersion: '',
  comment: '',
  limit: null,
  allowConnections: true,
  tablespace: '',
  strategy: '',
  isTemplate: false,
  oid: null,
  settings: [],
}

const none = (value: string) => value.trim() || null

/** template0 for a clean database, the chosen database for a copy, and null (template1) otherwise. */
function templateOf(f: FormState): string | null {
  if (f.startFrom === 'clean') return 'template0'
  if (f.startFrom === 'copy') return none(f.copyFrom)
  return null
}

/**
 * The draft the server receives. A clause the dialog does not show is null here, and `supports` says
 * what it shows: nothing special while the server options still load, when the form cannot be sent yet
 * (see newDatabaseIncomplete). The provider is sent only when the server offers a choice of them.
 */
export function databaseDraftOf(f: FormState, supports: CreateSupport | undefined): DatabaseCreateDraft {
  const clean = f.startFrom === 'clean'
  const provider = clean && supports && supports.localeProviders.length > 1 ? f.provider : null
  const libc = clean && (provider === null || provider === 'libc')
  const icu = provider === 'icu'
  const builtin = provider === 'builtin'
  return {
    name: f.name.trim(),
    owner: none(f.owner),
    template: templateOf(f),
    encoding: clean ? f.encoding : null,
    localeProvider: provider,
    locale: libc && !f.splitLocale ? none(f.locale) : null,
    lcCollate: libc && f.splitLocale ? none(f.lcCollate) : null,
    lcCtype: libc && f.splitLocale ? none(f.lcCtype) : null,
    icuLocale: icu ? none(f.icuLocale) : null,
    icuRules: icu && supports?.icuRules ? none(f.icuRules) : null,
    builtinLocale: builtin ? none(f.builtinLocale) : null,
    collationVersion: clean && supports?.collationVersion ? none(f.collationVersion) : null,
    tablespace: none(f.tablespace),
    strategy: (supports?.strategy && f.strategy) || null,
    allowConnections: f.allowConnections,
    connectionLimit: f.limit,
    isTemplate: f.isTemplate,
    oid: supports?.oid ? f.oid : null,
    comment: none(f.comment),
    settings: f.settings.map((r) => ({ name: r.name.trim(), value: r.value })),
  }
}

/** Why the form cannot be sent yet, or null. The server judges everything else. */
export function newDatabaseIncomplete(f: FormState, supports: CreateSupport | undefined): string | null {
  if (!supports) return 'Still loading the server options.'
  if (!f.name.trim()) return 'Enter a name'
  if (f.startFrom === 'copy' && !f.copyFrom) return 'Choose a database to copy.'
  return null
}
