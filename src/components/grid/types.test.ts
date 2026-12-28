import { describe, expect, test } from 'bun:test'
import { toCell } from './types'

describe('toCell', () => {
  test('a value is kept as it is', () => {
    expect(toCell('text')).toBe('text')
    expect(toCell('')).toBe('')
    expect(toCell(false)).toBe(false)
    expect(toCell(null)).toBeNull()
  })

  test('a cell that is not set, and the DEFAULT marker, are NULL', () => {
    expect(toCell(undefined)).toBeNull()
    expect(toCell({ default: true })).toBeNull()
  })
})
