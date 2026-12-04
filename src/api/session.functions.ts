import type { AuthState } from '@/lib/types'
import { apiGet, apiSend, type FnArgs } from './client'

/**
 * The sign-in state and the two calls that work before sign-in. The server's session gate exempts
 * exactly `/api/session` (GET), `/api/session/login` and `/api/session/setup`; every other route
 * needs a session. Do not add a function here unless it has to work before sign-in.
 */

export const authStateFn = (): Promise<AuthState> => apiGet('/api/session')

export const signInFn = ({ data }: FnArgs<{ username: string; password: string }>): Promise<{ ok: true }> =>
  // A wrong password is a 401 too, so keep the server's message instead of the session sentinel.
  apiSend('POST', '/api/session/login', data, { keepAuthMessage: true })

export const completeSetupFn = ({ data }: FnArgs<{ username: string; password: string }>): Promise<{ ok: true }> =>
  apiSend('POST', '/api/session/setup', data)
