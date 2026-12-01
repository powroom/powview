import { createFileRoute } from '@tanstack/react-router'

// Thin route: the logic lives in src/server/jobs-http.server.ts.
export const Route = createFileRoute('/api/export/database')({
  server: {
    handlers: {
      POST: async ({ request }) => {
        const { handleExportJobCreate } = await import('@/server/jobs-http.server')
        return handleExportJobCreate(request)
      },
    },
  },
})
