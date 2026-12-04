import type { ApiTokenInfo } from '@/lib/types'
import { apiGet, apiSend, pathSegment, type FnArgs } from './client'

// All need a session; the server's session gate refuses them with 401 without one.

export interface CreateTokenInput {
  name: string
  scope?: 'read' | 'write' | 'admin'
  connections?: 'all' | string[]
  expiresInDays?: number | null
}

export const listTokensFn = (): Promise<ApiTokenInfo[]> => apiGet('/api/tokens')

/** The token value is returned once, here. It is never stored, only its SHA-256. */
export const createTokenFn = ({ data }: FnArgs<CreateTokenInput>): Promise<{ token: string; info: ApiTokenInfo }> =>
  apiSend('POST', '/api/tokens', data)

export const revokeTokenFn = ({ data }: FnArgs<{ id: string }>): Promise<{ ok: true }> =>
  apiSend('DELETE', `/api/tokens/${pathSegment(data.id)}`)
