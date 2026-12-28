import { describe, expect, test } from 'bun:test'
import { editedText } from './edited-text'

describe('editedText', () => {
  test('an unchanged name is kept exactly, spaces included', () => {
    expect(editedText('shop ', 'shop ')).toBe('shop ')
    expect(editedText('  ', '  ')).toBe('  ')
  })

  test('a changed name is trimmed, as every typed name is', () => {
    expect(editedText('shop ', 'shop')).toBe('shop')
    expect(editedText('shop', '  sales ')).toBe('sales')
    expect(editedText('shop', ' ')).toBe('')
  })

  test('applying it again to its own result gives the same name', () => {
    for (const [current, typed] of [
      ['shop ', 'shop'],
      ['shop', 'shop '],
      ['a', ' b '],
      ['  ', '  '],
    ]) {
      const once = editedText(current, typed)
      expect(editedText(current, once)).toBe(once)
    }
  })
})
