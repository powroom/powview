// Wire shapes of the REST API (served by crates/powview-server), shared across the client.

export type SslMode = 'disable' | 'require' | 'verify-full'

export const CONNECTION_COLORS = ['neutral', 'blue', 'emerald', 'amber', 'rose', 'violet', 'cyan', 'orange'] as const
export type ConnectionColor = (typeof CONNECTION_COLORS)[number]

/** How AI agents (MCP, REST tokens) may use a connection. Users are not affected. */
export type AiAccess = 'off' | 'read' | 'write'
export type TokenScope = 'read' | 'write' | 'admin'

export type SshAuth = 'password' | 'key'

/** SSH tunnel (bastion) settings for a connection. Secrets are encrypted at rest, like the DB password. */
interface SshSettings {
  host: string
  port: number
  user: string
  auth: SshAuth
  /** encrypted when stored */
  password?: string
  /** encrypted when stored; PEM or OpenSSH private key text */
  privateKey?: string
  /** encrypted when stored */
  passphrase?: string
  /** SHA256 host key fingerprint, e.g. "SHA256:abc...". Remembered on first use, or pinned in powview.yaml. */
  hostKey?: string
  /** managed only: environment variables and files, read at connect time (never stored) */
  passwordEnv?: string
  privateKeyEnv?: string
  privateKeyFile?: string
  passphraseEnv?: string
}

interface ConnectionConfig {
  id: string
  name: string
  color: ConnectionColor
  host: string
  port: number
  database: string
  user: string
  password?: string
  /** managed only: name of the environment variable that holds the password */
  passwordEnv?: string
  ssl: SslMode
  readOnly: boolean
  /** Production connections show a marker and ask before every change. */
  production: boolean
  aiAccess: AiAccess
  /** SSH tunnel: pow/view connects to this server and reaches host:port from there */
  ssh?: SshSettings
  /** true when the connection comes from powview.yaml (read-only in the UI and API) */
  managed?: boolean
  createdAt: string
  lastUsedAt?: string
}

/** What the client gets about an SSH tunnel: never a secret or the name of an env var or file. */
interface SshInfo {
  host: string
  port: number
  user: string
  auth: SshAuth
  hasPassword: boolean
  hasKey: boolean
  hostKey?: string
}

/** What the client gets: never includes the password, the name of its env var, or SSH secrets. */
export type ConnectionInfo = Omit<ConnectionConfig, 'password' | 'passwordEnv' | 'ssh'> & {
  hasPassword: boolean
  ssh?: SshInfo
}

/** SSH tunnel as sent by the client. Empty secret on update = keep the stored one. */
export interface SshInput {
  host: string
  port: number
  user: string
  auth: SshAuth
  password?: string
  privateKey?: string
  passphrase?: string
  /** explicitly clear the stored private key (and its passphrase) */
  clearKey?: boolean
}

export interface ConnectionInput {
  name: string
  color: ConnectionColor
  host: string
  port: number
  database: string
  user: string
  /** undefined/empty on update = keep the stored password */
  password?: string
  ssl: SslMode
  readOnly: boolean
  aiAccess: AiAccess
  production: boolean
  /** undefined on update = keep the tunnel as it is; null = remove it */
  ssh?: SshInput | null
}

export interface ApiTokenInfo {
  id: string // 8 chars
  name: string
  prefix: string // first 12 chars of the token, e.g. "powview_a1B2"
  scope: TokenScope
  connections: 'all' | string[]
  createdAt: string
  /** null = never expires */
  expiresAt: string | null
  lastUsedAt?: string
}

export interface AuditEntry {
  at: string // ISO time
  source: 'mcp' | 'api'
  actor: string // token name, "local CLI", the admin username, or "local" when the sign-in is off
  tokenId?: string
  connectionId: string
  connectionName: string
  database: string
  access: 'read' | 'write'
  sql: string // truncated to 5000 chars
  ok: boolean
  error?: string
  rowCount?: number | null
  durationMs: number
}

export interface AuthState {
  authEnabled: boolean
  setupRequired: boolean // no admin yet (and auth enabled)
  authenticated: boolean
  username: string | null
}

export interface TestConnectionResult {
  ok: boolean
  latencyMs?: number
  serverVersion?: string
  /** SSH host key seen during the test (shown so the user can check it) */
  hostKey?: string
  error?: string
}

// ---------------------------------------------------------------------------
// Introspection
// ---------------------------------------------------------------------------

export interface ServerInfo {
  version: string
  versionShort: string
  user: string
  database: string
  encoding: string
  timezone: string
  startedAt: string
  databaseSize: number
  isSuperuser: boolean
  /** superuser or CREATEDB: the role may run CREATE DATABASE */
  canCreateDatabase: boolean
  readOnly: boolean
}

/** A database-level setting from ALTER DATABASE ... SET (not tied to a role). */
interface DatabaseSetting {
  name: string
  value: string
}

export interface DatabaseInfo {
  name: string
  size: number | null
  owner: string
  isCurrent: boolean
  encoding: string
  collate: string
  ctype: string
  tablespace: string
  /** null = no limit (PostgreSQL stores -1) */
  connectionLimit: number | null
  allowConnections: boolean
  isTemplate: boolean
  comment: string | null
  /** sessions connected to the database; 0 when none, or when this role cannot see them */
  sessions: number
  /** superuser, or a member of the owning role: may change or drop the database */
  canManage: boolean
  settings: DatabaseSetting[]
}

/** What this server takes for a new database. The New database dialog offers only these. */
export interface CreateSupport {
  /** Locale providers in the order to show them. Before PostgreSQL 15 only `libc`, and then the dialog shows no choice. */
  localeProviders: ('libc' | 'icu' | 'builtin')[]
  /** Builtin locales, empty before PostgreSQL 17 */
  builtinLocales: string[]
  /** whether ICU rules can be given (PostgreSQL 16 or newer) */
  icuRules: boolean
  /** whether a collation version can be given (PostgreSQL 15 or newer) */
  collationVersion: boolean
  /** whether a copy strategy can be given (PostgreSQL 15 or newer) */
  strategy: boolean
  /** whether an explicit OID can be given (PostgreSQL 15 or newer) */
  oid: boolean
}

/** Everything the New database dialog needs about the server. */
export interface DatabaseCreateOptions {
  tablespaces: string[]
  /** server-side encodings PostgreSQL accepts for a database */
  encodings: string[]
  /** libc locales from pg_collation, plus C and POSIX */
  libcLocales: string[]
  /** ICU locales from pg_collation; [] on servers without ICU or before PostgreSQL 15 */
  icuLocales: string[]
  /** what a copy of template1 inherits */
  templateDefaults: { encoding: string; collate: string; ctype: string; localeProvider: string }
  /** the options this server takes */
  supports: CreateSupport
}

/** The wanted state of a new database. Null or the default means "leave the clause out". */
export interface DatabaseCreateDraft {
  name: string
  /** null: the current user (no OWNER clause) */
  owner: string | null
  /** null: template1 (no TEMPLATE clause); 'template0' for a clean database; any other name copies it */
  template: string | null
  encoding: string | null
  localeProvider: 'libc' | 'icu' | 'builtin' | null
  /** LOCALE, which sets both LC_COLLATE and LC_CTYPE for libc */
  locale: string | null
  lcCollate: string | null
  lcCtype: string | null
  icuLocale: string | null
  icuRules: string | null
  builtinLocale: string | null
  collationVersion: string | null
  tablespace: string | null
  strategy: 'wal_log' | 'file_copy' | null
  /** default true: no clause unless false */
  allowConnections: boolean
  /** null: no limit (no clause) */
  connectionLimit: number | null
  /** default false: no clause unless true */
  isTemplate: boolean
  oid: number | null
  comment: string | null
  settings: { name: string; value: string }[]
}

/** The wanted state of an existing database. `settings` is all of them: the server removes the rest. */
export interface DatabaseDraft {
  name: string
  owner: string
  /** null clears the comment */
  comment: string | null
  /** null: no limit */
  connectionLimit: number | null
  allowConnections: boolean
  settings: DatabaseSetting[]
}

/** The outcome of an ALTER or DROP DATABASE run, or of a dry run that plans it. */
export interface DatabaseAdminResult {
  ok: boolean
  /** every statement that was planned, in the order they run */
  statements: string[]
  /** how many statements finished before the end or the error */
  ran: number
  /** the statement that failed, or null */
  failedStatement: string | null
  error: PgErrorInfo | null
}

/** The result of a role change. Same shape as a database change; SQL errors come back here. */
export type RoleAdminResult = DatabaseAdminResult

/** A PostgreSQL role (users and groups) with what the Roles page shows. */
export interface RoleInfo {
  name: string
  canLogin: boolean
  superuser: boolean
  createDb: boolean
  createRole: boolean
  inherit: boolean
  replication: boolean
  bypassRls: boolean
  /** null when unlimited (PostgreSQL stores -1) */
  connectionLimit: number | null
  /**
   * RFC 3339 with the offset of the session's time zone, such as 2030-06-01T00:00:00.000000+00:00.
   * null when the role never expires ('infinity' counts as null)
   */
  validUntil: string | null
  /** roles this role is a member of, sorted */
  memberOf: string[]
  /** roles that are members of this one, sorted */
  members: string[]
  comment: string | null
  /** pg_stat_activity rows for this role */
  sessions: number
  /** role-level settings (ALTER ROLE ... SET), not tied to a database */
  settings: DatabaseSetting[]
  isCurrentUser: boolean
  /** null when the current role may not read pg_authid (not a superuser) */
  hasPassword: boolean | null
}

/** The wanted state of a role. The server builds the SQL from it; the client never sends SQL. */
export interface RoleDraft {
  name: string
  canLogin: boolean
  /** null: leave the password as it is (edit) or set none (create). '' is not allowed. */
  password: string | null
  superuser: boolean
  createDb: boolean
  createRole: boolean
  inherit: boolean
  replication: boolean
  bypassRls: boolean
  /** null: no limit */
  connectionLimit: number | null
  /** A date (2030-12-31) or a date and time with a zone (2030-12-31T23:59:00Z); null: no expiry */
  validUntil: string | null
  memberOf: string[]
  comment: string | null
  settings: DatabaseSetting[]
}

/** What a role may do in one schema: none, read (SELECT only), write (read and change), or custom (anything else). */
export type SchemaAccessLevel = 'none' | 'read' | 'write' | 'custom'

/**
 * The privileges of one role, from explicit grants only (PUBLIC is reported apart). Database
 * switches cover the whole server; schema levels cover the database that is open in the app.
 */
export interface RolePrivileges {
  role: string
  /** superusers bypass every privilege check, so the UI shows a note instead of switches */
  superuser: boolean
  /** the user pow/view connects as: default privileges apply to its new objects */
  currentUser: string
  databases: {
    name: string
    connect: boolean
    create: boolean
    temporary: boolean
    /** PUBLIC can connect to every database by default */
    publicConnect: boolean
    publicTemporary: boolean
  }[]
  schemas: {
    name: string
    level: SchemaAccessLevel
    usage: boolean
    /** tables, partitioned tables, views, materialized views and foreign tables (not partitions) */
    tables: number
    /** how many of those the role may SELECT */
    canRead: number
    /** how many of those the role may INSERT, UPDATE and DELETE (all three) */
    canWrite: number
    /** how many of those the role has at least one of INSERT, UPDATE, DELETE and TRUNCATE on */
    anyWrite: number
    /** default privileges for new tables are exactly read: SELECT, and no INSERT, UPDATE, DELETE or TRUNCATE */
    futureRead: boolean
    /** default privileges for new tables include SELECT, INSERT, UPDATE and DELETE */
    futureWrite: boolean
    /** default privileges for new tables include at least one of INSERT, UPDATE, DELETE and TRUNCATE */
    futureAnyWrite: boolean
    /**
     * the role has a right that read does not keep: CREATE on the schema, REFERENCES, TRIGGER or
     * MAINTAIN on a table, a right to change a partition, a right on a column, USAGE or UPDATE on
     * a sequence, or the same in the default privileges of the user pow/view connects as
     */
    beyondRead: boolean
  }[]
}

/**
 * The wanted privileges of one role. Only the databases and schemas listed are touched: a schema
 * left out keeps its current privileges.
 */
export interface RolePrivilegesDraft {
  databases: { name: string; connect: boolean; create: boolean; temporary: boolean }[]
  /** only the schemas the user changed; `custom` is not a level that can be chosen */
  schemas: { name: string; level: Exclude<SchemaAccessLevel, 'custom'> }[]
}

export interface SchemaInfo {
  name: string
  owner: string
  comment: string | null
  isSystem: boolean
  relationCount: number
}

/** r = table, p = partitioned table, v = view, m = materialized view, f = foreign table */
export type RelationKind = 'r' | 'p' | 'v' | 'm' | 'f'

export interface RelationInfo {
  oid: number
  schema: string
  name: string
  kind: RelationKind
  estimatedRows: number | null
  comment: string | null
  isPartition: boolean
  /** name of the partitioned table this one is a partition of (same schema), or null */
  partitionOf: string | null
}

export interface FunctionInfo {
  oid: number
  schema: string
  name: string
  args: string
  result: string | null
  /** f = function, p = procedure, a = aggregate, w = window */
  kind: 'f' | 'p' | 'a' | 'w'
  language: string
  comment: string | null
}

interface SequenceInfo {
  oid: number
  schema: string
  name: string
}

export interface TypeInfo {
  oid: number
  schema: string
  name: string
  /** e = enum, d = domain, c = composite, r = range */
  kind: 'e' | 'd' | 'c' | 'r'
  labels: string[] | null
  comment: string | null
}

export interface SchemaObjects {
  relations: RelationInfo[]
  functions: FunctionInfo[]
  sequences: SequenceInfo[]
  types: TypeInfo[]
}

/** Simplified type category used to render and edit values. */
export type ValueKind =
  | 'number'
  | 'boolean'
  | 'text'
  | 'json'
  | 'date'
  | 'time'
  | 'timestamp'
  | 'interval'
  | 'uuid'
  | 'binary'
  | 'array'
  | 'network'
  | 'enum'
  | 'other'

export interface ColumnInfo {
  position: number
  name: string
  /** formatted type, e.g. "character varying(255)" */
  type: string
  /** short type name, e.g. "varchar", "int4", "order_status" */
  udtName: string
  typeOid: number
  kind: ValueKind
  nullable: boolean
  defaultValue: string | null
  /** '' | 'a' (always) | 'd' (by default) */
  identity: '' | 'a' | 'd'
  /** '' | 's' (stored) | 'v' (virtual) */
  generated: '' | 's' | 'v'
  comment: string | null
  enumValues: string[] | null
  isPrimaryKey: boolean
  foreignKey: { schema: string; table: string; column: string } | null
  isUnique: boolean
}

/** Whether the database fills the column itself, so no value can be given (GENERATED ALWAYS). */
export const isGenerated = (column: Pick<ColumnInfo, 'identity' | 'generated'>): boolean =>
  column.identity === 'a' || column.generated !== ''

export interface ConstraintInfo {
  name: string
  /** p = primary key, f = foreign key, u = unique, c = check, x = exclusion */
  type: 'p' | 'f' | 'u' | 'c' | 'x' | 't'
  definition: string
  columns: string[]
  refSchema: string | null
  refTable: string | null
  refColumns: string[] | null
}

interface IndexInfo {
  name: string
  definition: string
  isUnique: boolean
  isPrimary: boolean
  method: string
  size: number
  columns: string[]
  predicate: string | null
  scans: number | null
  isConstraint: boolean
}

interface TriggerInfo {
  name: string
  definition: string
  enabled: boolean
}

interface ReferenceInfo {
  name: string
  schema: string
  table: string
  columns: string[]
  refColumns: string[]
}

export interface RelationDetails {
  oid: number
  schema: string
  name: string
  kind: RelationKind
  owner: string
  comment: string | null
  estimatedRows: number | null
  tableBytes: number
  indexBytes: number
  totalBytes: number
  columns: ColumnInfo[]
  primaryKey: string[]
  constraints: ConstraintInfo[]
  indexes: IndexInfo[]
  triggers: TriggerInfo[]
  referencedBy: ReferenceInfo[]
  /** whether rows can be edited and how they are identified */
  editable: boolean
  rowIdentity: 'pk' | 'address' | 'none'
  stats: {
    seqScan: number | null
    idxScan: number | null
    liveTuples: number | null
    deadTuples: number | null
    lastVacuum: string | null
    lastAutovacuum: string | null
    lastAnalyze: string | null
    lastAutoanalyze: string | null
  } | null
}

// ---------------------------------------------------------------------------
// Data browsing / editing
// ---------------------------------------------------------------------------

export type Cell = string | boolean | null

export const FILTER_OPERATORS = [
  'eq',
  'neq',
  'gt',
  'gte',
  'lt',
  'lte',
  'contains',
  'not_contains',
  'starts_with',
  'ends_with',
  'in',
  'is_null',
  'not_null',
] as const
export type FilterOperator = (typeof FILTER_OPERATORS)[number]

export interface Filter {
  column: string
  op: FilterOperator
  value?: string
}

export interface Sort {
  column: string
  direction: 'asc' | 'desc'
}

export interface RowsRequest {
  schema: string
  table: string
  page: number
  pageSize: number
  sort: Sort[]
  filters: Filter[]
  where?: string
  search?: string
}

interface ResultField {
  name: string
  typeOid: number
  typeName: string
  kind: ValueKind
}

export interface RowsResult {
  fields: ResultField[]
  rows: Cell[][]
  /** The key of every row when the table has no primary key, otherwise null. Send it back as `key`. */
  rowKeys: Record<string, string>[] | null
  hasMore: boolean
  durationMs: number
  sql: string
}

export interface CountResult {
  count: number | null
  exact: boolean
}

/** Finds one row: its primary key values, or for a table without one its row address (`tableoid`, `ctid`, `xmin`). */
export type RowKey = Record<string, Cell>

export interface RowChanges {
  schema: string
  table: string
  updates: { key: RowKey; values: Record<string, Cell> }[]
  /** A column that has no value takes its default. */
  inserts: { values: Record<string, Cell> }[]
  deletes: { key: RowKey }[]
}

export interface ApplyChangesResult {
  ok: boolean
  updated: number
  inserted: number
  deleted: number
  error?: PgErrorInfo & {
    /** which staged change failed (index into that list of the request) */
    failed?: { kind: 'delete' | 'update' | 'insert'; index: number }
  }
}

export interface ReferenceOption {
  value: string
  label: string | null
  /** a second readable column (e.g. e-mail) to tell rows with the same label apart */
  detail?: string | null
}

export interface ReferenceLookup {
  /** column shown next to the key, e.g. "name" */
  labelColumn: string | null
  detailColumn?: string | null
  items: ReferenceOption[]
}

// ---------------------------------------------------------------------------
// SQL editor
// ---------------------------------------------------------------------------

export interface PgErrorInfo {
  message: string
  code?: string
  detail?: string
  hint?: string
  /** 0-based offset in the full script, when known */
  position?: number
  where?: string
  severity?: string
  /** column / constraint the error is about, when PostgreSQL reports it */
  column?: string
  constraint?: string
}

export interface StatementResult {
  statement: string
  /** 0-based offsets of the statement in the submitted script */
  from: number
  to: number
  /** PostgreSQL's command tag without its numbers. null when the rows were cut off, because PostgreSQL names a command when it ends */
  command: string | null
  /** Rows the command changed or returned. null when the rows were cut off */
  rowCount: number | null
  fields: ResultField[]
  rows: Cell[][]
  truncated: boolean
  durationMs: number
}

export interface ExecuteResult {
  results: StatementResult[]
  /** statementIndex is null when the error belongs to no statement, for example a failed transaction start */
  error: (PgErrorInfo & { statementIndex: number | null; from: number; to: number }) | null
  notices: { severity: string; message: string }[]
  durationMs: number
  rolledBack: boolean
  cancelled: boolean
}

/** A value from JSON, such as the plan Postgres returns. Typed so API responses can carry it. */
type JsonValue = string | number | boolean | null | JsonValue[] | { [key: string]: JsonValue }

/**
 * Why no plan is shown for a statement, when that is not an error. 'needs-values': Postgres could not plan
 * the $n parameters. 'needs-values-analyze': Explain Analyze needs real values. 'needs-newer-postgres': a
 * plain EXPLAIN needs PostgreSQL 16 or newer for the parameters.
 */
export type ExplainUnavailable = 'needs-values' | 'needs-values-analyze' | 'needs-newer-postgres'

/**
 * The result of an EXPLAIN run. `plan` is the JSON plan (null when Postgres gave none); `results` is always [].
 * `generic` is true when the plan was made with EXPLAIN (GENERIC_PLAN) for a statement with $n parameters.
 * `unavailable` is set (and `error` is null) when the plan cannot be shown for a reason that is not a failure.
 */
export type ExplainResult = ExecuteResult & {
  plan: JsonValue | null
  analyzed: boolean
  generic: boolean
  unavailable: ExplainUnavailable | null
}

/** A SQL query saved on the server. connectionId null = shown for every connection. */
export interface SavedQuery {
  id: string
  name: string
  sql: string
  connectionId: string | null
  database: string | null
  /** A check: a query that should return no rows. AI agents run the checks of a connection. */
  check: boolean
  createdAt: string
  updatedAt: string
}

/** The table view state a saved view keeps: the filters, sort, search and hidden columns of a table. */
export interface SavedViewState {
  sort: Sort[]
  filters: Filter[]
  /** SQL condition, null when there is none */
  where: string | null
  /** search text, null when there is none */
  q: string | null
  hiddenColumns: string[]
}

/** A table view saved under a name. It belongs to one table of one connection and database. */
export interface SavedView {
  id: string
  name: string
  connectionId: string
  database: string
  schema: string
  table: string
  state: SavedViewState
  createdAt: string
  updatedAt: string
}

/** One row of pg_stat_activity, as the running-queries view expects it. */
export interface ActivityRow {
  pid: number
  datname: string | null
  usename: string | null
  applicationName: string | null
  clientAddr: string | null
  state: string | null
  waitEventType: string | null
  waitEvent: string | null
  backendStart: string | null
  xactStart: string | null
  queryStart: string | null
  stateChange: string | null
  query: string
  /** ms since query_start for active sessions, otherwise since state_change */
  durationMs: number | null
  blockedBy: number[]
  /** pow/view's own pool connections */
  isPowview: boolean
}

/** pg_stat_statements summary for the database-health dialog. */
export interface StatementsHealth {
  status: 'ok' | 'not-installed' | 'not-loaded' | 'error'
  /** the Postgres message, when status is 'error' */
  message: string | null
  rows: {
    /** null when the role may not see the text */
    query: string | null
    calls: number
    totalMs: number
    meanMs: number
    rows: number
    /** this statement's share of the total time of all statements in the database (0 to 1) */
    share: number
  }[]
}

/** The database-health dialog payload. */
export interface DatabaseHealth {
  /** When the statistics of the current database were last reset, as an ISO string */
  statsSince: string | null
  statements: StatementsHealth
  unusedIndexes: { schema: string; table: string; index: string; bytes: number }[]
  vacuum: { schema: string; table: string; deadRows: number; liveRows: number; lastVacuum: string | null }[]
  fullReads: {
    schema: string
    table: string
    seqScans: number
    indexScans: number
    rowsRead: number
    liveRows: number
  }[]
}

/** Tables and columns for SQL autocompletion. */
export interface CompletionSchema {
  schemas: string[]
  tables: { schema: string; name: string; columns: string[] }[]
}

/** The database overview card. */
export interface DatabaseOverview {
  counts: { tables: number; views: number; matviews: number; functions: number; schemas: number }
  largest: { schema: string; name: string; kind: RelationKind; bytes: number; rows: number | null }[]
  cacheHitRatio: number | null
  extensions: { name: string; version: string }[]
}
