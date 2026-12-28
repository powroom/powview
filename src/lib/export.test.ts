import { afterEach, describe, expect, test } from 'bun:test'
import { copyText, rowToJson, toCsv, toJson, toMarkdown, toSqlInserts } from './export'
import type { ExportField } from './export'

const realNavigator = Object.getOwnPropertyDescriptor(globalThis, 'navigator')
const realDocument = Object.getOwnPropertyDescriptor(globalThis, 'document')

function restore(name: 'navigator' | 'document', desc: PropertyDescriptor | undefined) {
  if (desc) Object.defineProperty(globalThis, name, desc)
  else Reflect.deleteProperty(globalThis, name)
}

afterEach(() => {
  restore('navigator', realNavigator)
  restore('document', realDocument)
})

/** A textarea stub that records whether it was removed again. */
function fakeDocument(execCommand: () => boolean) {
  const textarea = { value: '', style: {}, select: () => {}, remove: () => {}, removed: false }
  textarea.remove = () => {
    textarea.removed = true
  }
  Object.defineProperty(globalThis, 'document', {
    configurable: true,
    value: { createElement: () => textarea, body: { appendChild: () => textarea }, execCommand },
  })
  return textarea
}

function fakeClipboard(writeText: () => Promise<void>) {
  Object.defineProperty(globalThis, 'navigator', { configurable: true, value: { clipboard: { writeText } } })
}

describe('copyText', () => {
  test('resolves true when the clipboard accepts the text', async () => {
    fakeClipboard(() => Promise.resolve())
    expect(await copyText('hello')).toBe(true)
  })

  test('falls back to execCommand and reports its result', async () => {
    fakeClipboard(() => Promise.reject(new Error('blocked')))
    const textarea = fakeDocument(() => true)
    expect(await copyText('hello')).toBe(true)
    expect(textarea.removed).toBe(true)
  })

  test('resolves false when execCommand reports failure', async () => {
    fakeClipboard(() => Promise.reject(new Error('blocked')))
    const textarea = fakeDocument(() => false)
    expect(await copyText('hello')).toBe(false)
    expect(textarea.removed).toBe(true)
  })

  test('resolves false when execCommand throws, and still removes the textarea', async () => {
    fakeClipboard(() => Promise.reject(new Error('blocked')))
    const textarea = fakeDocument(() => {
      throw new Error('unsupported')
    })
    expect(await copyText('hello')).toBe(false)
    expect(textarea.removed).toBe(true)
  })
})

describe('the table file formats', () => {
  const fields: ExportField[] = [
    { name: 'id', kind: 'number' },
    { name: 'name', kind: 'text' },
    { name: 'tiny', kind: 'number' },
    { name: 'ok', kind: 'boolean' },
  ]

  test('CSV ends every line with CRLF and quotes what needs it', () => {
    const body = toCsv(fields, [
      ['1', 'a,b', '1e-07', true],
      ['2', null, 'NaN', false],
    ])
    expect(body).toBe('id,name,tiny,ok\r\n1,"a,b",1e-07,true\r\n2,,NaN,false\r\n')
  })

  test('a CSV record of one empty value is quoted, so it is not an empty line', () => {
    const one: ExportField[] = [{ name: 'name', kind: 'text' }]
    expect(toCsv(one, [[''], [null]])).toBe('name\r\n""\r\n""\r\n')
  })

  test('JSON keeps every digit and every name', () => {
    const wide: ExportField[] = [
      { name: 'id', kind: 'number' },
      { name: '__proto__', kind: 'text' },
      { name: 'price', kind: 'number' },
      { name: 'meta', kind: 'json' },
      { name: 'id', kind: 'number' },
      { name: 'id_2', kind: 'number' },
    ]
    const row = ['1', 'kept', '12345678901234.567890', '{"n": 12345678901234567890}', '2', '3']
    expect(toJson(wide, [row])).toBe(
      [
        '[',
        '  {',
        '    "id": 1,',
        '    "__proto__": "kept",',
        '    "price": 12345678901234.567890,',
        '    "meta": {"n": 12345678901234567890},',
        '    "id_3": 2,',
        '    "id_2": 3',
        '  }',
        ']',
        '',
      ].join('\n'),
    )
    expect(rowToJson(wide.slice(0, 2), ['1', 'a "b"\n'])).toBe('{\n  "id": 1,\n  "__proto__": "a \\"b\\"\\n"\n}')
  })

  test('JSON without rows is an empty array', () => {
    expect(toJson(fields, [])).toBe('[]\n')
  })

  test('JSON writes numbers with an exponent as numbers, and NaN as text', () => {
    const body = JSON.parse(
      toJson(fields, [
        ['1', 'x', '1e-07', true],
        ['9007199254740993', 'y', 'NaN', null],
      ]),
    ) as Record<string, unknown>[]
    expect(body[0]).toEqual({ id: 1, name: 'x', tiny: 1e-7, ok: true })
    // Above 2^53 the number would lose digits, so the text stays.
    expect(body[1]).toEqual({ id: '9007199254740993', name: 'y', tiny: 'NaN', ok: null })
  })

  test('SQL writes numbers with an exponent bare, and quotes NaN and money text', () => {
    const money: ExportField[] = [
      { name: 'tiny', kind: 'number' },
      { name: 'nan', kind: 'number' },
      { name: 'price', kind: 'text' },
    ]
    expect(toSqlInserts('t', money, [['1e-07', 'NaN', '$1.00']])).toBe(
      "INSERT INTO t (tiny, nan, price) VALUES (1e-07, 'NaN', '$1.00');\n",
    )
  })

  test('Markdown keeps pipes and backslashes in their cell', () => {
    const one: ExportField[] = [{ name: 'a|b', kind: 'text' }]
    expect(toMarkdown(one, [['x|y'], ['x\\|y'], ['C:\\new'], [null]])).toBe(
      ['| a\\|b |', '| --- |', '| x\\|y |', '| x\\\\\\|y |', '| C:\\\\new |', '| NULL |', ''].join('\n'),
    )
  })
})
