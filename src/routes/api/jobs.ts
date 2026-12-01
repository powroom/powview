import { createFileRoute } from '@tanstack/react-router'

// Thin route: the logic lives in src/server/jobs-http.server.ts.
export const Route = createFileRoute('/api/jobs')({
  server: {
    handlers: {
      GET: async ({ request }) => {
        const { handleJobsRequest } = await import('@/server/jobs-http.server')
        return handleJobsRequest(request, '')
      },
    },
  },
})
