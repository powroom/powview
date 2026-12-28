import { describe, expect, test } from 'bun:test'
import { ApiError } from '@/api/client'
import { failureOf, pgErrorMessage, resultFailure } from './admin-result'
import type { DatabaseAdminResult } from './types'

const failed: DatabaseAdminResult = {
  ok: false,
  statements: ['CREATE ROLE app', 'GRANT app TO owner', 'COMMENT ON ROLE app'],
  ran: 0,
  failedStatement: 'CREATE ROLE app',
  error: { message: 'role "app" already exists', detail: 'It is taken.', hint: 'Pick another name.' },
}

describe('pgErrorMessage', () => {
  test('joins the message, the detail and the hint on their own lines', () => {
    expect(pgErrorMessage(failed.error)).toBe('role "app" already exists\nIt is taken.\nHint: Pick another name.')
  })

  test('says the change failed when the server gave no error', () => {
    expect(pgErrorMessage(null)).toBe('The change failed.')
  })
})

describe('failureOf', () => {
  test('a refusal changed nothing', () => {
    expect(failureOf(new ApiError(400, 'bad_request', 'The name is already used.'))).toEqual({
      title: 'Nothing was changed.',
      message: 'The name is already used.',
      statement: null,
    })
  })

  test('without an answer, or with a server error, nobody knows whether the change ran', () => {
    for (const error of [new TypeError('Failed to fetch'), new ApiError(500, 'internal', 'Something went wrong.')]) {
      expect(failureOf(error)).toEqual({
        title: 'The change may not have run.',
        message: error.message,
        statement: null,
      })
    }
  })
})

describe('resultFailure', () => {
  test('nothing ran: the title says nothing was changed and names the failed statement', () => {
    expect(resultFailure(failed)).toEqual({
      title: 'Nothing was changed.',
      message: pgErrorMessage(failed.error),
      statement: 'CREATE ROLE app',
    })
  })

  test('some statements ran: the title counts them', () => {
    const partly = { ...failed, ran: 2, failedStatement: 'COMMENT ON ROLE app' }
    expect(resultFailure(partly).title).toBe('2 of 3 changes were applied.')
    expect(resultFailure(partly).statement).toBe('COMMENT ON ROLE app')
  })
})
