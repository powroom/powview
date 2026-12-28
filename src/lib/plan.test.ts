import { describe, expect, test } from 'bun:test'
import { QueryClient, QueryObserver } from '@tanstack/react-query'
import { ApiError } from '@/api/client'
import { maskedRoleDraft, PASSWORD_MASK, planQuery, planView, runPlanned } from './plan'
import type { DatabaseAdminResult, RoleDraft } from './types'

function result(statements: string[]): DatabaseAdminResult {
  return { ok: true, statements, ran: 0, failedStatement: null, error: null }
}

const role: RoleDraft = {
  name: 'app',
  canLogin: true,
  password: 'correct horse',
  superuser: false,
  createDb: false,
  createRole: false,
  inherit: true,
  replication: false,
  bypassRls: false,
  connectionLimit: null,
  validUntil: null,
  memberOf: [],
  comment: null,
  settings: [],
}

describe('plan view', () => {
  const plan = { data: undefined, error: null, isPlaceholderData: false }

  test('an incomplete draft shows its reason and blocks the button', () => {
    expect(planView('Enter a name', plan)).toEqual({ sql: '-- Enter a name', blocked: 'Enter a name' })
  })

  test('a refusal shows its message line by line and blocks the button', () => {
    const error = new ApiError(400, 'bad_request', 'First problem.\nSecond problem.')
    expect(planView(null, { ...plan, error })).toEqual({
      sql: '-- First problem.\n-- Second problem.',
      blocked: 'First problem.\nSecond problem.',
    })
  })

  test('a plan that could not be asked for leaves the button on, so the person can try again', () => {
    for (const error of [new TypeError('Failed to fetch'), new ApiError(503, 'server_stopping', 'Failed to fetch')]) {
      expect(planView(null, { ...plan, error })).toEqual({ sql: '-- Failed to fetch', blocked: null })
    }
  })

  test('a plan that has not arrived yet says so', () => {
    expect(planView(null, plan)).toEqual({ sql: '-- Checking the statements...', blocked: null })
  })

  test('a plan without statements blocks the button, but not the button of the next draft', () => {
    expect(planView(null, { ...plan, data: result([]) })).toEqual({
      sql: '-- No changes yet',
      blocked: 'No changes yet',
    })
    expect(planView(null, { ...plan, data: result([]), isPlaceholderData: true }).blocked).toBeNull()
  })

  test('a plan shows each statement with its semicolon', () => {
    expect(planView(null, { ...plan, data: result(['ALTER ROLE app', 'COMMENT ON ROLE app']) })).toEqual({
      sql: 'ALTER ROLE app;\nCOMMENT ON ROLE app;',
      blocked: null,
    })
  })
})

describe('password mask', () => {
  test('a new password is sent as the mask and never as the password', () => {
    const masked = maskedRoleDraft(role)
    expect(masked.password).toBe(PASSWORD_MASK)
    expect(JSON.stringify(masked)).not.toContain('correct horse')
  })

  test('no password stays no password, so the plan does not change it', () => {
    expect(maskedRoleDraft({ ...role, password: null }).password).toBeNull()
  })
})

describe('plan query', () => {
  /** What an observer of the plan shows, and the drafts that reached the server. */
  function watch(first: string) {
    const client = new QueryClient()
    const asked: string[] = []
    const options = (draft: string) =>
      planQuery({
        incomplete: draft === '' ? 'Enter a name' : null,
        key: [draft],
        plan: async () => {
          asked.push(draft)
          return result([draft])
        },
      })
    const observer = new QueryObserver(client, options(first))
    const stop = observer.subscribe(() => {})
    return { asked, observer, stop, type: (draft: string) => observer.setOptions(options(draft)) }
  }
  /** Waits until the observer has the plan of its draft, or none is on its way. */
  const settled = (observer: ReturnType<typeof watch>['observer']) =>
    new Promise<void>((resolve) => {
      const check = () => {
        if (observer.getCurrentResult().isFetching) return
        stop()
        resolve()
      }
      const stop = observer.subscribe(check)
      check()
    })

  test('only a draft that stays as it is reaches the server', async () => {
    const { asked, observer, stop, type } = watch('a')
    type('ab')
    type('abc')
    expect(asked).toEqual([])
    await settled(observer)
    expect(asked).toEqual(['abc'])
    expect(observer.getCurrentResult().data?.statements).toEqual(['abc'])
    stop()
  })

  test('the plan before stays on screen until the next one arrives', async () => {
    const { observer, stop, type } = watch('a')
    await settled(observer)
    type('ab')
    expect(observer.getCurrentResult()).toMatchObject({ data: { statements: ['a'] }, isPlaceholderData: true })
    await settled(observer)
    expect(observer.getCurrentResult()).toMatchObject({ data: { statements: ['ab'] }, isPlaceholderData: false })
    stop()
  })

  test('a draft that is not complete is not asked for, and a plan is asked for again when it returns', async () => {
    const { asked, observer, stop, type } = watch('a')
    await settled(observer)
    type('')
    await settled(observer)
    type('a')
    await settled(observer)
    expect(asked).toEqual(['a', 'a'])
    stop()
  })
})

describe('running a change', () => {
  const change = (planned: string[], yes: boolean) => {
    const steps: string[] = []
    const run = runPlanned({
      incomplete: null,
      key: [],
      plan: async () => {
        steps.push('plan')
        return result(planned)
      },
      confirm: async (sql) => {
        steps.push(sql)
        return yes
      },
      run: async () => {
        steps.push('run')
        return result(planned)
      },
    })
    return { run, steps }
  }

  test('the person confirms the statements of a new plan, and then the change runs', async () => {
    const { run, steps } = change(['A', 'B'], true)
    expect((await run)?.ok).toBe(true)
    expect(steps).toEqual(['plan', 'A;\nB;', 'run'])
  })

  test('nothing runs when the person says no', async () => {
    const { run, steps } = change(['A'], false)
    expect(await run).toBeNull()
    expect(steps).toEqual(['plan', 'A;'])
  })

  test('nobody is asked when there is nothing to change', async () => {
    const { run, steps } = change([], true)
    expect(await run).toBeNull()
    expect(steps).toEqual(['plan'])
  })
})
