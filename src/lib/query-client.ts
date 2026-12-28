import { MutationCache, QueryCache, QueryClient } from '@tanstack/react-query'
import { ApiError } from '@/api/client'

/**
 * The app's single QueryClient: a 30 s stale time, one retry for a failed call that got no answer
 * or a server error, and a redirect to the sign-in page when any query or mutation reports an
 * expired session.
 */
export function createQueryClient(): QueryClient {
  // Set once the browser is sent to the sign-in page, so a burst of failing calls
  // does not start several redirects.
  let redirecting = false

  const onError = (error: Error) => {
    if (!(error instanceof ApiError) || error.status !== 401 || redirecting) return
    const { pathname, search } = window.location
    if (pathname === '/login' || pathname === '/setup') return
    redirecting = true
    void queryClient.invalidateQueries({ queryKey: ['auth'] })
    window.location.assign(`/login?redirect=${encodeURIComponent(pathname + search)}`)
  }

  const queryClient = new QueryClient({
    queryCache: new QueryCache({ onError }),
    mutationCache: new MutationCache({ onError }),
    defaultOptions: {
      queries: {
        staleTime: 30_000,
        refetchOnWindowFocus: false,
        // The server answered a 4xx with a reason; the same request would get the same answer.
        retry: (count, error) => !(error instanceof ApiError && error.status < 500) && count < 1,
      },
    },
  })
  return queryClient
}
