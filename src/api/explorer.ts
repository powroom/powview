import type {
  ApplyChangesResult,
  CompletionSchema,
  CountResult,
  DatabaseAdminResult,
  DatabaseCreateDraft,
  DatabaseCreateOptions,
  DatabaseDraft,
  DatabaseHealth,
  DatabaseInfo,
  DatabaseOverview,
  ExecuteResult,
  ExplainResult,
  ReferenceLookup,
  RelationDetails,
  RelationInfo,
  RoleAdminResult,
  RoleDraft,
  RoleInfo,
  RolePrivileges,
  RolePrivilegesDraft,
  RowChanges,
  RowsRequest,
  RowsResult,
  SchemaInfo,
  SchemaObjects,
  ServerInfo,
} from '@/lib/types'
import { apiGet, apiSend, pathSegment } from './client'

type Target = { connectionId: string; database: string }

export const serverInfo = (input: Target): Promise<ServerInfo> => apiGet('/api/server-info', input)

export const listDatabases = (input: { connectionId: string }): Promise<DatabaseInfo[]> =>
  apiGet('/api/databases', { connectionId: input.connectionId })

/** Every database, including templates and closed ones (the Databases page). template0 is never listed. */
export const listAllDatabases = (input: { connectionId: string }): Promise<DatabaseInfo[]> =>
  apiGet('/api/databases', { connectionId: input.connectionId, scope: 'all' })

/** The role names that can own a database. */
export const listRoles = (input: { connectionId: string }): Promise<string[]> =>
  apiGet('/api/role-names', { connectionId: input.connectionId })

/**
 * Applies the wanted state (`desired`) to a database. The server builds the SQL itself. With
 * `dryRun` it only plans the statements: nothing changes.
 */
export const alterDatabase = (input: {
  connectionId: string
  database: string
  desired: DatabaseDraft
  dryRun: boolean
}): Promise<DatabaseAdminResult> =>
  apiSend('PUT', `/api/databases/${pathSegment(input.database)}`, {
    connectionId: input.connectionId,
    desired: input.desired,
    dryRun: input.dryRun,
  })

/** Drops a database. With `dryRun` it only plans the statements: nothing changes. */
export const dropDatabase = (input: {
  connectionId: string
  database: string
  force: boolean
  dryRun: boolean
}): Promise<DatabaseAdminResult> =>
  apiSend('DELETE', `/api/databases/${pathSegment(input.database)}`, {
    connectionId: input.connectionId,
    force: input.force,
    dryRun: input.dryRun,
  })

/** Every role except the built-in pg_ roles, with its attributes, memberships and sessions (the Roles page). */
export const listRoleDetails = (input: { connectionId: string }): Promise<RoleInfo[]> =>
  apiGet('/api/roles', { connectionId: input.connectionId })

/**
 * Creates a role from the wanted state. The server builds the SQL and hashes the password itself.
 * With `dryRun` it only plans the statements, with the password masked: nothing changes.
 */
export const createRole = (input: {
  connectionId: string
  draft: RoleDraft
  dryRun: boolean
}): Promise<RoleAdminResult> =>
  apiSend('POST', '/api/roles', { connectionId: input.connectionId, draft: input.draft, dryRun: input.dryRun })

/** Applies the wanted state to a role (`draft`). Only what changed runs. `dryRun` only plans it. */
export const alterRole = (input: {
  connectionId: string
  name: string
  draft: RoleDraft
  dryRun: boolean
}): Promise<RoleAdminResult> =>
  apiSend('PUT', `/api/roles/${pathSegment(input.name)}`, {
    connectionId: input.connectionId,
    draft: input.draft,
    dryRun: input.dryRun,
  })

/** Drops a role. `dryRun` only plans the statements. */
export const dropRole = (input: {
  connectionId: string
  name: string
  reassignTo: string | null
  dropOwned: boolean
  dryRun: boolean
}): Promise<RoleAdminResult> =>
  apiSend('DELETE', `/api/roles/${pathSegment(input.name)}`, {
    connectionId: input.connectionId,
    reassignTo: input.reassignTo,
    dropOwned: input.dropOwned,
    dryRun: input.dryRun,
  })

/** The privileges of a role: database switches, and schema levels in the open database. */
export const rolePrivileges = (input: Target & { role: string }): Promise<RolePrivileges> =>
  apiGet(`/api/roles/${pathSegment(input.role)}/privileges`, {
    connectionId: input.connectionId,
    database: input.database,
  })

/** Applies a privilege draft to a role, in one transaction. Only what changed runs. `dryRun` only plans it. */
export const applyRolePrivileges = (
  input: Target & { role: string; draft: RolePrivilegesDraft; dryRun: boolean },
): Promise<DatabaseAdminResult> =>
  apiSend('POST', `/api/roles/${pathSegment(input.role)}/privileges`, {
    connectionId: input.connectionId,
    database: input.database,
    draft: input.draft,
    dryRun: input.dryRun,
  })

/** The choices for the New database dialog, read from the connection's default database. */
export const databaseCreateOptions = (input: { connectionId: string }): Promise<DatabaseCreateOptions> =>
  apiGet('/api/database-create-options', { connectionId: input.connectionId })

/**
 * Creates a database from the wanted options. The server builds the SQL itself. With `dryRun` it
 * only plans the statements: nothing changes.
 */
export const createDatabase = (input: {
  connectionId: string
  draft: DatabaseCreateDraft
  dryRun: boolean
}): Promise<DatabaseAdminResult> =>
  apiSend('POST', '/api/databases', { connectionId: input.connectionId, draft: input.draft, dryRun: input.dryRun })

export const listSchemas = (input: Target): Promise<SchemaInfo[]> => apiGet('/api/explorer/schemas', input)

export const schemaObjects = (input: Target & { schema: string }): Promise<SchemaObjects> =>
  apiGet('/api/explorer/schema-objects', input)

export const allRelations = (input: Target): Promise<RelationInfo[]> => apiGet('/api/explorer/relations', input)

export const relationDetails = (input: Target & { schema: string; table: string }): Promise<RelationDetails> =>
  apiGet('/api/explorer/relation-details', input)

export const relationDdl = (input: Target & { schema: string; table: string }): Promise<string> =>
  apiGet('/api/explorer/relation-ddl', input)

export const objectDefinition = (input: Target & { kind: 'function' | 'type'; oid: number }): Promise<string> =>
  apiGet('/api/explorer/object-definition', input)

// ---------------------------------------------------------------------------
// Data
// ---------------------------------------------------------------------------

export const fetchRows = (input: Target & RowsRequest): Promise<RowsResult> => apiSend('POST', '/api/grid', input)

export const countRows = (
  input: Target & Pick<RowsRequest, 'schema' | 'table' | 'filters' | 'where' | 'search'>,
): Promise<CountResult> => apiSend('POST', '/api/count', input)

export const applyChanges = (input: Target & RowChanges): Promise<ApplyChangesResult> =>
  apiSend('POST', '/api/apply', input)

export const lookupReferences = (
  input: Target & { schema: string; table: string; column: string; search: string; limit?: number },
): Promise<ReferenceLookup> => apiGet('/api/explorer/lookup-references', input)

export const referenceLabels = (
  input: Target & { schema: string; table: string; column: string; values: string[] },
): Promise<ReferenceLookup> => apiSend('POST', '/api/explorer/reference-labels', input)

// ---------------------------------------------------------------------------
// SQL
// ---------------------------------------------------------------------------

export const executeSql = (
  input: Target & { sql: string; maxRows?: number; executionId: string },
): Promise<ExecuteResult> => apiSend('POST', '/api/query', input)

export const explainSql = (
  input: Target & { sql: string; analyze: boolean; executionId: string },
): Promise<ExplainResult> => apiSend('POST', '/api/explain', input)

export const cancelSql = (input: { executionId: string }): Promise<{ cancelled: boolean }> =>
  apiSend('POST', '/api/cancel', input)

export const completionSchema = (input: Target): Promise<CompletionSchema> =>
  apiGet('/api/explorer/completion-schema', input)

export const databaseOverview = (input: Target): Promise<DatabaseOverview> =>
  apiGet(`/api/databases/${pathSegment(input.database)}/overview`, { connectionId: input.connectionId })

export const databaseHealth = (input: Target): Promise<DatabaseHealth> => apiGet('/api/database-health', input)
