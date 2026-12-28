/** What the restore dialog and the server say to each other about a restore. */

import type { DumpFormat } from './db-export'

const RESTORE_PATH = '/api/import/restore'

/** The first bytes needed to tell the formats apart. */
export const RESTORE_SNIFF_BYTES = 5

const PGDMP = [0x50, 0x47, 0x44, 0x4d, 0x50]
const GZIP = [0x1f, 0x8b]

function startsWith(head: Uint8Array, magic: number[]): boolean {
  return head.length >= magic.length && magic.every((byte, i) => head[i] === byte)
}

/** The format the first bytes of a file belong to. Anything without a known magic number is plain SQL. */
export function detectRestoreFormat(head: Uint8Array): DumpFormat {
  if (startsWith(head, PGDMP)) return 'custom'
  if (startsWith(head, GZIP)) return 'sql-gz'
  return 'sql'
}

export interface RestoreRequest {
  connection: string
  database: string
  format: DumpFormat
  atomic: boolean
  clean: boolean
}

/** The POST URL for a restore. The file itself is the request body. */
export function restoreUrl(req: RestoreRequest): string {
  const params = new URLSearchParams({
    connection: req.connection,
    database: req.database,
    format: req.format,
    atomic: req.atomic ? '1' : '0',
    clean: req.clean ? '1' : '0',
  })
  return `${RESTORE_PATH}?${params.toString()}`
}
