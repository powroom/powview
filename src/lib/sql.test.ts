import { describe, expect, test } from 'bun:test'
import cases from '../../crates/powview-core/tests/fixtures/sql-statements.json'
import reservedWords from '../../crates/powview-core/tests/fixtures/reserved-words.json'
import {
  displayIdent,
  displayQualified,
  firstKeyword,
  quoteIdent,
  quoteLiteral,
  RESERVED_WORDS,
  splitStatements,
  sqlTokens,
  statementAt,
  type Token,
} from './sql'

describe('quoteIdent', () => {
  test.each([
    ['plain', '"plain"'],
    ['Mixed Case', '"Mixed Case"'],
    ['a"b', '"a""b"'],
    ['""', '""""""'],
  ])('%s', (name, quoted) => {
    expect(quoteIdent(name)).toBe(quoted)
  })
})

describe('quoteLiteral', () => {
  test.each([
    ['plain', "'plain'"],
    ["it's", "'it''s'"],
    ['a\\b', "E'a\\\\b'"],
    ["x\\y'z", "E'x\\\\y''z'"],
  ])('%s', (value, literal) => {
    expect(quoteLiteral(value)).toBe(literal)
  })
})

describe('displayIdent', () => {
  test.each([
    ['users', 'users'],
    ['_tmp1', '_tmp1'],
    ['Users', '"Users"'],
    ['select', '"select"'],
    ['user', '"user"'],
    ['my table', '"my table"'],
    ['1st', '"1st"'],
    ['a"b', '"a""b"'],
  ])('%s', (name, shown) => {
    expect(displayIdent(name)).toBe(shown)
  })

  test.each([
    ['public', 'users', 'users'],
    ['app', 'users', 'app.users'],
    ['public', 'Users', '"Users"'],
    ['app', 'Order', 'app."Order"'],
  ])('displayQualified(%s, %s)', (schema, name, shown) => {
    expect(displayQualified(schema, name)).toBe(shown)
  })

  test('quotes every word of the reserved-word fixture and no other', () => {
    for (const word of reservedWords) expect(displayIdent(word)).toBe(`"${word}"`)
    expect(displayIdent('selection')).toBe('selection')
  })
})

describe('RESERVED_WORDS (crates/powview-core/tests/fixtures/reserved-words.json)', () => {
  test('is the list of the fixture', () => {
    expect([...RESERVED_WORDS]).toEqual(reservedWords)
  })
})

interface SharedCase {
  name: string
  sql: string
  statements: { text: string; from: number; to: number; command: string | null }[]
}

// The same cases run on the server (crates/powview-core/src/query/sql.rs), so both lexers agree.
describe('shared SQL cases (crates/powview-core/tests/fixtures/sql-statements.json)', () => {
  for (const shared of cases as SharedCase[]) {
    test(shared.name, () => {
      const actual = splitStatements(shared.sql).map((s) => ({
        text: s.text,
        from: s.from,
        to: s.to,
        command: firstKeyword(s.text),
      }))
      expect(actual).toEqual(shared.statements)
    })
  }
})

function kinds(sql: string): Token[] {
  return [...sqlTokens(sql)]
}

describe('sqlTokens', () => {
  test('a parameter takes its digits only, the rest is a word', () => {
    expect(kinds('$12a').map((t) => t.kind)).toEqual(['parameter', 'word'])
  })

  test('a $ inside a word never starts a dollar quote', () => {
    expect(kinds('a$$b').map((t) => t.kind)).toEqual(['word'])
  })

  test('an unclosed string runs to the end of the script', () => {
    expect(kinds("select 'abc; x")).toEqual([
      { kind: 'word', from: 0, to: 6 },
      { kind: 'unclosed', from: 7, to: 14 },
    ])
  })

  test('an unclosed block comment is one unclosed token', () => {
    expect(kinds('select /* x')).toEqual([
      { kind: 'word', from: 0, to: 6 },
      { kind: 'unclosed', from: 7, to: 11 },
    ])
  })

  test('a non-ASCII space after the first token is a word character', () => {
    expect(kinds('select\u00a01')).toEqual([{ kind: 'word', from: 0, to: 8 }])
  })

  test('a non-ASCII space before the first token is skipped', () => {
    expect(kinds('\u00a0select')).toEqual([{ kind: 'word', from: 1, to: 7 }])
  })

  test('parentheses are tokens of their own', () => {
    expect(kinds('()').map((t) => t.kind)).toEqual(['open', 'close'])
  })

  test('only a semicolon that ends its statement is a semicolon token', () => {
    expect(kinds('a; (;) ;b').map((t) => t.kind)).toEqual([
      'word',
      'semicolon',
      'open',
      'other',
      'close',
      'semicolon',
      'word',
    ])
  })
})

describe('firstKeyword', () => {
  test.each([
    ['select 1', 'select'],
    ['  -- note\n /* more */ (Insert into t)', 'insert'],
    ['((values (1)))', 'values'],
    ['1 + 1', null],
    ["'x'", null],
    ['', null],
  ])('%s', (sql, keyword) => {
    expect(firstKeyword(sql)).toBe(keyword)
  })
})

describe('statementAt', () => {
  const sql = 'select 1; select 2'
  const first = { text: 'select 1', from: 0, to: 8 }
  const second = { text: 'select 2', from: 10, to: 18 }

  test.each([
    ['start of the first statement', 0, first],
    ['inside the first statement', 3, first],
    ['on its semicolon', 8, first],
    ['just after its semicolon', 9, first],
    ['start of the second statement', 10, second],
    ['inside the second statement', 14, second],
    ['end of the script', 18, second],
  ])('cursor at %s (%i)', (_label, cursor, expected) => {
    expect(statementAt(sql, cursor)).toEqual(expected)
  })

  test('a cursor in the gap after a semicolon returns the statement before it', () => {
    expect(statementAt('select 1;   select 2', 11)).toEqual({ text: 'select 1', from: 0, to: 8 })
  })

  test('a cursor before the first statement returns the first statement', () => {
    expect(statementAt('  select 1; select 2', 0)).toEqual({ text: 'select 1', from: 2, to: 10 })
  })

  test('empty or blank text has no statement', () => {
    expect(statementAt('', 0)).toBeNull()
    expect(statementAt('   ', 1)).toBeNull()
  })
})
