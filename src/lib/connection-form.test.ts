import { describe, expect, test } from 'bun:test'
import { type FormState, applyUrl, effectiveAiAccess, namesOf, sshInputOf, toInput } from './connection-form'
import { CONNECTION_COLORS, type ConnectionInfo } from './types'

const COLOR = CONNECTION_COLORS[0]!

/** A form as the dialog holds it for a new connection, with the given fields changed. */
const form = (over: Partial<FormState> = {}): FormState => ({
  url: '',
  name: '',
  color: COLOR,
  host: 'localhost',
  port: '5432',
  database: 'postgres',
  user: 'postgres',
  password: '',
  ssl: 'disable',
  readOnly: false,
  production: false,
  aiAccess: 'read',
  ssh: false,
  sshHost: '',
  sshPort: '22',
  sshUser: '',
  sshAuth: 'password',
  sshPassword: '',
  sshKey: '',
  sshPassphrase: '',
  sshKeyReset: false,
  sshClearKey: false,
  ...over,
})

/** A saved connection, as the server lists it, with the given fields changed. */
const saved = (over: Partial<ConnectionInfo> = {}): ConnectionInfo => ({
  id: 'c1',
  name: 'Shop',
  color: COLOR,
  host: 'db.example',
  port: 5432,
  database: 'shop',
  user: 'app',
  hasPassword: true,
  ssl: 'disable',
  readOnly: false,
  production: false,
  aiAccess: 'read',
  createdAt: '2026-12-01T00:00:00Z',
  ...over,
})

describe('names the form did not type', () => {
  test('a saved name with a space at the end is kept when the form was not changed', () => {
    const conn = saved({ database: 'shop ', user: 'app ' })
    const f = form({ database: 'shop ', user: 'app ' })
    expect(namesOf(f, conn)).toEqual({ database: 'shop ', user: 'app ' })
    expect(toInput(f, conn)).toMatchObject({ database: 'shop ', user: 'app ' })
  })

  test('a name from a pasted URL is decoded once and kept, so shop%20 is "shop "', () => {
    const f = applyUrl(form(), 'postgresql://app%20x@db.example/shop%20', null)
    expect(toInput(f, null)).toMatchObject({ database: 'shop ', user: 'app x' })
  })

  test('a URL without a user leaves the user to the saved connection, kept as it is', () => {
    const conn = saved({ user: 'app ' })
    expect(namesOf(form({ url: 'postgres://db.example/shop', user: 'app ' }), conn).user).toBe('app ')
  })

  test('a URL without a user on a new connection sends the user of the form', () => {
    expect(namesOf(form({ url: 'postgresql://h/d', user: 'ops' }), null).user).toBe('ops')
  })

  test('a saved name that is only spaces is a name, so it can be sent', () => {
    const conn = saved({ database: '  ' })
    expect(namesOf(form({ database: '  ' }), conn).database).toBe('  ')
    expect(namesOf(form({ database: '' }), conn).database).toBe('')
  })

  test('a name changed after a URL was pasted is trimmed like any typed name', () => {
    const url = 'postgresql://app@db.example/shop%20'
    expect(toInput(form({ url, database: 'shop' }), null).database).toBe('shop')
    expect(toInput(form({ url, database: ' sales ' }), null).database).toBe('sales')
  })

  test('a changed saved name is trimmed, and a typed name is trimmed in a new connection', () => {
    expect(toInput(form({ database: 'shop' }), saved({ database: 'shop ' })).database).toBe('shop')
    expect(toInput(form({ database: ' sales ', user: ' ops ' }), null)).toMatchObject({
      database: 'sales',
      user: 'ops',
    })
  })

  test('a pasted URL that is not valid leaves the saved names to the form', () => {
    const conn = saved({ database: 'shop ' })
    expect(toInput(form({ url: 'not a url', database: 'shop ' }), conn).database).toBe('shop ')
  })

  test('the host is trimmed; it never holds a space', () => {
    expect(toInput(form({ host: ' db.example ' }), null).host).toBe('db.example')
  })
})

describe('SSH on the saved connection', () => {
  const tunnel = {
    host: 'bastion',
    port: 22,
    user: 'ops',
    auth: 'password' as const,
    hasPassword: true,
    hasKey: false,
  }

  test('SSH turned off on a connection that had a tunnel removes it: null', () => {
    expect(toInput(form({ ssh: false }), saved({ ssh: tunnel })).ssh).toBeNull()
  })

  test('SSH never on gives undefined, so nothing is changed', () => {
    expect(toInput(form({ ssh: false }), saved()).ssh).toBeUndefined()
    expect(toInput(form({ ssh: false }), null).ssh).toBeUndefined()
  })

  test('SSH on sends the tunnel', () => {
    const input = toInput(form({ ssh: true, sshHost: ' bastion ', sshUser: 'ops' }), saved({ ssh: tunnel }))
    expect(input.ssh).toMatchObject({ host: 'bastion', user: 'ops', auth: 'password', port: 22 })
  })
})

describe('a pasted URL fills the form', () => {
  test('a URL that gives no user and no TLS mode keeps the saved ones', () => {
    const f = applyUrl(
      form({ user: 'typed', ssl: 'require' }),
      'postgres://db.new:5433/shop',
      saved({ user: 'app', ssl: 'verify-full' }),
    )
    expect(f).toMatchObject({
      host: 'db.new',
      port: '5433',
      database: 'shop',
      user: 'app',
      ssl: 'verify-full',
      password: '',
    })
  })

  test('a new connection takes the defaults, not the values an earlier URL set', () => {
    const earlier = applyUrl(form(), 'postgres://ann@old.example/x?sslmode=require', null)
    expect(earlier).toMatchObject({ user: 'ann', ssl: 'require' })
    expect(applyUrl(earlier, 'postgres://h/d', null)).toMatchObject({
      host: 'h',
      database: 'd',
      user: 'postgres',
      ssl: 'disable',
    })
  })

  test('a URL that gives a user and a TLS mode sets them', () => {
    const f = applyUrl(form({ user: 'typed', ssl: 'disable' }), 'postgresql://ann@h/d?sslmode=require', saved())
    expect(f).toMatchObject({ user: 'ann', ssl: 'require' })
  })

  test('the password is the one in the URL, or empty when the URL has none', () => {
    expect(applyUrl(form({ password: 'typed' }), 'postgres://ann@h/d', null).password).toBe('')
    expect(applyUrl(form({ password: 'typed' }), 'postgres://ann:pw@h/d', null).password).toBe('pw')
  })

  test('a URL with an @ in a parameter keeps the host that is written', () => {
    const f = applyUrl(form(), 'postgres://ann:pw@db.internal/shop?application_name=me@work', null)
    expect(f).toMatchObject({ host: 'db.internal', port: '5432', database: 'shop', user: 'ann' })
  })

  test('a text that is not a valid URL changes only the URL field', () => {
    const f = applyUrl(form({ host: 'keep', user: 'kept' }), 'not a url', null)
    expect(f).toMatchObject({ url: 'not a url', host: 'keep', user: 'kept' })
  })
})

describe('ports', () => {
  // An empty field is the default port; any number is sent, and the server refuses 0.
  test.each<[string, number]>([
    ['', 5432],
    ['0', 0],
    ['5433', 5433],
  ])('a typed port %p is sent as %p', (typed, sent) => {
    expect(toInput(form({ port: typed }), null).port).toBe(sent)
  })

  test.each<[string, number]>([
    ['', 22],
    ['0', 0],
    ['2222', 2222],
  ])('an SSH port %p is sent as %p', (typed, sent) => {
    expect(sshInputOf(form({ ssh: true, sshHost: 'bastion', sshUser: 'ops', sshPort: typed })).port).toBe(sent)
  })
})

describe('effectiveAiAccess', () => {
  test('a read-only connection never gives AI write access', () => {
    expect(effectiveAiAccess(true, 'write')).toBe('read')
    expect(effectiveAiAccess(true, 'read')).toBe('read')
    expect(effectiveAiAccess(true, 'off')).toBe('off')
  })

  test('a connection that is not read-only keeps its AI access', () => {
    expect(effectiveAiAccess(false, 'write')).toBe('write')
    expect(effectiveAiAccess(false, 'read')).toBe('read')
  })

  test('toInput applies the rule', () => {
    expect(toInput(form({ readOnly: true, aiAccess: 'write' })).aiAccess).toBe('read')
    expect(toInput(form({ readOnly: false, aiAccess: 'write' })).aiAccess).toBe('write')
  })
})
