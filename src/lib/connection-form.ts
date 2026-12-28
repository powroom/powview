/**
 * The connection dialog's form, and what it sends. The names that the form did not type come from
 * the saved connection or from the pasted URL, and are sent exactly as they are (a database or a
 * role may end in a space). Typed names are trimmed.
 */
import { DEFAULT_PORT, parseConnectionUrl } from './connection-url'
import { editedText } from './edited-text'
import type { AiAccess, ConnectionColor, ConnectionInfo, ConnectionInput, SshAuth, SshInput, SslMode } from './types'

/** The user of a new connection, and of a URL that does not give one. Same as DEFAULT_USER in url.rs. */
export const DEFAULT_USER = 'postgres'

/** The TLS mode of a new connection, and of a URL that does not give one. Same as DEFAULT_SSL in url.rs. */
export const DEFAULT_SSL: SslMode = 'disable'

/** The AI access a connection keeps. A read-only connection never gives AI write access, so `write` becomes `read`. */
export function effectiveAiAccess(readOnly: boolean, aiAccess: AiAccess): AiAccess {
  return readOnly && aiAccess === 'write' ? 'read' : aiAccess
}

export interface FormState {
  url: string
  name: string
  color: ConnectionColor
  host: string
  port: string
  database: string
  user: string
  password: string
  ssl: SslMode
  readOnly: boolean
  production: boolean
  aiAccess: AiAccess
  ssh: boolean
  sshHost: string
  sshPort: string
  sshUser: string
  sshAuth: SshAuth
  sshPassword: string
  sshKey: string
  sshPassphrase: string
  /** the user chose Replace or Remove for a saved key: show the key field */
  sshKeyReset: boolean
  sshClearKey: boolean
}

/**
 * The form with a pasted URL applied. The URL fills host, port and database, and sets the password
 * to its own, or to empty when it has none. A user or TLS mode that the URL does not give comes from
 * the saved connection, or from the defaults of a new one, never from an earlier URL. A text that is
 * not a valid URL only changes the URL field.
 */
export function applyUrl(s: FormState, url: string, saved?: ConnectionInfo | null): FormState {
  const parsed = parseConnectionUrl(url)
  if (!parsed) return { ...s, url }
  return {
    ...s,
    url,
    host: parsed.host,
    port: String(parsed.port),
    database: parsed.database,
    user: parsed.user ?? saved?.user ?? DEFAULT_USER,
    password: parsed.password ?? '',
    ssl: parsed.ssl ?? saved?.ssl ?? DEFAULT_SSL,
  }
}

/**
 * The database and user names to send. A name that the form did not type is the one the saved
 * connection has, or the one in the pasted URL (already decoded, so `shop%20` is "shop "). A URL
 * that does not give a user leaves the user to the saved connection. Such a name is kept as it is;
 * a typed name is trimmed. A name that is empty after this is not sent.
 */
export function namesOf(s: FormState, saved?: ConnectionInfo | null): { database: string; user: string } {
  const parsed = parseConnectionUrl(s.url)
  return {
    database: editedText(parsed?.database ?? saved?.database ?? '', s.database),
    user: editedText(parsed?.user ?? saved?.user ?? '', s.user),
  }
}

/** The SSH object sent to the server. Empty secrets are left out, so the stored ones are kept. */
export function sshInputOf(s: FormState): SshInput {
  const key = s.sshAuth === 'key'
  return {
    host: s.sshHost.trim(),
    port: s.sshPort.trim() === '' ? 22 : Number(s.sshPort),
    user: s.sshUser.trim(),
    auth: s.sshAuth,
    password: !key && s.sshPassword ? s.sshPassword : undefined,
    privateKey: key && s.sshKey.trim() ? s.sshKey : undefined,
    passphrase: key && s.sshPassphrase ? s.sshPassphrase : undefined,
    clearKey: key && s.sshClearKey ? true : undefined,
  }
}

/**
 * The input the server receives. `saved` is the connection being edited, or null for a new one.
 * SSH: on sends the tunnel; off sends null when the saved connection had one (removes it), and
 * leaves the tunnel alone (undefined) otherwise.
 */
export function toInput(s: FormState, saved?: ConnectionInfo | null): ConnectionInput {
  const names = namesOf(s, saved)
  return {
    name: s.name.trim() || `${s.database} @ ${s.host}`,
    color: s.color,
    host: s.host.trim(),
    port: s.port.trim() === '' ? DEFAULT_PORT : Number(s.port),
    database: names.database,
    user: names.user,
    password: s.password || undefined,
    ssl: s.ssl,
    readOnly: s.readOnly,
    production: s.production,
    aiAccess: effectiveAiAccess(s.readOnly, s.aiAccess),
    ssh: s.ssh ? sshInputOf(s) : saved?.ssh ? null : undefined,
  }
}
