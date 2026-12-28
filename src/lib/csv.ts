// The start of a CSV file, for the import preview. The server reads the whole file
// (crates/powview-core/src/transfer/csv_reader.rs), and both read the cases in
// crates/powview-core/tests/fixtures/csv.json the same way.

const CSV_DELIMITERS = [',', ';', '\t', '|'] as const

export type CsvDelimiter = (typeof CSV_DELIMITERS)[number]

/**
 * The records of a CSV text. A quote opens a quoted value only at its start; there, two quotes are
 * one quote, and delimiters and line breaks are text. Empty lines are skipped.
 */
export function parseCsv(text: string, delimiter: CsvDelimiter): string[][] {
  // a quoted part, plain text, and what ends the value: a delimiter, a line break or the end
  const value = new RegExp(
    `(?:"([^"]*(?:""[^"]*)*)(?:"|$))?([^${delimiter}\\r\\n]*)([${delimiter}]|\\r\\n?|\\n|$)`,
    'y',
  )
  const records: string[][] = []
  let record: string[] = []
  for (;;) {
    const [all, quoted = '', plain = '', end = ''] = value.exec(text)!
    record.push(quoted.replaceAll('""', '"') + plain)
    if (end !== delimiter) {
      const isEmptyLine = record.length === 1 && all === end
      if (!isEmptyLine) records.push(record)
      record = []
    }
    if (end === '') return records
  }
}

/**
 * The delimiter used by the first line: the candidate that occurs most often outside
 * quotes. Ties go to the earlier candidate (comma first). Falls back to a comma.
 */
export function detectDelimiter(sample: string): CsvDelimiter {
  const counts = new Map<string, number>(CSV_DELIMITERS.map((d) => [d, 0]))
  let inQuotes = false
  for (let i = 0; i < sample.length; i++) {
    const ch = sample[i]!
    if (ch === '"') {
      inQuotes = !inQuotes
      continue
    }
    if (inQuotes) continue
    if (ch === '\n' || ch === '\r') break
    const count = counts.get(ch)
    if (count !== undefined) counts.set(ch, count + 1)
  }
  let best: CsvDelimiter = ','
  let bestCount = 0
  for (const d of CSV_DELIMITERS) {
    const count = counts.get(d) ?? 0
    if (count > bestCount) {
      best = d
      bestCount = count
    }
  }
  return best
}

/** A column name or a header cell with case, underscores, dashes and spaces left out. */
function looseName(text: string): string {
  return text.toLowerCase().replace(/[_\-\s]/g, '')
}

/**
 * The header cell that holds each column's data: the index of the cell, by column name. Two passes:
 * first every column takes the cell with exactly its name, then each column still open takes the
 * first unused cell that is equal once case, underscores, dashes and spaces are left out. So `ab`
 * and `a_b` match their own cells in either order. A column with no matching cell is not in the map.
 */
export function matchHeaders(headers: readonly string[], columns: readonly string[]): Map<string, number> {
  const matched = new Map<string, number>()
  const used = new Set<number>()
  const take = (column: string, index: number) => {
    matched.set(column, index)
    used.add(index)
  }
  for (const column of columns) {
    const index = headers.findIndex((h, i) => !used.has(i) && h === column)
    if (index >= 0) take(column, index)
  }
  for (const column of columns) {
    const key = looseName(column)
    if (matched.has(column) || !key) continue
    const index = headers.findIndex((h, i) => !used.has(i) && looseName(h) === key)
    if (index >= 0) take(column, index)
  }
  return matched
}
