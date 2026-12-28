/** The words PostgreSQL reads as a boolean, with the value each one stands for. */
const WORDS: readonly [string, boolean][] = [
  ['true', true],
  ['yes', true],
  ['on', true],
  ['1', true],
  ['false', false],
  ['no', false],
  ['off', false],
  ['0', false],
]

/** The white space that PostgreSQL skips around a boolean: the ASCII characters of C's isspace. */
const EDGE_SPACE = /^[ \t\n\r\f\v]+|[ \t\n\r\f\v]+$/g

/**
 * The boolean that PostgreSQL reads from text, or null when it reads none. Case and white space
 * around the text do not matter. A unique prefix of a word is a word too ("t", "tr", "of"), but
 * "o" is not, because it starts both "on" and "off".
 */
export function parseBoolean(text: string): boolean | null {
  const word = text.replace(EDGE_SPACE, '').toLowerCase()
  if (word === '') return null
  const matches = WORDS.filter(([name]) => name.startsWith(word))
  return matches.length === 1 ? matches[0]![1] : null
}
