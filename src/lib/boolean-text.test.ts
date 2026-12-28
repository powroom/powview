import { describe, expect, test } from 'bun:test'
import { parseBoolean } from './boolean-text'

describe('parseBoolean', () => {
  test('the words PostgreSQL reads, in any case', () => {
    for (const text of ['true', 'yes', 'on', '1', 'TRUE', 'Yes', 'On']) expect(parseBoolean(text)).toBe(true)
    for (const text of ['false', 'no', 'off', '0', 'FALSE', 'No', 'OFF']) expect(parseBoolean(text)).toBe(false)
  })

  test('unique prefixes are accepted', () => {
    for (const text of ['t', 'tr', 'tru', 'y', 'ye', '1']) expect(parseBoolean(text)).toBe(true)
    for (const text of ['f', 'fa', 'fals', 'n', 'no', 'of', 'off']) expect(parseBoolean(text)).toBe(false)
  })

  test('a prefix shared by two words is refused', () => {
    expect(parseBoolean('o')).toBeNull()
    expect(parseBoolean('O')).toBeNull()
  })

  test('white space around the text is ignored, other white space is not', () => {
    expect(parseBoolean('  true\t')).toBe(true)
    expect(parseBoolean('\n f ')).toBe(false)
    expect(parseBoolean('\u00a0true')).toBeNull()
    expect(parseBoolean('t r')).toBeNull()
  })

  test('other text is refused', () => {
    for (const text of ['', '   ', 'maybe', 'truee', 'nope', '2', '-1', 'yes please', 'null']) {
      expect(parseBoolean(text)).toBeNull()
    }
  })
})
