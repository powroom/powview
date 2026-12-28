// SQL helpers for the client. The rules match the Rust code in crates/powview-core/src/query, and
// the tests of both sides share their cases in crates/powview-core/tests/fixtures.

/** Always-quoted identifier, safe to embed in SQL. */
export function quoteIdent(name: string): string {
  return `"${name.replace(/"/g, '""')}"`
}

/** Quoted "schema"."name" */
export function qualifiedName(schema: string, name: string): string {
  return `${quoteIdent(schema)}.${quoteIdent(name)}`
}

/**
 * PostgreSQL's reserved words. The server has the same list. The tests of both compare it with
 * `crates/powview-core/tests/fixtures/reserved-words.json`.
 */
export const RESERVED_WORDS: ReadonlySet<string> = new Set(
  `all analyse analyze and any array as asc asymmetric authorization binary both case cast check collate collation column concurrently constraint create cross current_catalog current_date current_role current_schema current_time current_timestamp current_user default deferrable desc distinct do else end except false fetch for foreign freeze from full grant group having ilike in initially inner intersect into is isnull join lateral leading left like limit localtime localtimestamp natural not notnull null offset on only or order outer overlaps placing primary references returning right select session_user similar some symmetric system_user table tablesample then to trailing true union unique user using variadic verbose when where window with`.split(
    ' ',
  ),
)

/** Identifier for display/generated SQL: only quoted when needed. */
export function displayIdent(name: string): string {
  if (/^[a-z_][a-z0-9_$]*$/.test(name) && !RESERVED_WORDS.has(name)) return name
  return quoteIdent(name)
}

export function displayQualified(schema: string, name: string): string {
  return schema === 'public' ? displayIdent(name) : `${displayIdent(schema)}.${displayIdent(name)}`
}

/** SQL string literal (for previews / generated scripts, never for execution of user input). */
export function quoteLiteral(value: string): string {
  if (value.includes('\\')) {
    return `E'${value.replace(/\\/g, '\\\\').replace(/'/g, "''")}'`
  }
  return `'${value.replace(/'/g, "''")}'`
}

export interface StatementRange {
  /** statement text (without the trailing semicolon) */
  text: string
  from: number
  to: number
}

/**
 * The kinds of token. See `sqlTokens`. A `;` that ends its statement is `semicolon`; a `;` inside
 * parentheses or a routine body is `other`.
 */
type TokenKind = 'word' | 'name' | 'string' | 'parameter' | 'open' | 'close' | 'semicolon' | 'other' | 'unclosed'

/** One token of a script. `from` and `to` are UTF-16 offsets, as the editor counts them. */
export interface Token {
  kind: TokenKind
  from: number
  to: number
}

/**
 * The white space around a statement: every Unicode White_Space character, as pasted text has them.
 * Written out because `\s` also matches U+FEFF and does not match U+0085.
 */
const SCRIPT_WHITESPACE = /[\t-\r \u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]/
/** The white space inside a statement, the only one that PostgreSQL knows. */
const ASCII_SPACE = /[ \t\n\r\f\v]/
/** A word starts with a letter, `_` or a non-ASCII character. */
const WORD = /[A-Za-z_\u0080-\uffff][\w$\u0080-\uffff]*/y
/** A dollar-quote opener: `$$`, or `$` + tag + `$` where the tag starts with a letter, `_` or non-ASCII. */
const DOLLAR_TAG = /\$(?:\$|[A-Za-z_\u0080-\uffff][\w\u0080-\uffff]*\$)/y
/** A positional parameter: `$` followed by ASCII digits. */
const PARAMETER = /\$[0-9]+/y

/**
 * Splits a script into tokens, the same way the server's lexer does (powview-core `query::sql`).
 * Comments and white space produce no tokens. Before the first token of a statement, every Unicode
 * white space character is skipped too; elsewhere a non-ASCII character is part of a word.
 * A comment, string, quoted name or dollar quote that never ends becomes one `unclosed` token that
 * runs to the end of the script.
 */
export function* sqlTokens(sql: string): Generator<Token> {
  const n = sql.length
  const state = new StatementState()
  let pos = 0
  for (;;) {
    const ch = sql[pos]
    if (ch === undefined) return
    if (ASCII_SPACE.test(ch) || (!state.started && SCRIPT_WHITESPACE.test(ch))) {
      pos++
      continue
    }
    if (ch === '-' && sql[pos + 1] === '-') {
      pos = lineCommentEnd(sql, pos)
      continue
    }
    if (ch === '/' && sql[pos + 1] === '*') {
      const end = blockCommentEnd(sql, pos)
      if (end === -1) {
        yield { kind: 'unclosed', from: pos, to: n }
        return
      }
      pos = end
      continue
    }
    const [kind, to] = scanToken(sql, pos)
    yield { kind: state.read(kind, sql.slice(pos, to)), from: pos, to }
    pos = to
  }
}

/**
 * Where a script stands between its tokens. It is fed with every token in order, by `sqlTokens`,
 * and it follows the rule of powview-core `query::sql` (`StatementState`).
 *
 * A statement starts with its first token and ends at a semicolon outside parentheses and outside
 * a routine body. A statement that starts with `CREATE [OR REPLACE] FUNCTION` or `PROCEDURE` has a
 * body: `BEGIN ATOMIC` opens it, and `CASE` and `END` count inside it. psql counts the same words
 * the same way, and it ignores words inside parentheses.
 */
class StatementState {
  /** Whether the statement being read has a token. It is false between statements. */
  started = false
  /** The words that the statement starts with, while they can still make it a routine. */
  private head: Head = 'start'
  /** Open parentheses. A closing parenthesis without an open one is ignored. */
  private parens = 0
  /** Whether the last token was the word `BEGIN` outside parentheses. Then `ATOMIC` opens a body. */
  private afterBegin = false
  /** Open levels of a routine body: one for `BEGIN ATOMIC`, and one more for each `CASE`. Zero outside a body. */
  private bodyDepth = 0

  /**
   * Reads the next token, of `kind` and with `text`, and returns the kind to report for it. A
   * semicolon that ends its statement stays `semicolon`. Any other semicolon is `other`.
   */
  read(kind: TokenKind, text: string): TokenKind {
    if (kind === 'semicolon' && this.parens === 0 && this.bodyDepth === 0) {
      this.reset()
      return 'semicolon'
    }
    const beginSeen = this.afterBegin
    this.afterBegin = false
    this.started = true
    this.head = advanceHead(this.head, kind, text)
    if (kind === 'open') this.parens++
    else if (kind === 'close') this.parens = Math.max(0, this.parens - 1)
    if (kind === 'word' && this.head === 'routine' && this.parens === 0) {
      this.readWord(asciiLowerCase(text), beginSeen)
    }
    return kind === 'semicolon' ? 'other' : kind
  }

  /** Counts the words that open and close a routine body. `beginSeen` says that the word before was `BEGIN` outside parentheses. */
  private readWord(word: string, beginSeen: boolean): void {
    if (beginSeen && word === 'atomic') this.bodyDepth++
    else if (word === 'begin') this.afterBegin = true
    else if (this.bodyDepth > 0 && word === 'case') this.bodyDepth++
    else if (this.bodyDepth > 0 && word === 'end') this.bodyDepth--
  }

  private reset(): void {
    this.started = false
    this.head = 'start'
    this.parens = 0
    this.afterBegin = false
    this.bodyDepth = 0
  }
}

/** The words at the start of a statement, as far as they say whether it is a routine. */
type Head = 'start' | 'create' | 'createOr' | 'createOrReplace' | 'routine' | 'other'

/** The head after `kind` and `text`, the next token of the statement. */
function advanceHead(head: Head, kind: TokenKind, text: string): Head {
  const word = kind === 'word' ? asciiLowerCase(text) : ''
  const routine = word === 'function' || word === 'procedure'
  switch (head) {
    case 'start':
      return word === 'create' ? 'create' : 'other'
    case 'create':
      return word === 'or' ? 'createOr' : routine ? 'routine' : 'other'
    case 'createOr':
      return word === 'replace' ? 'createOrReplace' : 'other'
    case 'createOrReplace':
      return routine ? 'routine' : 'other'
    default:
      return head
  }
}

/** The kind of the token at `pos` and where it ends. `pos` is at a character that starts a token. */
function scanToken(sql: string, pos: number): [TokenKind, number] {
  const ch = sql[pos]!
  if (ch === ';') return ['semicolon', pos + 1]
  if (ch === '(') return ['open', pos + 1]
  if (ch === ')') return ['close', pos + 1]
  if (ch === "'") return closedAs(sql, quotedEnd(sql, pos, "'"), 'string')
  if (ch === '"') return closedAs(sql, quotedEnd(sql, pos, '"'), 'name')
  if ((ch === 'E' || ch === 'e') && sql[pos + 1] === "'") {
    return closedAs(sql, escapeStringEnd(sql, pos + 1), 'string')
  }
  if (ch === '$') return dollarToken(sql, pos)
  const word = matchAt(WORD, sql, pos)
  if (word !== null) return ['word', pos + word.length]
  return ['other', pos + 1]
}

/** `kind` for a token that ends at `end`, or `unclosed` to the end of the script when `end` is -1. */
function closedAs(sql: string, end: number, kind: TokenKind): [TokenKind, number] {
  return end === -1 ? ['unclosed', sql.length] : [kind, end]
}

/** The token that starts with `$`: a dollar-quoted string, a parameter, or a single `$`. */
function dollarToken(sql: string, pos: number): [TokenKind, number] {
  const tag = matchAt(DOLLAR_TAG, sql, pos)
  if (tag !== null) {
    const close = sql.indexOf(tag, pos + tag.length)
    return close === -1 ? ['unclosed', sql.length] : ['string', close + tag.length]
  }
  const parameter = matchAt(PARAMETER, sql, pos)
  return parameter !== null ? ['parameter', pos + parameter.length] : ['other', pos + 1]
}

/** The text a sticky pattern matches at `pos`, or null. */
function matchAt(pattern: RegExp, sql: string, pos: number): string | null {
  pattern.lastIndex = pos
  const match = pattern.exec(sql)
  return match ? match[0] : null
}

/**
 * The index after the closing quote of a quoted segment that opens at `pos`, or -1 when it never
 * closes. A doubled quote does not close it; a backslash is ordinary.
 */
function quotedEnd(sql: string, pos: number, quote: string): number {
  let i = pos + 1
  for (;;) {
    const j = sql.indexOf(quote, i)
    if (j === -1) return -1
    if (sql[j + 1] === quote) {
      i = j + 2
      continue
    }
    return j + 1
  }
}

/**
 * The index after the end of an escape string whose opening quote is at `quotePos`, joining the
 * segments that a line break connects, or -1 when it never closes.
 */
function escapeStringEnd(sql: string, quotePos: number): number {
  let end = escapedSegmentEnd(sql, quotePos)
  if (end === -1) return -1
  for (;;) {
    const next = continuationQuote(sql, end)
    if (next === -1) return end
    end = escapedSegmentEnd(sql, next)
    if (end === -1) return -1
  }
}

/** Like `quotedEnd`, but a backslash hides the character after it. */
function escapedSegmentEnd(sql: string, quotePos: number): number {
  let i = quotePos + 1
  while (i < sql.length) {
    const ch = sql[i]
    if (ch === '\\') {
      i += 2
    } else if (ch === "'") {
      if (sql[i + 1] === "'") {
        i += 2
        continue
      }
      return i + 1
    } else {
      i++
    }
  }
  return -1
}

/**
 * The index of the quote that continues an escape string ending at `end`. Between the two quotes
 * there is white space and `--` comments, with at least one line break. -1 when there is none.
 */
function continuationQuote(sql: string, end: number): number {
  let i = end
  let lineBreak = false
  for (;;) {
    if (sql[i] === '-' && sql[i + 1] === '-') {
      i = lineCommentEnd(sql, i)
      continue
    }
    const ch = sql[i]
    if (ch !== undefined && ASCII_SPACE.test(ch)) {
      lineBreak ||= ch === '\n' || ch === '\r'
      i++
      continue
    }
    break
  }
  return lineBreak && sql[i] === "'" ? i : -1
}

/** Index where the `--` comment starting at `start` ends: the first `\r` or `\n`, or the end of the script. */
function lineCommentEnd(sql: string, start: number): number {
  let i = start
  while (i < sql.length && sql[i] !== '\n' && sql[i] !== '\r') i++
  return i
}

/** The index after the nested block comment starting at `pos`, or -1 when it never ends. */
function blockCommentEnd(sql: string, pos: number): number {
  let depth = 1
  let i = pos + 2
  while (depth > 0) {
    if (i >= sql.length) return -1
    if (sql[i] === '/' && sql[i + 1] === '*') {
      depth++
      i += 2
    } else if (sql[i] === '*' && sql[i + 1] === '/') {
      depth--
      i += 2
    } else {
      i++
    }
  }
  return i
}

/**
 * Splits a script into statements. A statement runs from its first token to the semicolon that
 * ends it, which is outside parentheses and outside a routine body. Its text has trailing white
 * space cut off; comments inside it are kept. Comment-only statements are dropped.
 */
export function splitStatements(sql: string): StatementRange[] {
  const out: StatementRange[] = []
  let first = -1
  for (const token of sqlTokens(sql)) {
    if (token.kind === 'semicolon') {
      if (first >= 0) out.push(statementRange(sql, first, token.from))
      first = -1
    } else if (first < 0) {
      first = token.from
    }
  }
  if (first >= 0) out.push(statementRange(sql, first, sql.length))
  return out
}

/** The statement from `from` to `end`, with trailing white space cut off. */
function statementRange(sql: string, from: number, end: number): StatementRange {
  let to = end
  while (to > from && SCRIPT_WHITESPACE.test(sql[to - 1]!)) to--
  return { text: sql.slice(from, to), from, to }
}

/** The statement under the cursor (or the closest one before it). */
export function statementAt(sql: string, cursor: number): StatementRange | null {
  const statements = splitStatements(sql)
  if (statements.length === 0) return null
  let best: StatementRange | null = null
  for (const s of statements) {
    // a statement "owns" the text up to and including its semicolon
    const semicolon = sql.indexOf(';', s.to)
    const end = semicolon === -1 ? sql.length : semicolon + 1
    if (cursor >= s.from && cursor <= end) return s
    if (s.from <= cursor) best = s
  }
  return best ?? statements[0]!
}

/**
 * The first word of a statement, in lower case, skipping comments, white space and opening
 * parens. Null when the first token is not a word. Only ASCII letters are lowered.
 */
export function firstKeyword(sql: string): string | null {
  for (const token of sqlTokens(sql)) {
    if (token.kind === 'open') continue
    return token.kind === 'word' ? asciiLowerCase(sql.slice(token.from, token.to)) : null
  }
  return null
}

/** Lower-cases ASCII letters only, as the server compares key words. */
export function asciiLowerCase(text: string): string {
  return text.replace(/[A-Z]+/g, (letters) => letters.toLowerCase())
}
