import type { SavedQuery } from '@/lib/types'
import { apiGet, apiSend, pathSegment, type FnArgs } from './client'

export interface CreateSavedQueryInput {
  name: string
  sql: string
  connectionId: string | null
  database: string | null
}

export interface SavedQueryPatch {
  name?: string
  sql?: string
  connectionId?: string | null
  database?: string | null
}

export const listSavedQueriesFn = ({ data }: FnArgs<{ connectionId: string }>): Promise<SavedQuery[]> =>
  apiGet('/api/saved/queries', { connectionId: data.connectionId })

export const createSavedQueryFn = ({ data }: FnArgs<CreateSavedQueryInput>): Promise<SavedQuery> =>
  apiSend('POST', '/api/saved/queries', data)

export const updateSavedQueryFn = ({ data }: FnArgs<{ id: string; patch: SavedQueryPatch }>): Promise<SavedQuery> =>
  apiSend('PUT', `/api/saved/queries/${pathSegment(data.id)}`, { patch: data.patch })

export const deleteSavedQueryFn = ({ data }: FnArgs<{ id: string }>): Promise<{ ok: true }> =>
  apiSend('DELETE', `/api/saved/queries/${pathSegment(data.id)}`)
