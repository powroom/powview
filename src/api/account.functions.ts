import { apiSend, type FnArgs } from './client'

// Both need a session; the server's session gate refuses them with 401 without one.

export const signOutFn = (): Promise<{ ok: true }> => apiSend('POST', '/api/session/logout')

export const changePasswordFn = ({ data }: FnArgs<{ current: string; next: string }>): Promise<{ ok: true }> =>
  apiSend('POST', '/api/session/password', data)
