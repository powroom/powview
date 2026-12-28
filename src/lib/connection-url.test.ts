import { describe, expect, test } from 'bun:test'
import cases from '../../crates/powview-core/tests/fixtures/connection-urls.json'
import { buildConnectionUrl, looksLikeUrl, parseConnectionUrl } from './connection-url'
import type { SslMode } from './types'

describe('looksLikeUrl', () => {
  test.each([
    ['postgres://h/db', true],
    ['postgresql://h/db', true],
    ['POSTGRES://h/db', true],
    ['  postgresql://h/db  ', true],
    ['postgres:/h/db', false],
    ['postgres:', false],
    ['mysql://h/db', false],
    ['localhost:5432', false],
    ['', false],
  ])('%p -> %p', (value, expected) => {
    expect(looksLikeUrl(value)).toBe(expected)
  })
})

const SSL_MODES: readonly SslMode[] = ['disable', 'require', 'verify-full']

/** The fixture stores ssl as text. Any other value is an error in the fixture, not a default. */
function sslMode(text: string): SslMode {
  const mode = SSL_MODES.find((candidate) => candidate === text)
  if (mode === undefined) throw new Error(`the shared fixture has an unknown ssl mode: ${text}`)
  return mode
}

// Every case of the shared fixture, which the Rust unit test in url.rs also runs.
describe('parseConnectionUrl on the shared cases', () => {
  const shared = cases.map(({ name, url, parsed }) => ({
    name,
    url,
    parsed: parsed && { ...parsed, ssl: parsed.ssl === null ? null : sslMode(parsed.ssl) },
  }))
  test.each(shared)('$name', ({ url, parsed }) => {
    expect(parseConnectionUrl(url)).toEqual(parsed)
  })
})

describe('buildConnectionUrl', () => {
  const base = { host: 'db.internal', port: 5432, database: 'orders', user: 'ann', ssl: 'disable' as SslMode }

  test('a plain URL names the user, host, port and database, with no password', () => {
    expect(buildConnectionUrl(base)).toBe('postgresql://ann@db.internal:5432/orders')
  })

  test('ssl other than disable is written as sslmode', () => {
    expect(buildConnectionUrl({ ...base, ssl: 'require' })).toBe(
      'postgresql://ann@db.internal:5432/orders?sslmode=require',
    )
    expect(buildConnectionUrl({ ...base, ssl: 'verify-full' })).toBe(
      'postgresql://ann@db.internal:5432/orders?sslmode=verify-full',
    )
  })

  test('an IPv6 host is written in brackets', () => {
    expect(buildConnectionUrl({ ...base, host: '2001:db8::1' })).toBe('postgresql://ann@[2001:db8::1]:5432/orders')
  })

  test('an IPv6 zone id is written with its % escaped as %25', () => {
    expect(buildConnectionUrl({ ...base, host: 'fe80::1%eth0' })).toBe('postgresql://ann@[fe80::1%25eth0]:5432/orders')
  })

  test('a host without a colon is percent-encoded', () => {
    expect(buildConnectionUrl({ ...base, host: 'db/x y' })).toBe('postgresql://ann@db%2Fx%20y:5432/orders')
  })

  test('a password on the input is never written into the URL', () => {
    const withSecret = { ...base, password: 'hunter2' }
    const url = buildConnectionUrl(withSecret)
    expect(url).toBe('postgresql://ann@db.internal:5432/orders')
    expect(url).not.toContain('hunter2')
  })

  test('a password put into a built URL keeps the built host, port, database and ssl', () => {
    const built = buildConnectionUrl({
      host: '2001:db8::1',
      port: 5433,
      database: 'orders',
      user: 'ann',
      ssl: 'verify-full',
    })
    const withPassword = built.replace('postgresql://ann@', 'postgresql://ann:p#@/?:@')
    expect(parseConnectionUrl(withPassword)).toEqual({
      host: '2001:db8::1',
      port: 5433,
      database: 'orders',
      user: 'ann',
      password: 'p#@/?:',
      ssl: 'verify-full',
    })
  })

  test.each<[string]>([['ann'], ['we@ird:us/er%x y'], ['a+b&c=d']])('user %p round-trips through parse', (user) => {
    expect(parseConnectionUrl(buildConnectionUrl({ ...base, user }))?.user).toBe(user)
  })

  test.each<[string]>([['orders'], ['my db/x?y#z'], ['100%']])('database %p round-trips through parse', (database) => {
    expect(parseConnectionUrl(buildConnectionUrl({ ...base, database }))?.database).toBe(database)
  })

  // disable is not written, so a built URL does not give a TLS mode: the parse says null.
  test.each<[string, SslMode | null]>([
    ['disable', null],
    ['require', 'require'],
    ['verify-full', 'verify-full'],
  ])('ssl %s round-trips through parse', (_, ssl) => {
    expect(parseConnectionUrl(buildConnectionUrl({ ...base, ssl: ssl ?? 'disable' }))?.ssl).toBe(ssl)
  })

  test('host, port and database round-trip through parse, IPv6 and zone ids included', () => {
    for (const host of ['db.internal', '10.0.0.7', '2001:db8::1', 'fe80::1%eth0', 'db/x y']) {
      const parsed = parseConnectionUrl(buildConnectionUrl({ ...base, host, port: 6543 }))
      expect(parsed).toMatchObject({ host, port: 6543, database: 'orders', user: 'ann', password: null })
    }
  })
})
