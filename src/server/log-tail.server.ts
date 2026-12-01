/**
 * The end of a child process's stderr, shared by the dump and restore runners and kept in memory
 * while a job runs. The text is capped, so a tool that prints without end cannot grow it.
 */

/** lines returned in a job's log */
const LOG_LINES = 60
/** stderr kept in memory; the end is kept */
const STDERR_CAP = 200_000

/** A line psql or pg_restore prints for an error. psql puts "psql:<file>:<line>: " in front of ERROR. */
const ERROR_LINE = /^(?:psql:[^\n]*?:\d+: )?ERROR:|^pg_restore: error:|^psql: error:/

export function isErrorLine(line: string): boolean {
  return ERROR_LINE.test(line)
}

function lastLines(text: string, count: number): string {
  const trimmed = text.replace(/\s+$/, '')
  if (trimmed === '') return ''
  return trimmed.split('\n').slice(-count).join('\n')
}

/**
 * Collects stderr as it streams in: counts error lines, keeps the end of the text for the log and
 * remembers the last line, which tells the UI what the tool is doing. Several streams can be read
 * at once; each keeps its own unfinished last line.
 */
export class StderrTally {
  errors = 0
  lastLine: string | null = null
  private text = ''

  async read(reader: ReadableStreamDefaultReader<Uint8Array>, onLine?: (line: string) => void): Promise<void> {
    const decoder = new TextDecoder('utf-8')
    let partial = ''
    for (;;) {
      const { done, value } = await reader.read()
      if (done) break
      const parts = (partial + decoder.decode(value, { stream: true })).split('\n')
      partial = parts.pop() ?? ''
      this.add(parts, onLine)
    }
    const last = partial + decoder.decode()
    if (last !== '') this.add([last], onLine)
  }

  log(): string {
    return lastLines(this.text, LOG_LINES)
  }

  private add(lines: string[], onLine?: (line: string) => void): void {
    for (const line of lines) {
      if (isErrorLine(line)) this.errors++
      if (line.trim() !== '') this.lastLine = line
      onLine?.(line)
    }
    const block = lines.map((line) => `${line}\n`).join('')
    this.text = (this.text + block).slice(-STDERR_CAP)
  }
}
