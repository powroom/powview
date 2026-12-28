/**
 * The plan of a database or role change: the statements that the server would run. The server is
 * asked for it with `dryRun` while the person types, so the dialog shows what will really run, and a
 * change that is not possible is refused before anyone presses the button. The hook
 * `usePlannedChange` joins these parts.
 *
 * A plan request never carries a password. A new password is sent as PASSWORD_MASK, which the server
 * masks in its plan the same way, so no secret goes into a query key or the cache.
 */
import { keepPreviousData, queryOptions } from '@tanstack/react-query'
import { ApiError } from '@/api/client'
import type { DatabaseAdminResult, RoleDraft } from './types'

/** The password that stands in for a new one in a plan request. */
export const PASSWORD_MASK = '********'

/** How long the draft must stay as it is before its plan is asked for. */
const PLAN_DELAY_MS = 300

/** The role draft as a plan request sends it: a new password is the mask, and no password stays none. */
export function maskedRoleDraft(draft: RoleDraft): RoleDraft {
  return { ...draft, password: draft.password === null ? null : PASSWORD_MASK }
}

/** One change that the server can plan and run. */
export interface PlannedChange {
  /** why the draft cannot be planned yet, such as a missing name, or null */
  incomplete: string | null
  /** what the plan depends on, for the query key: never a password */
  key: readonly unknown[]
  /** asks the server for the statements (`dryRun`) */
  plan: () => Promise<DatabaseAdminResult>
  /** makes the change */
  run: () => Promise<DatabaseAdminResult>
  /** shows the statements to the person when the connection is a production one, and gives the answer */
  confirm: (sql: string) => Promise<boolean>
}

/** Resolves after `ms`. Rejects at once when the signal is aborted. */
function wait(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(resolve, ms)
    signal.addEventListener(
      'abort',
      () => {
        clearTimeout(timer)
        reject(signal.reason as Error)
      },
      { once: true },
    )
  })
}

/**
 * The query of a plan. A new draft has a new key, and TanStack Query then aborts the query of the old
 * one, so only a draft that stays as it is for PLAN_DELAY_MS reaches the server. The plan before it
 * stays on screen until the next one arrives. No plan is kept once it is off the screen, because the
 * database may have changed since.
 */
export function planQuery({ incomplete, key, plan }: Pick<PlannedChange, 'incomplete' | 'key' | 'plan'>) {
  return queryOptions({
    queryKey: ['plan', ...key],
    queryFn: async ({ signal }) => {
      await wait(PLAN_DELAY_MS, signal)
      return plan()
    },
    enabled: incomplete === null,
    placeholderData: keepPreviousData,
    gcTime: 0,
  })
}

/**
 * Plans the change as the draft is now, asks the person, and makes the change. So a fast click cannot
 * use an old plan, and the statements that the person confirms belong to the draft that runs.
 * Resolves with null when there is nothing to change or the person said no.
 */
export async function runPlanned({ plan, run, confirm }: PlannedChange): Promise<DatabaseAdminResult | null> {
  const { statements } = await plan()
  if (statements.length === 0 || !(await confirm(statementsSql(statements)))) return null
  return run()
}

/** The statements as one script, each one ended with a semicolon. */
function statementsSql(statements: readonly string[]): string {
  return `${statements.join(';\n')};`
}

/** Each line of a text as a SQL comment. */
function commentLines(text: string): string {
  return text
    .split('\n')
    .map((line) => `-- ${line}`)
    .join('\n')
}

/** What the SQL box and the button of a dialog show. */
export interface PlanView {
  /** the SQL box: the statements, or comment lines that say why there are none */
  sql: string
  /** why the change cannot be made now, or null */
  blocked: string | null
}

const NO_CHANGES = 'No changes yet'

/**
 * The view of a plan. A refusal of the server blocks the button. A plan that could not be asked for
 * (no connection, a server error) does not: pressing the button asks again.
 */
export function planView(
  incomplete: string | null,
  plan: { data: DatabaseAdminResult | undefined; error: Error | null; isPlaceholderData: boolean },
): PlanView {
  if (incomplete) return { sql: commentLines(incomplete), blocked: incomplete }
  if (plan.error) {
    const refused = plan.error instanceof ApiError && plan.error.status < 500
    return { sql: commentLines(plan.error.message), blocked: refused ? plan.error.message : null }
  }
  if (!plan.data) return { sql: '-- Checking the statements...', blocked: null }
  if (plan.data.statements.length === 0) {
    // the plan of the draft before this one says nothing about this one
    return { sql: `-- ${NO_CHANGES}`, blocked: plan.isPlaceholderData ? null : NO_CHANGES }
  }
  return { sql: statementsSql(plan.data.statements), blocked: null }
}
