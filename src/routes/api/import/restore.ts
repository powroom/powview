import { createFileRoute } from '@tanstack/react-router'

// Thin route: the logic lives in src/server/jobs-http.server.ts.
export const Route = createFileRoute('/api/import/restore')({
  server: {
    handlers: {
      POST: async ({ request }) => {
        const { handleRestoreUpload } = await import('@/server/jobs-http.server')
        return handleRestoreUpload(request)
      },
    },
  },
})
