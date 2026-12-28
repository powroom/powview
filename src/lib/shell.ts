/**
 * Quotes one word for a POSIX shell, so that a command the user copies passes the value as one
 * argument. Plain words stay as they are. Anything else goes in single quotes, where a single quote
 * is written as `'\''` (close the quotes, an escaped quote, open them again).
 */
export function shellWord(value: string): string {
  if (/^[A-Za-z0-9_./:@+-]+$/.test(value)) return value
  return `'${value.replaceAll("'", `'\\''`)}'`
}
