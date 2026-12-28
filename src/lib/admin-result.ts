/**
 * What a database or role change shows when it did not go through: the title, the message and the
 * statement that failed. One function builds each of them, so every dialog says the same thing.
 */
import { ApiError } from '@/api/client'
import type { DatabaseAdminResult, PgErrorInfo } from './types'

/** What a failed or partly applied change shows in its alert. */
export interface Failure {
  title: string
  message: string
  /** the statement that failed, or null */
  statement: string | null
}

const NOTHING_CHANGED = 'Nothing was changed.'

/** The error text, with its detail and hint on their own lines. */
export function pgErrorMessage(error: PgErrorInfo | null): string {
  return [error?.message ?? 'The change failed.', error?.detail, error?.hint && `Hint: ${error.hint}`]
    .filter(Boolean)
    .join('\n')
}

/**
 * The alert for a change without a result. When the server refused it, nothing ran. When the answer
 * is missing or a server error, the change may have run all the same.
 */
export function failureOf(error: Error): Failure {
  const refused = error instanceof ApiError && error.status < 500
  return { title: refused ? NOTHING_CHANGED : 'The change may not have run.', message: error.message, statement: null }
}

/**
 * The alert for an answer with `ok: false`. Some statements may have run before the failure, and
 * they stay applied: the title says how many.
 */
export function resultFailure(result: DatabaseAdminResult): Failure {
  return {
    title: result.ran === 0 ? NOTHING_CHANGED : `${result.ran} of ${result.statements.length} changes were applied.`,
    message: pgErrorMessage(result.error),
    statement: result.failedStatement,
  }
}
