import type { DatabaseDraft } from '@/lib/ddl'
import type { getCompletionSchema, getDatabaseOverview } from '@/server/introspect.server'
import type { DatabaseHealth } from '@/server/health.server'
import type {
  ApplyChangesResult,
  CountResult,
  DatabaseAdminResult,
  DatabaseCreateDraft,
  DatabaseCreateOptions,
  DatabaseInfo,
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
  RowsRequest,
  RowsResult,
  RowChanges,
  SchemaInfo,
  SchemaObjects,
  ServerInfo,
} from '@/lib/types'
import { apiGet, apiSend, pathSegment, type FnArgs } from './client'

type Target = { connectionId: string; database: string }

export const serverInfoFn = ({ data }: FnArgs<Target>): Promise<ServerInfo> =>
  apiGet('/api/databases/server-info', data)

export const listDatabasesFn = ({ data }: FnArgs<{ connectionId: string }>): Promise<DatabaseInfo[]> =>
  apiGet('/api/databases', { connectionId: data.connectionId })

/** Every database, including templates and closed ones (the Databases page). template0 is never listed. */
export const listAllDatabasesFn = ({ data }: FnArgs<{ connectionId: string }>): Promise<DatabaseInfo[]> =>
  apiGet('/api/databases/all', { connectionId: data.connectionId })

/** The role names that can own a database. */
export const listRolesFn = ({ data }: FnArgs<{ connectionId: string }>): Promise<string[]> =>
  apiGet('/api/roles/names', { connectionId: data.connectionId })

/** Applies the wanted state (`desired`) to a database. The server builds the SQL itself. */
export const alterDatabaseFn = ({
  data,
}: FnArgs<{ connectionId: string; database: string; desired: DatabaseDraft }>): Promise<DatabaseAdminResult> =>
  apiSend('PUT', `/api/databases/${pathSegment(data.database)}`, {
    connectionId: data.connectionId,
    desired: data.desired,
  })

export const dropDatabaseFn = ({
  data,
}: FnArgs<{ connectionId: string; database: string; force: boolean }>): Promise<DatabaseAdminResult> =>
  apiSend('DELETE', `/api/databases/${pathSegment(data.database)}`, {
    connectionId: data.connectionId,
    force: data.force,
  })

/** Every role except the built-in pg_ roles, with its attributes, memberships and sessions (the Roles page). */
export const listRoleDetailsFn = ({ data }: FnArgs<{ connectionId: string }>): Promise<RoleInfo[]> =>
  apiGet('/api/roles', { connectionId: data.connectionId })

/** Creates a role from the wanted state. The server builds the SQL and hashes the password itself. */
export const createRoleFn = ({ data }: FnArgs<{ connectionId: string; draft: RoleDraft }>): Promise<RoleAdminResult> =>
  apiSend('POST', '/api/roles', { connectionId: data.connectionId, draft: data.draft })

/** Applies the wanted state to a role (`draft`). Only what changed runs. */
export const alterRoleFn = ({
  data,
}: FnArgs<{ connectionId: string; name: string; draft: RoleDraft }>): Promise<RoleAdminResult> =>
  apiSend('PUT', `/api/roles/${pathSegment(data.name)}`, { connectionId: data.connectionId, draft: data.draft })

export const dropRoleFn = ({
  data,
}: FnArgs<{
  connectionId: string
  name: string
  reassignTo: string | null
  dropOwned: boolean
}>): Promise<RoleAdminResult> =>
  apiSend('DELETE', `/api/roles/${pathSegment(data.name)}`, {
    connectionId: data.connectionId,
    reassignTo: data.reassignTo,
    dropOwned: data.dropOwned,
  })

/** The privileges of a role: database switches, and schema levels in the open database. */
export const rolePrivilegesFn = ({ data }: FnArgs<Target & { role: string }>): Promise<RolePrivileges> =>
  apiGet(`/api/roles/${pathSegment(data.role)}/privileges`, {
    connectionId: data.connectionId,
    database: data.database,
  })

/** Applies a privilege draft to a role, in one transaction. Only what changed runs. */
export const applyRolePrivilegesFn = ({
  data,
}: FnArgs<Target & { role: string; draft: RolePrivilegesDraft }>): Promise<DatabaseAdminResult> =>
  apiSend('POST', `/api/roles/${pathSegment(data.role)}/privileges`, {
    connectionId: data.connectionId,
    database: data.database,
    draft: data.draft,
  })

/** The choices for the New database dialog, read from the connection's default database. */
export const databaseCreateOptionsFn = ({ data }: FnArgs<{ connectionId: string }>): Promise<DatabaseCreateOptions> =>
  apiGet('/api/databases/create-options', { connectionId: data.connectionId })

/** Creates a database from the wanted options. The server builds the SQL itself. */
export const createDatabaseFn = ({
  data,
}: FnArgs<{ connectionId: string; draft: DatabaseCreateDraft }>): Promise<DatabaseAdminResult> =>
  apiSend('POST', '/api/databases', { connectionId: data.connectionId, draft: data.draft })

export const listSchemasFn = ({ data }: FnArgs<Target>): Promise<SchemaInfo[]> => apiGet('/api/explorer/schemas', data)

export const schemaObjectsFn = ({ data }: FnArgs<Target & { schema: string }>): Promise<SchemaObjects> =>
  apiGet('/api/explorer/schema-objects', data)

export const allRelationsFn = ({ data }: FnArgs<Target>): Promise<RelationInfo[]> =>
  apiGet('/api/explorer/relations', data)

export const relationDetailsFn = ({
  data,
}: FnArgs<Target & { schema: string; table: string }>): Promise<RelationDetails> =>
  apiGet('/api/explorer/relation-details', data)

export const relationDdlFn = ({ data }: FnArgs<Target & { schema: string; table: string }>): Promise<string> =>
  apiGet('/api/explorer/relation-ddl', data)

export const objectDefinitionFn = ({
  data,
}: FnArgs<Target & { kind: 'function' | 'type'; oid: number }>): Promise<string> =>
  apiGet('/api/explorer/object-definition', data)

// ---------------------------------------------------------------------------
// Data
// ---------------------------------------------------------------------------

export const fetchRowsFn = ({ data }: FnArgs<Target & RowsRequest>): Promise<RowsResult> =>
  apiSend('POST', '/api/grid', data)

export const countRowsFn = ({
  data,
}: FnArgs<Target & Pick<RowsRequest, 'schema' | 'table' | 'filters' | 'where' | 'search'>>): Promise<CountResult> =>
  apiSend('POST', '/api/count', data)

export const applyChangesFn = ({ data }: FnArgs<Target & RowChanges>): Promise<ApplyChangesResult> =>
  apiSend('POST', '/api/apply', data)

export const lookupReferencesFn = ({
  data,
}: FnArgs<
  Target & { schema: string; table: string; column: string; search: string; limit?: number }
>): Promise<ReferenceLookup> => apiGet('/api/explorer/lookup-references', data)

export const referenceLabelsFn = ({
  data,
}: FnArgs<Target & { schema: string; table: string; column: string; values: string[] }>): Promise<ReferenceLookup> =>
  apiSend('POST', '/api/explorer/reference-labels', data)

// ---------------------------------------------------------------------------
// SQL
// ---------------------------------------------------------------------------

export const executeSqlFn = ({
  data,
}: FnArgs<Target & { sql: string; maxRows?: number; executionId: string }>): Promise<ExecuteResult> =>
  apiSend('POST', '/api/query', data)

export const explainSqlFn = ({
  data,
}: FnArgs<Target & { sql: string; analyze: boolean; executionId: string }>): Promise<ExplainResult> =>
  apiSend('POST', '/api/explain', data)

export const cancelSqlFn = ({ data }: FnArgs<{ executionId: string }>): Promise<{ cancelled: boolean }> =>
  apiSend('POST', '/api/cancel', data)

export const completionSchemaFn = ({ data }: FnArgs<Target>): ReturnType<typeof getCompletionSchema> =>
  apiGet('/api/explorer/completion-schema', data)

export const databaseOverviewFn = ({ data }: FnArgs<Target>): ReturnType<typeof getDatabaseOverview> =>
  apiGet(`/api/databases/${pathSegment(data.database)}/overview`, { connectionId: data.connectionId })

export const databaseHealthFn = ({ data }: FnArgs<Target>): Promise<DatabaseHealth> =>
  apiGet('/api/database-health', data)
