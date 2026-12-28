import type { ConnectionInfo, ConnectionInput, TestConnectionResult } from '@/lib/types'
import { apiGet, apiSend, pathSegment } from './client'

export const listConnections = (): Promise<ConnectionInfo[]> => apiGet('/api/connections')

export const getConnection = (id: string): Promise<ConnectionInfo> => apiGet(`/api/connections/${pathSegment(id)}`)

export const createConnection = (input: ConnectionInput): Promise<ConnectionInfo> =>
  apiSend('POST', '/api/connections', input)

export const updateConnection = (input: { id: string; input: ConnectionInput }): Promise<ConnectionInfo> =>
  apiSend('PUT', `/api/connections/${pathSegment(input.id)}`, input.input)

export const deleteConnection = (id: string): Promise<{ ok: true }> =>
  apiSend('DELETE', `/api/connections/${pathSegment(id)}`)

/** Ids of the connections that are open now (a database connection or an SSH session). */
export const connectedConnections = (): Promise<string[]> => apiGet('/api/connections/connected')

/** Closes the database connections and the SSH session of a connection now. It connects again when opened. */
export const disconnectConnection = (id: string): Promise<{ ok: true }> =>
  apiSend('POST', `/api/connections/${pathSegment(id)}/disconnect`)

export const touchConnection = (id: string): Promise<{ ok: true }> =>
  apiSend('POST', `/api/connections/${pathSegment(id)}/touch`)

/** Test either a saved connection (id) merged with new input, or fresh input. Tunnels first when SSH is set. */
export const testConnection = (input: { id?: string; input: ConnectionInput }): Promise<TestConnectionResult> =>
  apiSend('POST', '/api/connections/test', input)
