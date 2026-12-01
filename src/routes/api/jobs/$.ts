import { createFileRoute } from '@tanstack/react-router'

// Thin route: the logic lives in src/server/jobs-http.server.ts.
export const Route = createFileRoute('/api/jobs/$')({
  server: {
    handlers: {
      ANY: async ({ request, params }) => {
        const { handleJobsRequest } = await import('@/server/jobs-http.server')
        return handleJobsRequest(request, params._splat ?? '')
      },
    },
  },
})
