import type { AuditEntry } from '@/lib/types'
import type { ActivityRow } from '@/server/activity.server'
import { apiGet, apiSend, type FnArgs } from './client'

/** The newest entries of the AI access audit log (the signed-in admin's view). */
export const listAuditFn = ({ data }: FnArgs<{ limit: number }>): Promise<AuditEntry[]> =>
  apiGet('/api/audit', { limit: data.limit })

export const listActivityFn = ({
  data,
}: FnArgs<{ connectionId: string; database: string; allDatabases: boolean }>): Promise<ActivityRow[]> =>
  apiGet('/api/activity', {
    connectionId: data.connectionId,
    database: data.database,
    allDatabases: data.allDatabases,
  })

export const signalBackendFn = ({
  data,
}: FnArgs<{ connectionId: string; database: string; pid: number; action: 'cancel' | 'terminate' }>): Promise<void> =>
  apiSend('POST', '/api/activity/signal', data)
