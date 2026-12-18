import type { ReactNode, SyntheticEvent } from 'react'
import { Badge } from '@/components/ui/badge'
import { Popover, PopoverPopup, PopoverTitle, PopoverTrigger } from '@/components/ui/popover'
import { cn } from '@/lib/utils'

// The popover renders in a portal, but React still bubbles its events to the table row it sits
// in; rows that open a sheet on click or Enter must not see clicks and keys meant for the popover.
const stop = (e: SyntheticEvent) => e.stopPropagation()

/**
 * A list of names in a narrow cell: the first one inline, the rest behind a "+N" button whose
 * popover lists every name. Nothing stays hidden, and the button works with keyboard and touch.
 */
export function OverflowList({
  items,
  noun,
  owner,
  className,
}: {
  items: readonly string[]
  /** plural noun for the popover heading and the button's name, e.g. "groups" */
  noun: string
  /** what the list belongs to, for the button's name, e.g. the role name */
  owner: string
  className?: string
}) {
  const [first, ...rest] = items
  if (first === undefined) return null
  if (rest.length === 0)
    return <span className={cn('block whitespace-normal wrap-break-word leading-snug', className)}>{first}</span>

  return (
    <span className={cn('flex min-w-0 items-center gap-1.5', className)}>
      <span className="min-w-0 truncate">{first}</span>
      <span className="contents" onClick={stop} onKeyDown={stop}>
        <Popover>
          <PopoverTrigger
            aria-label={`Show all ${items.length} ${noun} for ${owner}`}
            render={<Badge render={<button type="button" />} variant="outline" />}
          >
            +{rest.length}
          </PopoverTrigger>
          <PopoverPopup align="start" className="max-w-[min(20rem,calc(100vw-2rem))]">
            <PopoverTitle className="mb-2 font-medium text-muted-foreground text-xs">
              {items.length} {noun}
            </PopoverTitle>
            <ul className="flex max-h-64 flex-col gap-1 overflow-y-auto text-sm">
              {items.map((item, i) => (
                // items can repeat (for example "Removed connection"), so the index keeps keys unique
                <li className="wrap-anywhere" key={`${i}-${item}`}>
                  {item}
                </li>
              ))}
            </ul>
          </PopoverPopup>
        </Popover>
      </span>
    </span>
  )
}

/**
 * Long text in a narrow cell, cut to one line. The line is a button that opens a popover with all
 * of the text, so it can be read with keyboard and touch, not only with a mouse hover.
 */
export function ClippedText({
  text,
  shown = text,
  label,
  className,
  popupClassName,
}: {
  text: string
  /** what the line shows, when it differs from the full text (for example SQL on one line) */
  shown?: ReactNode
  /** heading of the popover, e.g. "Default value" */
  label: string
  className?: string
  popupClassName?: string
}) {
  return (
    <span className="contents" onClick={stop} onKeyDown={stop}>
      <Popover>
        <PopoverTrigger
          render={
            <button
              className={cn(
                'block w-full max-w-full cursor-pointer truncate rounded-sm text-left outline-none focus-visible:ring-2 focus-visible:ring-ring',
                className,
              )}
              type="button"
            />
          }
        >
          {shown}
        </PopoverTrigger>
        <PopoverPopup align="start" className="max-w-[min(32rem,calc(100vw-2rem))]">
          <PopoverTitle className="mb-2 font-medium text-muted-foreground text-xs">{label}</PopoverTitle>
          <p className={cn('max-h-72 overflow-y-auto whitespace-pre-wrap wrap-anywhere text-sm', popupClassName)}>
            {text}
          </p>
        </PopoverPopup>
      </Popover>
    </span>
  )
}
