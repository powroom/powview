import type { SslMode } from './types'

/**
 * The parts of a connection URL. A `null` user, password or TLS mode is one that the URL does not
 * give: an empty user or password counts as not given.
 */
interface ParsedUrl {
  host: string
  port: number
  database: string
  user: string | null
  password: string | null
  ssl: SslMode | null
}

/** The scheme of a connection URL, in any case. */
const SCHEME = /^postgres(?:ql)?:\/\//i

/** A parameter name (ASCII letters and `_`) followed by `=`. */
const NAME_EQUALS = /^[A-Za-z_]+=/

/** The port of a connection that gives none, in a URL or in the form. Same as the default in the server's url.rs. */
export const DEFAULT_PORT = 5432

export function looksLikeUrl(value: string): boolean {
  return SCHEME.test(value.trim())
}

/** decodeURIComponent, but text that is not valid percent-encoding is kept as typed. */
function decodeOrKeep(value: string): string {
  try {
    return decodeURIComponent(value)
  } catch {
    return value
  }
}

/** Splits at the first `separator`. Without one, the first part is the whole text and the second is ''. */
function splitOnce(text: string, separator: string): [string, string] {
  const at = text.indexOf(separator)
  return at === -1 ? [text, ''] : [text.slice(0, at), text.slice(at + separator.length)]
}

/** A port written in ASCII digits, from 1 to 65535. `null` for anything else, the empty text and 0 too. */
function parsePort(text: string): number | null {
  if (!/^[0-9]+$/.test(text)) return null
  const port = Number(text)
  return port >= 1 && port <= 65535 ? port : null
}

/**
 * Splits `[ipv6][:port]` or `host[:port]` into the host, without brackets, and the port. `null` for
 * an empty or unclosed bracket, text after the bracket that is not a port, or a port out of range.
 */
function splitHostAndPort(authority: string): { host: string; port: number } | null {
  let host: string
  let portText: string
  if (authority.startsWith('[')) {
    const close = authority.indexOf(']')
    if (close === -1) return null
    host = authority.slice(1, close)
    if (host === '') return null
    const after = authority.slice(close + 1)
    if (after !== '' && !after.startsWith(':')) return null
    portText = after.slice(1)
  } else {
    ;[host, portText] = splitOnce(authority, ':')
  }
  const port = portText === '' ? DEFAULT_PORT : parsePort(portText)
  return port === null ? null : { host, port }
}

/** True when `address` is read as it is written: a valid host and port, a database without `@`, and parameters without `@` unless they start with a name and `=`. */
function readsAsWritten(address: string): boolean {
  const [beforeQuery, query] = splitOnce(address, '?')
  const [authority, database] = splitOnce(beforeQuery, '/')
  return (
    splitHostAndPort(authority) !== null && !database.includes('@') && (!query.includes('@') || NAME_EQUALS.test(query))
  )
}

/** The index of the first `?` that a name and `=` follow, or the length of the text when there is none. */
function parametersStart(rest: string): number {
  for (let at = rest.indexOf('?'); at !== -1; at = rest.indexOf('?', at + 1)) {
    if (NAME_EQUALS.test(rest.slice(at + 1))) return at
  }
  return rest.length
}

/**
 * Splits the text after the scheme into the credentials and the address (`host[:port][/database][?parameters]`).
 * Two readings are tried, in this order, as in `split_credentials` in url.rs:
 * 1. As it is written: the authority ends at the first `/` or `?`, and the last `@` of it ends the
 *    credentials. This reading counts when the host and port are valid, the database holds no `@`,
 *    and the parameters hold no `@` or start with a name and `=`.
 * 2. Otherwise the password holds a `/` or a `?`: the credentials end at the last `@` before the
 *    first `?` that a name and `=` follow, or at the last `@` of the text when no `@` comes before it.
 * The first reading keeps an `@` in a parameter from moving the host. The second keeps a password
 * that holds `/` or `?` whole.
 */
function splitCredentials(rest: string): { credentials: string; address: string } {
  const authorityEnd = rest.search(/[/?]/)
  const authority = authorityEnd === -1 ? rest : rest.slice(0, authorityEnd)
  const at = authority.lastIndexOf('@')
  const asWritten =
    at === -1 ? { credentials: '', address: rest } : { credentials: rest.slice(0, at), address: rest.slice(at + 1) }
  if (readsAsWritten(asWritten.address)) return asWritten

  const limit = parametersStart(rest)
  let end = rest.slice(0, limit).lastIndexOf('@')
  if (end === -1) end = rest.lastIndexOf('@')
  return end === -1
    ? { credentials: '', address: rest }
    : { credentials: rest.slice(0, end), address: rest.slice(end + 1) }
}

/** The `name=value` pairs of `query`, split at each `&` and then at the first `=`, both percent-decoded. A `+` stays a `+`. */
function parametersOf(query: string): [string, string][] {
  return query
    .split('&')
    .filter((pair) => pair !== '')
    .map((pair) => {
      const [name, value] = splitOnce(pair, '=')
      return [decodeOrKeep(name), decodeOrKeep(value)]
    })
}

/** The last non-empty value of `name`, as libpq takes a repeated key word. `null` when there is none. */
function lastParameter(parameters: [string, string][], name: string): string | null {
  const matches = parameters.filter(([key, value]) => key === name && value !== '')
  return matches.length === 0 ? null : matches[matches.length - 1]![1]
}

/** The values of `sslmode`, and the TLS mode each one asks for. */
const SSLMODE_MODES: ReadonlyMap<string, SslMode> = new Map([
  ['disable', 'disable'],
  ['allow', 'require'],
  ['prefer', 'require'],
  ['require', 'require'],
  ['no-verify', 'require'],
  ['verify-ca', 'verify-full'],
  ['verify-full', 'verify-full'],
])

/** The values of `ssl`, and the TLS mode each one asks for. */
const SSL_FLAG_MODES: ReadonlyMap<string, SslMode> = new Map([
  ['true', 'require'],
  ['1', 'require'],
  ['false', 'disable'],
  ['0', 'disable'],
])

/**
 * The TLS mode that the `sslmode` and `ssl` values of a URL give, the same as `tls_mode` in url.rs.
 * `ssl` is `null` in the result when the URL gives no TLS mode. The whole result is `null` when a
 * value is not one of the listed ones. `ssl=true` turns TLS on when `sslmode` is empty or `disable`.
 */
function tlsMode(sslmode: string | null, ssl: string | null): { ssl: SslMode | null } | null {
  let fromSslmode: SslMode | null = null
  if (sslmode !== null) {
    const mode = SSLMODE_MODES.get(sslmode.toLowerCase())
    if (mode === undefined) return null
    fromSslmode = mode
  }
  let fromSsl: SslMode | null = null
  if (ssl !== null) {
    const mode = SSL_FLAG_MODES.get(ssl.toLowerCase())
    if (mode === undefined) return null
    fromSsl = mode
  }
  if (fromSslmode === null && fromSsl === null) return { ssl: null }
  if ((fromSslmode === null || fromSslmode === 'disable') && fromSsl === 'require') return { ssl: 'require' }
  return { ssl: fromSslmode ?? fromSsl }
}

/** `raw` decoded, or `null` when `raw` is empty. */
function given(raw: string): string | null {
  return raw === '' ? null : decodeOrKeep(raw)
}

/**
 * Parses a PostgreSQL connection URL, or returns `null` when the text is not one or one of its parts
 * is not valid. The rules are those of libpq's "Connection URIs", the same as `parse_connection_url`
 * in crates/powview-core/src/connections/url.rs, which runs the same shared cases.
 * A password is pasted as typed, so it can hold # / ? : and @: see `splitCredentials`.
 */
export function parseConnectionUrl(value: string): ParsedUrl | null {
  const trimmed = value.trim()
  const scheme = SCHEME.exec(trimmed)
  if (!scheme) return null
  const { credentials, address } = splitCredentials(trimmed.slice(scheme[0].length))
  const [beforeQuery, query] = splitOnce(address, '?')
  const [authority, pathDatabase] = splitOnce(beforeQuery, '/')
  const authorityPart = splitHostAndPort(authority)
  if (!authorityPart) return null
  const [rawUser, rawPassword] = splitOnce(credentials, ':')
  const parameters = parametersOf(query)

  const portParameter = lastParameter(parameters, 'port')
  let port = authorityPart.port
  if (portParameter !== null) {
    const parsed = parsePort(portParameter)
    if (parsed === null) return null
    port = parsed
  }

  const tls = tlsMode(lastParameter(parameters, 'sslmode'), lastParameter(parameters, 'ssl'))
  if (tls === null) return null

  return {
    host:
      lastParameter(parameters, 'host') ?? (authorityPart.host === '' ? 'localhost' : decodeOrKeep(authorityPart.host)),
    port,
    database: lastParameter(parameters, 'dbname') ?? (pathDatabase === '' ? 'postgres' : decodeOrKeep(pathDatabase)),
    user: lastParameter(parameters, 'user') ?? given(rawUser),
    password: lastParameter(parameters, 'password') ?? given(rawPassword),
    ssl: tls.ssl,
  }
}

export function buildConnectionUrl(c: {
  host: string
  port: number
  database: string
  user: string
  ssl: SslMode
}): string {
  // An IPv6 address goes in brackets; its zone id keeps its % as %25.
  const host = c.host.includes(':') ? `[${c.host.replaceAll('%', '%25')}]` : encodeURIComponent(c.host)
  const ssl = c.ssl === 'disable' ? '' : `?sslmode=${c.ssl}`
  return `postgresql://${encodeURIComponent(c.user)}@${host}:${c.port}/${encodeURIComponent(c.database)}${ssl}`
}
