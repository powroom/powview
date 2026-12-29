import type { SavedQuery } from '@/lib/types'
import { apiGet, apiSend, pathSegment } from './client'

export interface CreateSavedQueryInput {
  name: string
  sql: string
  connectionId: string | null
  database: string | null
  check: boolean
}

export interface SavedQueryPatch {
  name?: string
  sql?: string
  connectionId?: string | null
  database?: string | null
  check?: boolean
}

export const listSavedQueries = (input: { connectionId: string }): Promise<SavedQuery[]> =>
  apiGet('/api/saved/queries', { connectionId: input.connectionId })

export const createSavedQuery = (input: CreateSavedQueryInput): Promise<SavedQuery> =>
  apiSend('POST', '/api/saved/queries', input)

export const updateSavedQuery = (input: { id: string; patch: SavedQueryPatch }): Promise<SavedQuery> =>
  apiSend('PUT', `/api/saved/queries/${pathSegment(input.id)}`, { patch: input.patch })

export const deleteSavedQuery = (id: string): Promise<{ ok: true }> =>
  apiSend('DELETE', `/api/saved/queries/${pathSegment(id)}`)
