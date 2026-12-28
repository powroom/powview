/** What the export dialog, the jobs and the restore dialog say to the server about a dump. */

const EXPORT_CONTENTS = ['all', 'schema', 'data'] as const
export type ExportContent = (typeof EXPORT_CONTENTS)[number]

const DUMP_FORMATS = ['sql', 'sql-gz', 'custom'] as const
/** A dump file format: plain SQL, gzipped SQL, or the pg_dump custom format. */
export type DumpFormat = (typeof DUMP_FORMATS)[number]

/** Name of each dump format as the UI and the messages show it. */
export const DUMP_FORMAT_LABELS: Record<DumpFormat, string> = {
  sql: 'SQL',
  'sql-gz': 'Compressed SQL',
  custom: 'pg_dump custom',
}

export const EXPORT_STATUS_PATH = '/api/export/database/status'

/** Answer of GET /api/export/database/status. One of the two is set. */
export interface PgDumpStatus {
  /** pg_dump version such as "18.1" */
  version: string | null
  /** why backups cannot run */
  problem: string | null
}

export interface DatabaseExportRequest {
  connection: string
  database: string
  content: ExportContent
  format: DumpFormat
  /** whole schemas; exclusive with `tables` (pg_dump ANDs --schema and --table) */
  schemas?: string[]
  /** individual tables; exclusive with `schemas` */
  tables?: { schema: string; name: string }[]
}
