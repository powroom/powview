import { QueryClientProvider } from '@tanstack/react-query'
import { RouterProvider } from '@tanstack/react-router'
import { createRoot } from 'react-dom/client'
import { getContext } from './integrations/tanstack-query/root-provider'
import { getRouter } from './router'

const context = getContext()
const router = getRouter(context)

const container = document.getElementById('root')
if (!container) throw new Error('index.html has no #root element.')

createRoot(container).render(
  <QueryClientProvider client={context.queryClient}>
    <RouterProvider router={router} />
  </QueryClientProvider>,
)
