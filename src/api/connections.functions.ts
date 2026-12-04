import type { ConnectionInfo, TestConnectionResult } from '@/lib/types'
import type { ConnectionInput } from './validators'
import { apiGet, apiSend, pathSegment, type FnArgs } from './client'

export const listConnectionsFn = (): Promise<ConnectionInfo[]> => apiGet('/api/connections')

export const getConnectionFn = ({ data }: FnArgs<{ id: string }>): Promise<ConnectionInfo> =>
  apiGet(`/api/connections/${pathSegment(data.id)}`)

export const createConnectionFn = ({ data }: FnArgs<ConnectionInput>): Promise<ConnectionInfo> =>
  apiSend('POST', '/api/connections', data)

export const updateConnectionFn = ({ data }: FnArgs<{ id: string; input: ConnectionInput }>): Promise<ConnectionInfo> =>
  apiSend('PUT', `/api/connections/${pathSegment(data.id)}`, data.input)

export const deleteConnectionFn = ({ data }: FnArgs<{ id: string }>): Promise<{ ok: true }> =>
  apiSend('DELETE', `/api/connections/${pathSegment(data.id)}`)

/** Ids of the connections that are open now (a database connection or an SSH session). */
export const connectedConnectionsFn = (): Promise<string[]> => apiGet('/api/connections/connected')

/** Closes the database connections and the SSH session of a connection now. It connects again when opened. */
export const disconnectConnectionFn = ({ data }: FnArgs<{ id: string }>): Promise<{ ok: true }> =>
  apiSend('POST', `/api/connections/${pathSegment(data.id)}/disconnect`)

export const touchConnectionFn = ({ data }: FnArgs<{ id: string }>): Promise<{ ok: true }> =>
  apiSend('POST', `/api/connections/${pathSegment(data.id)}/touch`)

/** Test either a saved connection (id) merged with new input, or fresh input. Tunnels first when SSH is set. */
export const testConnectionFn = ({
  data,
}: FnArgs<{ id?: string; input: ConnectionInput }>): Promise<TestConnectionResult> =>
  apiSend('POST', '/api/connections/test', data)
