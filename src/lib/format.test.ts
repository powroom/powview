import { describe, expect, test } from 'bun:test'
import { formatShortNumber } from './format'

describe('formatShortNumber', () => {
  test.each([
    [1234567, '1.2M'],
    [2000000, '2M'],
    [12345, '12.3K'],
    [12000, '12K'],
    [999, '999'],
    [1.5, '1.5'],
    [0, '0'],
    [-2500, '-2.5K'],
  ])('%p -> %s', (n, text) => {
    expect(formatShortNumber(n)).toBe(text)
  })
})
