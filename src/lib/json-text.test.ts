import { describe, expect, test } from 'bun:test'
import { formatJson, sameJson } from './json-text'

describe('formatJson', () => {
  test('plain layout matches JSON.stringify for canonical text', () => {
    const samples = [
      '{"a":[1,2,{"b":null}],"c":"x","d":{"e":true}}',
      '[1,"two",false,null]',
      '"just a string"',
      '42',
      'null',
    ]
    for (const text of samples) {
      expect(formatJson(text)).toBe(JSON.stringify(JSON.parse(text), null, 2))
    }
  })

  test('integers above 2^53 keep every digit', () => {
    expect(formatJson('{"id":12345678901234567890}')).toBe('{\n  "id": 12345678901234567890\n}')
    expect(formatJson('[9007199254740993]')).toBe('[\n  9007199254740993\n]')
  })

  test('numbers keep the form they were written in', () => {
    expect(formatJson('{"a":1.0,"b":1e400,"c":-0.0,"d":1E+2}')).toBe(
      '{\n  "a": 1.0,\n  "b": 1e400,\n  "c": -0.0,\n  "d": 1E+2\n}',
    )
  })

  test('strings keep their escapes, quotes, braces and white space', () => {
    const text = '{"s":"a \\"}\\" { , : \\\\ \\u00e9   x\\n","t":"\\""}'
    expect(formatJson(text)).toBe(`{\n  "s": "a \\"}\\" { , : \\\\ \\u00e9   x\\n",\n  "t": "\\""\n}`)
  })

  test('keys keep their order, including keys that look like integers', () => {
    expect(formatJson('{"2":"b","1":"a"}')).toBe('{\n  "2": "b",\n  "1": "a"\n}')
  })

  test('a key that appears twice is kept twice', () => {
    expect(formatJson('{"k":1,"k":2}')).toBe('{\n  "k": 1,\n  "k": 2\n}')
  })

  test('empty objects and arrays stay on one line', () => {
    expect(formatJson('{"a":{},"b":[],"c":[{},[]]}')).toBe(
      '{\n  "a": {},\n  "b": [],\n  "c": [\n    {},\n    []\n  ]\n}',
    )
    expect(formatJson('{ "a" : { } }')).toBe('{\n  "a": {}\n}')
  })

  test('white space in the input is replaced by the layout', () => {
    expect(formatJson('  [ 1 ,\n\t2 ]  ')).toBe('[\n  1,\n  2\n]')
  })

  test('invalid text gives null', () => {
    expect(formatJson('{"a":}')).toBeNull()
    expect(formatJson('{"a":1')).toBeNull()
    expect(formatJson('')).toBeNull()
    expect(formatJson('1 2')).toBeNull()
  })

  test('the formatted text is the same JSON value', () => {
    const text = '{"a":[1,{"b":"c\\"d"}],"e":{"f":null,"g":[]}}'
    const out = formatJson(text)!
    expect(JSON.parse(out)).toEqual(JSON.parse(text))
  })
})

describe('sameJson', () => {
  test('white space alone is not a change', () => {
    expect(sameJson('{"a":1}', '{\n  "a": 1\n}')).toBe(true)
    expect(sameJson('{"a": [ ]}', '{"a":[]}')).toBe(true)
  })

  test('numbers written differently are a change', () => {
    expect(sameJson('{"a":1.0}', '{"a":1}')).toBe(false)
    expect(sameJson('{"a":1e2}', '{"a":100}')).toBe(false)
  })

  test('big integers that differ in the last digit are a change', () => {
    expect(sameJson('{"id":12345678901234567890}', '{"id":12345678901234567891}')).toBe(false)
    expect(sameJson('{"id":12345678901234567890}', '{"id":12345678901234567890}')).toBe(true)
  })

  test('key order and repeated keys count', () => {
    expect(sameJson('{"a":1,"b":2}', '{"b":2,"a":1}')).toBe(false)
    expect(sameJson('{"k":1,"k":2}', '{"k":1,"k":3}')).toBe(false)
    expect(sameJson('{"k":1,"k":2}', '{"k":1,"k":2}')).toBe(true)
  })

  test('strings are compared as written', () => {
    expect(sameJson('"a\\u0041"', '"aA"')).toBe(false)
    expect(sameJson('"a { b"', '"a { b"')).toBe(true)
  })

  test('invalid text is never the same', () => {
    expect(sameJson('{"a":}', '{"a":}')).toBe(false)
    expect(sameJson('{"a":1}', '{"a":')).toBe(false)
  })
})
