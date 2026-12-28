import type { ReactNode } from 'react'

/** A problem under a field or above the buttons. Shows nothing when there is no text. */
export function Problem({ children }: { children: ReactNode }) {
  if (!children) return null
  return <p className="text-destructive-foreground text-xs">{children}</p>
}
