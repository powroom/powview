import type { SavedView, SavedViewState } from '@/lib/types'
import { apiGet, apiSend, pathSegment } from './client'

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

export const listSavedViews = (input: SavedViewTarget): Promise<SavedView[]> =>
  apiGet('/api/saved/views', {
    connectionId: input.connectionId,
    database: input.database,
    schema: input.schema,
    table: input.table,
  })

export const listSavedViewsForDatabase = (input: { connectionId: string; database: string }): Promise<SavedView[]> =>
  apiGet('/api/saved/views/for-database', { connectionId: input.connectionId, database: input.database })

export const createSavedView = (input: CreateSavedViewInput): Promise<SavedView> =>
  apiSend('POST', '/api/saved/views', input)

export const updateSavedView = (input: { id: string; patch: SavedViewPatch }): Promise<SavedView> =>
  apiSend('PUT', `/api/saved/views/${pathSegment(input.id)}`, { patch: input.patch })

export const deleteSavedView = (id: string): Promise<{ ok: true }> =>
  apiSend('DELETE', `/api/saved/views/${pathSegment(id)}`)
