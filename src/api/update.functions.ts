import type { UpdateInfo } from '@/lib/version'
import { apiGet } from './client'

/** The newest pow/view release when it is newer than this one (cached on the server). */
export const updateInfoFn = (): Promise<UpdateInfo> => apiGet('/api/update-info')
