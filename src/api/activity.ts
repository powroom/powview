import type { ActivityRow, AuditEntry } from '@/lib/types'
import { apiGet, apiSend } from './client'

/** The newest entries of the AI access audit log (the signed-in admin's view). */
export const listAudit = (input: { limit: number }): Promise<AuditEntry[]> =>
  apiGet('/api/audit', { limit: input.limit })

export const listActivity = (input: {
  connectionId: string
  database: string
  allDatabases: boolean
}): Promise<ActivityRow[]> =>
  apiGet('/api/activity', {
    connectionId: input.connectionId,
    database: input.database,
    allDatabases: input.allDatabases,
  })

export const signalBackend = (input: {
  connectionId: string
  database: string
  pid: number
  action: 'cancel' | 'terminate'
}): Promise<void> => apiSend('POST', '/api/activity/signal', input)
