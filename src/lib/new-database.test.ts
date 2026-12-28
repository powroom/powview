import { describe, expect, test } from 'bun:test'
import { databaseDraftOf, type FormState, initialForm, newDatabaseIncomplete } from './new-database'
import type { CreateSupport } from './types'

const ALL: CreateSupport = {
  localeProviders: ['libc', 'icu', 'builtin'],
  builtinLocales: ['C.UTF-8'],
  icuRules: true,
  collationVersion: true,
  strategy: true,
  oid: true,
}

const OLD: CreateSupport = {
  localeProviders: ['libc'],
  builtinLocales: [],
  icuRules: false,
  collationVersion: false,
  strategy: false,
  oid: false,
}

function form(changes: Partial<FormState>): FormState {
  return { ...initialForm, name: 'shop', ...changes }
}

describe('database draft', () => {
  test('the empty form is a database from template1 with no clauses', () => {
    const draft = databaseDraftOf(form({}), ALL)
    expect(draft.template).toBeNull()
    expect(draft.encoding).toBeNull()
    expect(draft.localeProvider).toBeNull()
    expect(draft.owner).toBeNull()
    expect(draft.name).toBe('shop')
  })

  test('a clean database sends template0, the encoding and the libc locale', () => {
    const draft = databaseDraftOf(form({ startFrom: 'clean', locale: ' C ' }), ALL)
    expect(draft.template).toBe('template0')
    expect(draft.encoding).toBe('UTF8')
    expect(draft.localeProvider).toBe('libc')
    expect(draft.locale).toBe('C')
  })

  test('a copy sends the database it copies and no encoding', () => {
    const draft = databaseDraftOf(form({ startFrom: 'copy', copyFrom: 'base' }), ALL)
    expect(draft.template).toBe('base')
    expect(draft.encoding).toBeNull()
  })

  test('a server with one provider gets no provider choice, so the draft sends null', () => {
    const draft = databaseDraftOf(form({ startFrom: 'clean', provider: 'icu', icuLocale: 'en' }), OLD)
    expect(draft.localeProvider).toBeNull()
    expect(draft.icuLocale).toBeNull()
  })

  test('a server that does not take ICU rules, collation version or strategy gets null for them', () => {
    const draft = databaseDraftOf(
      form({
        startFrom: 'clean',
        provider: 'icu',
        icuLocale: 'en',
        icuRules: 'x',
        collationVersion: '2',
        strategy: 'wal_log',
        oid: 5,
      }),
      { ...ALL, icuRules: false, collationVersion: false, strategy: false, oid: false },
    )
    expect(draft.localeProvider).toBe('icu')
    expect(draft.icuLocale).toBe('en')
    expect(draft.icuRules).toBeNull()
    expect(draft.collationVersion).toBeNull()
    expect(draft.strategy).toBeNull()
    expect(draft.oid).toBeNull()
  })

  test('a server that takes them gets them', () => {
    const draft = databaseDraftOf(
      form({ startFrom: 'clean', provider: 'icu', icuRules: ' r ', strategy: 'wal_log', oid: 7 }),
      ALL,
    )
    expect(draft.icuRules).toBe('r')
    expect(draft.strategy).toBe('wal_log')
    expect(draft.oid).toBe(7)
  })

  test('the split locale sends LC_COLLATE and LC_CTYPE instead of LOCALE', () => {
    const draft = databaseDraftOf(
      form({ startFrom: 'clean', splitLocale: true, lcCollate: 'C', lcCtype: 'C.UTF-8' }),
      ALL,
    )
    expect(draft.locale).toBeNull()
    expect(draft.lcCollate).toBe('C')
    expect(draft.lcCtype).toBe('C.UTF-8')
  })

  test('blank optional text is sent as null', () => {
    const draft = databaseDraftOf(form({ owner: '  ', comment: '', tablespace: ' ', copyFrom: '' }), ALL)
    expect(draft.owner).toBeNull()
    expect(draft.comment).toBeNull()
    expect(draft.tablespace).toBeNull()
  })

  test('the libc locale is not sent with the ICU provider', () => {
    const draft = databaseDraftOf(
      form({ startFrom: 'clean', provider: 'icu', locale: 'C', splitLocale: true, lcCollate: 'C', lcCtype: 'C' }),
      ALL,
    )
    expect(draft.locale).toBeNull()
    expect(draft.lcCollate).toBeNull()
    expect(draft.lcCtype).toBeNull()
  })

  test('settings are sent with trimmed names and their values as typed', () => {
    const draft = databaseDraftOf(form({ settings: [{ id: '1', name: ' work_mem ', value: '64MB' }] }), ALL)
    expect(draft.settings).toEqual([{ name: 'work_mem', value: '64MB' }])
  })
})

describe('new database incompleteness', () => {
  test('waits for the server options', () => {
    expect(newDatabaseIncomplete(form({}), undefined)).toBe('Still loading the server options.')
  })

  test('needs a name', () => {
    expect(newDatabaseIncomplete(form({ name: '  ' }), ALL)).toBe('Enter a name')
  })

  test('a copy needs the database to copy', () => {
    expect(newDatabaseIncomplete(form({ startFrom: 'copy' }), ALL)).toBe('Choose a database to copy.')
  })

  test('a complete form is not incomplete', () => {
    expect(newDatabaseIncomplete(form({}), ALL)).toBeNull()
  })
})
