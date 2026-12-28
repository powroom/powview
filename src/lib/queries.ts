import { keepPreviousData, queryOptions } from '@tanstack/react-query'
import { connectedConnections, getConnection, listConnections } from '@/api/connections'
import { authState } from '@/api/session'
import { listTokens } from '@/api/tokens'
import { updateInfo } from '@/api/update'
import {
  allRelations,
  countRows,
  fetchRows,
  lookupReferences,
  listAllDatabases,
  listDatabases,
  listRoleDetails,
  listRoles,
  listSchemas,
  objectDefinition,
  relationDdl,
  relationDetails,
  schemaObjects,
  serverInfo,
  completionSchema,
  databaseOverview,
  databaseCreateOptions,
  databaseHealth,
  rolePrivileges,
} from '@/api/explorer'
import type { Filter, Sort } from './types'
import { isActiveJob, JOB_POLL_MS } from './jobs'
import { fetchJob, fetchJobs } from '@/api/jobs'

/** prefix for everything that belongs to one database */
const dbKey = (id: string, db: string) => ['c', id, db] as const

export const keys = {
  connections: () => ['connections'] as const,
  connection: (id: string) => ['connections', id] as const,
  /** ids of the open connections; under the connections prefix, so it refreshes with them */
  connected: () => ['connections', '~connected'] as const,
  db: dbKey,
  databases: (id: string) => ['c', id, '~databases'] as const,
  roles: (id: string) => ['c', id, '~roles'] as const,
  /** the privileges of one role in one open database (see rolePrivilegesQuery) */
  rolePrivileges: (id: string, db: string, role: string) => [...dbKey(id, db), 'role-privileges', role] as const,
  relation: (id: string, db: string, schema: string, table: string) => ['c', id, db, 'rel', schema, table] as const,
}

export const connectionsQuery = () =>
  queryOptions({
    queryKey: keys.connections(),
    queryFn: () => listConnections(),
    staleTime: 5_000,
  })

export const connectedConnectionsQuery = () =>
  queryOptions({
    queryKey: keys.connected(),
    queryFn: () => connectedConnections(),
    refetchInterval: 15_000,
    staleTime: 0,
  })

export const connectionQuery = (id: string) =>
  queryOptions({
    queryKey: keys.connection(id),
    queryFn: () => getConnection(id),
  })

/** Sign-in state for the root route guard and the account page. */
export const authStateQuery = () =>
  queryOptions({
    queryKey: ['auth'] as const,
    queryFn: () => authState(),
    staleTime: 30_000,
  })

/** The newest pow/view release. The server caches it, so the browser asks at most once an hour. */
export const updateInfoQuery = () =>
  queryOptions({
    queryKey: ['update-info'] as const,
    queryFn: () => updateInfo(),
    staleTime: 60 * 60 * 1000,
    retry: false,
  })

export const tokensQuery = () =>
  queryOptions({
    queryKey: ['tokens'] as const,
    queryFn: () => listTokens(),
  })

/** Backups and restores. Polls only while one is uploading, queued or running. */
export const jobsQuery = () =>
  queryOptions({
    queryKey: ['jobs'] as const,
    queryFn: fetchJobs,
    staleTime: 0,
    refetchInterval: (query) => (query.state.data?.some((job) => isActiveJob(job.status)) ? JOB_POLL_MS : false),
  })

/** One job, with its log, for the row that is open in the jobs panel. */
export const jobQuery = (id: string | null) =>
  queryOptions({
    queryKey: ['jobs', id] as const,
    queryFn: () => fetchJob(id ?? ''),
    enabled: id !== null,
    // An open log follows a running job; a finished one never changes again.
    refetchInterval: (query) => (query.state.data && isActiveJob(query.state.data.status) ? JOB_POLL_MS : false),
  })

export const databasesQuery = (connectionId: string) =>
  queryOptions({
    queryKey: keys.databases(connectionId),
    queryFn: () => listDatabases({ connectionId }),
  })

/** Every database, templates and closed ones included (the Databases page). */
export const allDatabasesQuery = (connectionId: string) =>
  queryOptions({
    queryKey: [...keys.databases(connectionId), 'all'],
    queryFn: () => listAllDatabases({ connectionId }),
  })

/** What the New database dialog can offer on this server: version, encodings, locales, tablespaces. */
export const databaseCreateOptionsQuery = (connectionId: string) =>
  queryOptions({
    queryKey: [...keys.databases(connectionId), 'create-options'],
    queryFn: () => databaseCreateOptions({ connectionId }),
  })

/** Role names that can own a database. */
export const rolesQuery = (connectionId: string) =>
  queryOptions({
    queryKey: keys.roles(connectionId),
    queryFn: () => listRoles({ connectionId }),
  })

/** Every role with its attributes, memberships and sessions (the Roles page and the role forms). */
export const roleDetailsQuery = (connectionId: string) =>
  queryOptions({
    queryKey: [...keys.roles(connectionId), 'details'],
    queryFn: () => listRoleDetails({ connectionId }),
  })

/** The privileges of one role in the open database: database switches and schema levels. */
export const rolePrivilegesQuery = (connectionId: string, database: string, role: string) =>
  queryOptions({
    queryKey: keys.rolePrivileges(connectionId, database, role),
    queryFn: () => rolePrivileges({ connectionId, database, role }),
  })

export const serverInfoQuery = (connectionId: string, database: string) =>
  queryOptions({
    queryKey: [...keys.db(connectionId, database), 'server'],
    queryFn: () => serverInfo({ connectionId, database }),
  })

export const schemasQuery = (connectionId: string, database: string) =>
  queryOptions({
    queryKey: [...keys.db(connectionId, database), 'schemas'],
    queryFn: () => listSchemas({ connectionId, database }),
  })

export const schemaObjectsQuery = (connectionId: string, database: string, schema: string) =>
  queryOptions({
    queryKey: [...keys.db(connectionId, database), 'objects', schema],
    queryFn: () => schemaObjects({ connectionId, database, schema }),
  })

export const allRelationsQuery = (connectionId: string, database: string) =>
  queryOptions({
    queryKey: [...keys.db(connectionId, database), 'all-relations'],
    queryFn: () => allRelations({ connectionId, database }),
  })

export const completionSchemaQuery = (connectionId: string, database: string) =>
  queryOptions({
    queryKey: [...keys.db(connectionId, database), 'completion'],
    queryFn: () => completionSchema({ connectionId, database }),
    staleTime: 5 * 60_000,
  })

export const relationDetailsQuery = (connectionId: string, database: string, schema: string, table: string) =>
  queryOptions({
    queryKey: [...keys.relation(connectionId, database, schema, table), 'details'],
    queryFn: () => relationDetails({ connectionId, database, schema, table }),
  })

export const relationDdlQuery = (connectionId: string, database: string, schema: string, table: string) =>
  queryOptions({
    queryKey: [...keys.relation(connectionId, database, schema, table), 'ddl'],
    queryFn: () => relationDdl({ connectionId, database, schema, table }),
  })

export const definitionQuery = (connectionId: string, database: string, kind: 'function' | 'type', oid: number) =>
  queryOptions({
    queryKey: [...keys.db(connectionId, database), 'definition', kind, oid],
    queryFn: () => objectDefinition({ connectionId, database, kind, oid }),
  })

interface RowsParams {
  page: number
  pageSize: number
  sort: Sort[]
  filters: Filter[]
  where?: string
  search?: string
}

export const rowsQuery = (connectionId: string, database: string, schema: string, table: string, params: RowsParams) =>
  queryOptions({
    queryKey: [...keys.relation(connectionId, database, schema, table), 'rows', params],
    queryFn: () => fetchRows({ connectionId, database, schema, table, ...params }),
    placeholderData: keepPreviousData,
    // fresh enough: saves and SQL that changes data invalidate this key, and a prefetch from a
    // link hover is not fetched again on mount
    staleTime: 5_000,
    retry: false,
  })

export const countQuery = (
  connectionId: string,
  database: string,
  schema: string,
  table: string,
  params: Pick<RowsParams, 'filters' | 'where' | 'search'>,
) =>
  queryOptions({
    queryKey: [...keys.relation(connectionId, database, schema, table), 'count', params],
    queryFn: () => countRows({ connectionId, database, schema, table, ...params }),
    staleTime: 10_000,
    retry: false,
  })

export const overviewQuery = (connectionId: string, database: string) =>
  queryOptions({
    queryKey: [...keys.db(connectionId, database), 'overview'],
    queryFn: () => databaseOverview({ connectionId, database }),
  })

/** Statistics-based health checks of the database. Refetched at most every 30 seconds. */
export const healthQuery = (connectionId: string, database: string) =>
  queryOptions({
    queryKey: [...keys.db(connectionId, database), 'health'],
    queryFn: () => databaseHealth({ connectionId, database }),
    staleTime: 30_000,
  })

/** Rows of a referenced table matching `search`, for picking a foreign key value. */
export const referenceQuery = (
  connectionId: string,
  database: string,
  fk: { schema: string; table: string; column: string },
  search: string,
) =>
  queryOptions({
    queryKey: [...keys.relation(connectionId, database, fk.schema, fk.table), 'lookup', fk.column, search],
    queryFn: () => lookupReferences({ connectionId, database, ...fk, search, limit: 20 }),
    staleTime: 30_000,
    placeholderData: keepPreviousData,
  })
