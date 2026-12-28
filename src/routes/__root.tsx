import { HeadContent, Outlet, createRootRouteWithContext, Link, redirect } from '@tanstack/react-router'
import { useQuery } from '@tanstack/react-query'
import type { QueryClient } from '@tanstack/react-query'
import { DatabaseZapIcon } from 'lucide-react'
import { AiAccessDialog } from '@/components/app/ai-access-dialog'
import { JobsDialog } from '@/components/app/jobs-dialog'
import { JobsIndicator } from '@/components/app/jobs-indicator'
import { authStateQuery } from '@/lib/queries'
import { AnchoredToastProvider, ToastProvider } from '@/components/ui/toast'
import { TooltipProvider } from '@/components/ui/tooltip'
import { Button } from '@/components/ui/button'
import { Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle } from '@/components/ui/empty'
import { useEffect } from 'react'
import interWoff2 from '@fontsource-variable/inter/files/inter-latin-wght-normal.woff2?url'

interface RouterContext {
  queryClient: QueryClient
}

export const Route = createRootRouteWithContext<RouterContext>()({
  // Runs in the browser on every navigation: first start goes to /setup,
  // signed-out visitors go to /login, and signed-in visitors skip the sign-in pages.
  beforeLoad: async ({ context, location }) => {
    const state = await context.queryClient.fetchQuery(authStateQuery())
    const path = location.pathname
    if (state.setupRequired) {
      if (path !== '/setup') throw redirect({ to: '/setup' })
      return
    }
    if (path === '/setup') throw redirect({ to: state.authenticated ? '/' : '/login' })
    if (state.authEnabled && !state.authenticated) {
      if (path !== '/login') throw redirect({ to: '/login', search: { redirect: location.href } })
      return
    }
    if (state.authenticated && path === '/login') throw redirect({ to: '/' })
  },
  head: () => ({
    // index.html carries the static head (charset, viewport, description, icon, stylesheet);
    // routes set their own titles on top of this default.
    meta: [{ title: 'pow/view' }],
    links: import.meta.env.PROD
      ? [
          // Fetch the UI font as soon as the app renders so text never reflows when it swaps in.
          // (Dev serves fonts lazily from node_modules, where a preload only produces warnings.)
          { rel: 'preload', href: interWoff2, as: 'font', type: 'font/woff2', crossOrigin: 'anonymous' as const },
        ]
      : [],
  }),
  component: RootLayout,
  notFoundComponent: NotFound,
})

function RootLayout() {
  const { data: auth } = useQuery(authStateQuery())
  const aiAvailable = Boolean(auth && (auth.authenticated || !auth.authEnabled))

  useEffect(() => {
    // Warm up the monospace font (grid cells, SQL editor) before the first table renders.
    // Not a <link rel=preload>: that warns on pages that show no monospace text.
    document.fonts.load('1em "Geist Mono Variable"').catch(() => {
      // Without the font, the fallback font shows for a moment: nothing else depends on the load.
    })
  }, [])

  return (
    <>
      <HeadContent />
      <TooltipProvider delay={400}>
        <ToastProvider position="bottom-right">
          <AnchoredToastProvider>
            <div className="isolate relative flex h-svh flex-col">
              <Outlet />
              {aiAvailable && <AiAccessDialog />}
              <JobsIndicator />
              <JobsDialog />
            </div>
          </AnchoredToastProvider>
        </ToastProvider>
      </TooltipProvider>
    </>
  )
}

function NotFound() {
  return (
    <Empty className="h-full">
      <EmptyHeader>
        <EmptyMedia variant="icon">
          <DatabaseZapIcon />
        </EmptyMedia>
        <EmptyTitle>Page not found</EmptyTitle>
        <EmptyDescription>The page you are looking for does not exist.</EmptyDescription>
      </EmptyHeader>
      <EmptyContent>
        <Button render={<Link to="/" />} variant="outline">
          Back to connections
        </Button>
      </EmptyContent>
    </Empty>
  )
}
