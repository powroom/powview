import { Link, useRouter } from '@tanstack/react-router'
import type { ErrorComponentProps } from '@tanstack/react-router'
import { TriangleAlertIcon } from 'lucide-react'
import { Button } from '@/components/ui/button'
import { Empty, EmptyContent, EmptyDescription, EmptyHeader, EmptyMedia, EmptyTitle } from '@/components/ui/empty'

/** Shown in place of a page that failed, for example when its address names a deleted connection. */
export function PageError({ error }: ErrorComponentProps) {
  const router = useRouter()
  return (
    <Empty className="h-svh max-h-full">
      <EmptyHeader>
        <EmptyMedia variant="icon">
          <TriangleAlertIcon />
        </EmptyMedia>
        <EmptyTitle>Could not open this page</EmptyTitle>
        <EmptyDescription className="whitespace-pre-line break-words">{(error as Error).message}</EmptyDescription>
      </EmptyHeader>
      <EmptyContent className="flex-row justify-center">
        <Button render={<Link to="/" />} variant="ghost">
          All connections
        </Button>
        {/* Loads the page again and takes this message away. */}
        <Button onClick={() => void router.invalidate()}>Try again</Button>
      </EmptyContent>
    </Empty>
  )
}
