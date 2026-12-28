import { cellToText } from './format'
import { isJsonText } from './json-text'
import { displayIdent, quoteLiteral } from './sql'
import type { Cell, ValueKind } from './types'

export interface ExportField {
  name: string
  kind: ValueKind
}

/** The key of each column in a JSON row. A name that comes back a second time gets a number: `id`, `id_2`. */
function jsonKeys(fields: ExportField[]): string[] {
  const taken = new Set(fields.map((f) => f.name))
  const used = new Set<string>()
  return fields.map(({ name }) => {
    let key = name
    for (let n = 2; used.has(key); n++) if (!taken.has(`${name}_${n}`)) key = `${name}_${n}`
    used.add(key)
    return key
  })
}

function csvEscape(value: string): string {
  return /[",\n\r]/.test(value) ? `"${value.replace(/"/g, '""')}"` : value
}

/** One CSV record. A record of one empty value is quoted, or it would read as an empty line. */
function csvRecord(values: string[]): string {
  if (values.length === 1 && values[0] === '') return '""'
  return values.map(csvEscape).join(',')
}

/** The CSV file of a table: a header line and one line per row, each ended by CRLF. */
export function toCsv(fields: ExportField[], rows: Cell[][]): string {
  const lines = [csvRecord(fields.map((f) => f.name))]
  for (const row of rows) lines.push(csvRecord(row.map((v) => cellToText(v))))
  return lines.map((line) => `${line}\r\n`).join('')
}

export function toTsv(fields: ExportField[] | null, rows: Cell[][]): string {
  const clean = (v: Cell) => cellToText(v).replace(/[\t\n\r]+/g, ' ')
  const lines = fields ? [fields.map((f) => f.name).join('\t')] : []
  for (const row of rows) lines.push(row.map(clean).join('\t'))
  return lines.join('\n')
}

/** The text of a number as PostgreSQL writes it, with an optional exponent (`1e-07`). */
const NUMBER_TEXT = /^-?\d+(\.\d+)?(e[+-]?\d+)?$/i

/** A number whose integer part a double holds exactly. A larger one is written as text. */
function isSafeNumber(text: string): boolean {
  return NUMBER_TEXT.test(text) && Number.isSafeInteger(Math.trunc(Number(text)))
}

/** A cell as JSON. Numbers and JSON values are the text that PostgreSQL sent, so they keep every digit. */
function jsonCell(value: Cell, kind: ValueKind): string {
  if (
    typeof value === 'string' &&
    ((kind === 'number' && isSafeNumber(value)) || (kind === 'json' && isJsonText(value)))
  )
    return value
  return JSON.stringify(value)
}

function jsonObject(keys: string[], fields: ExportField[], row: Cell[], indent: string): string {
  if (keys.length === 0) return '{}'
  const members = keys.map(
    (key, i) => `${indent}  ${JSON.stringify(key)}: ${jsonCell(row[i] ?? null, fields[i]!.kind)}`,
  )
  return `{\n${members.join(',\n')}\n${indent}}`
}

/** One row as a JSON object. */
export function rowToJson(fields: ExportField[], row: Cell[]): string {
  return jsonObject(jsonKeys(fields), fields, row, '')
}

/** The JSON file of a table: an array of objects, one per row. */
export function toJson(fields: ExportField[], rows: Cell[][]): string {
  if (rows.length === 0) return '[]\n'
  const keys = jsonKeys(fields)
  return `[\n${rows.map((row) => `  ${jsonObject(keys, fields, row, '  ')}`).join(',\n')}\n]\n`
}

function sqlValue(value: Cell, kind: ValueKind): string {
  if (value === null) return 'NULL'
  if (typeof value === 'boolean') return value ? 'TRUE' : 'FALSE'
  if (kind === 'number' && NUMBER_TEXT.test(value)) return value
  return quoteLiteral(value)
}

/** The SQL file of a table: one INSERT per row. */
export function toSqlInserts(table: string, fields: ExportField[], rows: Cell[][]): string {
  if (rows.length === 0) return `-- no rows\n`
  const cols = fields.map((f) => displayIdent(f.name)).join(', ')
  return (
    rows
      .map(
        (r) => `INSERT INTO ${table} (${cols}) VALUES (${r.map((v, i) => sqlValue(v, fields[i]!.kind)).join(', ')});`,
      )
      .join('\n') + '\n'
  )
}

/** A GitHub table. A backslash is escaped too: without that, one in front of a `|` would undo its escape. */
export function toMarkdown(fields: ExportField[], rows: Cell[][]): string {
  const esc = (s: string) => s.replace(/[\\|]/g, '\\$&').replace(/\n/g, ' ')
  const head = `| ${fields.map((f) => esc(f.name)).join(' | ')} |`
  const sep = `| ${fields.map(() => '---').join(' | ')} |`
  const body = rows.map((r) => `| ${r.map((v) => (v === null ? 'NULL' : esc(cellToText(v)))).join(' | ')} |`)
  return [head, sep, ...body].join('\n') + '\n'
}

function downloadFile(filename: string, content: string, mime: string) {
  const blob = new Blob([content], { type: `${mime};charset=utf-8` })
  const url = URL.createObjectURL(blob)
  const a = document.createElement('a')
  a.href = url
  a.download = filename
  document.body.appendChild(a)
  a.click()
  a.remove()
  // Some browsers start the download only after the click has returned, so the URL is released a moment later.
  setTimeout(() => URL.revokeObjectURL(url), 1000)
}

/** Copies text. Resolves to false when the browser blocked both ways of copying. */
export async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text)
    return true
  } catch {
    return copyWithTextarea(text)
  }
}

function copyWithTextarea(text: string): boolean {
  const ta = document.createElement('textarea')
  ta.value = text
  ta.style.position = 'fixed'
  ta.style.opacity = '0'
  document.body.appendChild(ta)
  try {
    ta.select()
    return document.execCommand('copy')
  } catch {
    return false
  } finally {
    ta.remove()
  }
}

export type ExportFormat = 'csv' | 'json' | 'sql' | 'md'

export function exportRows(
  format: ExportFormat,
  baseName: string,
  table: string,
  fields: ExportField[],
  rows: Cell[][],
) {
  const stamp = new Date().toISOString().slice(0, 19).replace(/[:T]/g, '-')
  const name = `${baseName}-${stamp}`
  switch (format) {
    case 'csv':
      return downloadFile(`${name}.csv`, toCsv(fields, rows), 'text/csv')
    case 'json':
      return downloadFile(`${name}.json`, toJson(fields, rows), 'application/json')
    case 'sql':
      return downloadFile(`${name}.sql`, toSqlInserts(table, fields, rows), 'application/sql')
    case 'md':
      return downloadFile(`${name}.md`, toMarkdown(fields, rows), 'text/markdown')
  }
}
