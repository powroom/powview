import type { ReactNode } from 'react'
import { ScrollArea } from '@/components/ui/scroll-area'
import { cn } from '@/lib/utils'

/** The part of an alert dialog between its header and its buttons. It scrolls when it does not fit the window. */
export function AlertPanel({ className, children }: { className?: string; children: ReactNode }) {
  return (
    <ScrollArea overscrollContain scrollFade>
      <div className={cn('flex flex-col gap-4 px-6 pb-4', className)}>{children}</div>
    </ScrollArea>
  )
}
