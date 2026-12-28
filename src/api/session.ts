import type { AuthState } from '@/lib/types'
import { apiGet, apiSend } from './client'

/**
 * The sign-in state and the two calls that work before sign-in. The server's session gate exempts
 * exactly `/api/session` (GET), `/api/session/login` and `/api/session/setup`; every other route
 * needs a session. Do not add a function here unless it has to work before sign-in.
 */

export const authState = (): Promise<AuthState> => apiGet('/api/session')

/** A wrong password is a 401 too; its message is shown on the sign-in page. */
export const signIn = (input: { username: string; password: string }): Promise<{ ok: true }> =>
  apiSend('POST', '/api/session/login', input)

export const completeSetup = (input: { username: string; password: string }): Promise<{ ok: true }> =>
  apiSend('POST', '/api/session/setup', input)
