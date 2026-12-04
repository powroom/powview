import type { SavedView, SavedViewState } from '@/lib/types'
import { apiGet, apiSend, pathSegment, type FnArgs } from './client'

export interface SavedViewTarget {
  connectionId: string
  database: string
  schema: string
  table: string
}

export interface CreateSavedViewInput extends SavedViewTarget {
  name: string
  state: SavedViewState
}

export interface SavedViewPatch {
  name?: string
  state?: SavedViewState
}

export const listSavedViewsFn = ({ data }: FnArgs<SavedViewTarget>): Promise<SavedView[]> =>
  apiGet('/api/saved/views', {
    connectionId: data.connectionId,
    database: data.database,
    schema: data.schema,
    table: data.table,
  })

export const listSavedViewsForDatabaseFn = ({
  data,
}: FnArgs<{ connectionId: string; database: string }>): Promise<SavedView[]> =>
  apiGet('/api/saved/views/for-database', { connectionId: data.connectionId, database: data.database })

export const createSavedViewFn = ({ data }: FnArgs<CreateSavedViewInput>): Promise<SavedView> =>
  apiSend('POST', '/api/saved/views', data)

export const updateSavedViewFn = ({ data }: FnArgs<{ id: string; patch: SavedViewPatch }>): Promise<SavedView> =>
  apiSend('PUT', `/api/saved/views/${pathSegment(data.id)}`, { patch: data.patch })

export const deleteSavedViewFn = ({ data }: FnArgs<{ id: string }>): Promise<{ ok: true }> =>
  apiSend('DELETE', `/api/saved/views/${pathSegment(data.id)}`)
