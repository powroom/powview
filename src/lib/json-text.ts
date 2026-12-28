/**
 * JSON text of a cell, formatted and compared without changing it. The text is
 * kept token by token: numbers keep every digit, keys keep their order and a
 * repeated key stays twice. JSON.parse only checks that the text is valid JSON.
 */

/** A string, a punctuation mark, or any other run up to the next delimiter (a number, true, false, null). */
const TOKEN = /"(?:[^"\\]|\\.)*"|[{}[\],:]|[^\s{}[\],:"]+/g

/** Whether JSON.parse accepts the text. */
export function isJsonText(text: string): boolean {
  try {
    JSON.parse(text)
    return true
  } catch {
    return false
  }
}

function tokens(text: string): string[] {
  return Array.from(text.matchAll(TOKEN), (m) => m[0])
}

/**
 * The text with the layout of `JSON.stringify(value, null, 2)`: two spaces per level,
 * and empty objects and arrays on one line. Every token keeps the form it was written in.
 * Returns null when the text is not valid JSON.
 */
export function formatJson(text: string): string | null {
  if (!isJsonText(text)) return null
  const list = tokens(text)
  let out = ''
  let depth = 0
  const newline = () => `\n${'  '.repeat(depth)}`
  for (let i = 0; i < list.length; i++) {
    const t = list[i]!
    const next = list[i + 1]
    if ((t === '{' && next === '}') || (t === '[' && next === ']')) {
      out += t + next
      i++
    } else if (t === '{' || t === '[') {
      depth++
      out += t + newline()
    } else if (t === '}' || t === ']') {
      depth--
      out += newline() + t
    } else if (t === ',') {
      out += ',' + newline()
    } else if (t === ':') {
      out += ': '
    } else {
      out += t
    }
  }
  return out
}

/**
 * Whether two JSON texts are the same text apart from white space. A number that is
 * written differently ("1.0" and "1") or a key in another place counts as a change.
 * False when either text is not valid JSON.
 */
export function sameJson(a: string, b: string): boolean {
  if (!isJsonText(a) || !isJsonText(b)) return false
  const x = tokens(a)
  const y = tokens(b)
  return x.length === y.length && x.every((t, i) => t === y[i])
}
