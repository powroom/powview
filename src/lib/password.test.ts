import { describe, expect, test } from 'bun:test'
import { MIN_PASSWORD_LENGTH, isShortPassword } from './password'

describe('isShortPassword', () => {
  test('the minimum is the server minimum', () => {
    expect(MIN_PASSWORD_LENGTH).toBe(8)
  })

  test('counts characters, not UTF-16 units', () => {
    expect(isShortPassword('1234567')).toBe(true)
    expect(isShortPassword('12345678')).toBe(false)
    // each emoji is two UTF-16 units but one character
    expect(isShortPassword('😀'.repeat(7))).toBe(true)
    expect(isShortPassword('😀'.repeat(8))).toBe(false)
  })
})
