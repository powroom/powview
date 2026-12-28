import { apiSend } from './client'

// Both need a session; the server's session gate refuses them with 401 without one.

export const signOut = (): Promise<{ ok: true }> => apiSend('POST', '/api/session/logout')

export const changePassword = (input: { current: string; next: string }): Promise<{ ok: true }> =>
  apiSend('POST', '/api/session/password', input)
