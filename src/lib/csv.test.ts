import { describe, expect, test } from 'bun:test'
import cases from '../../crates/powview-core/tests/fixtures/csv.json'
import { type CsvDelimiter, detectDelimiter, matchHeaders, parseCsv } from './csv'

describe('shared CSV cases (crates/powview-core/tests/fixtures/csv.json)', () => {
  test.each(cases)('$name', async ({ text, delimiter, records }) => {
    // a file is read like this, which leaves out a byte order mark
    const read = await new Blob([text]).text()
    expect(parseCsv(read, delimiter as CsvDelimiter)).toEqual(records)
  })
})

test('a long file is read in full', () => {
  const row = `1,"a ""quoted"" value",${'x'.repeat(50)}\n`
  expect(parseCsv(row.repeat(50_000), ',')).toHaveLength(50_000)
  expect(parseCsv(`"${'""'.repeat(200_000)}`, ',')).toEqual([['"'.repeat(200_000)]])
})

describe('detectDelimiter', () => {
  test('picks the most frequent candidate on the first line', () => {
    expect(detectDelimiter('a,b,c\n1;2;3')).toBe(',')
    expect(detectDelimiter('a;b;c\n')).toBe(';')
    expect(detectDelimiter('a\tb\tc\td\n')).toBe('\t')
    expect(detectDelimiter('a|b|c')).toBe('|')
  })

  test('ignores candidates inside quotes', () => {
    expect(detectDelimiter('"a,b,c,d";e;f')).toBe(';')
    expect(detectDelimiter('"x;y;z"|"p;q"|r')).toBe('|')
  })

  test('only the first line counts', () => {
    expect(detectDelimiter('a;b\nc,d,e,f,g')).toBe(';')
  })

  test('ties go to the earlier candidate, and no candidate means comma', () => {
    expect(detectDelimiter('a,b;c')).toBe(',')
    expect(detectDelimiter('single column')).toBe(',')
    expect(detectDelimiter('')).toBe(',')
  })
})

describe('matchHeaders', () => {
  test('a column takes the cell with exactly its name, whatever the order of the file', () => {
    expect(matchHeaders(['ab', 'a_b'], ['a_b', 'ab'])).toEqual(
      new Map([
        ['a_b', 1],
        ['ab', 0],
      ]),
    )
    expect(matchHeaders(['a_b', 'ab'], ['a_b', 'ab'])).toEqual(
      new Map([
        ['a_b', 0],
        ['ab', 1],
      ]),
    )
    expect(matchHeaders(['X_1', 'x1'], ['x1', 'x_1'])).toEqual(
      new Map([
        ['x1', 1],
        ['x_1', 0],
      ]),
    )
  })

  test('a column without an exact cell takes the first unused cell that matches loosely', () => {
    expect(matchHeaders(['Order Date', 'Total'], ['order_date', 'total'])).toEqual(
      new Map([
        ['order_date', 0],
        ['total', 1],
      ]),
    )
  })

  test('an exact cell is never taken by a loose match, and each cell is used once', () => {
    // the exact cell "name" wins over the loose cell "Name" that comes first in the file
    expect(matchHeaders(['Name', 'name'], ['name'])).toEqual(new Map([['name', 1]]))
    expect(matchHeaders(['a', 'A'], ['a', 'A'])).toEqual(
      new Map([
        ['a', 0],
        ['A', 1],
      ]),
    )
    expect(matchHeaders(['a-b', 'a_b'], ['a_b', 'a b'])).toEqual(
      new Map([
        ['a_b', 1],
        ['a b', 0],
      ]),
    )
  })

  test('columns without a cell are left out; cells are not trimmed for the match', () => {
    expect(matchHeaders(['x'], ['x', 'y'])).toEqual(new Map([['x', 0]]))
    expect(matchHeaders(['shop '], ['shop'])).toEqual(new Map([['shop', 0]]))
    expect(matchHeaders([], ['x'])).toEqual(new Map())
  })
})
