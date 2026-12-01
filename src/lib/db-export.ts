/** Shared by the export dialog (browser) and the export route (server). */

export const EXPORT_CONTENTS = ['all', 'schema', 'data'] as const
export type ExportContent = (typeof EXPORT_CONTENTS)[number]

export const EXPORT_FORMATS = ['sql', 'sql-gz', 'custom'] as const
export type ExportFormat = (typeof EXPORT_FORMATS)[number]

/** The single place that maps a format to its file extension. */
export function exportExtension(format: ExportFormat): 'sql' | 'sql.gz' | 'dump' {
  if (format === 'custom') return 'dump'
  if (format === 'sql-gz') return 'sql.gz'
  return 'sql'
}

export const EXPORT_STATUS_PATH = '/api/export/database/status'

export const PG_DUMP_MISSING_MESSAGE =
  'pg_dump is not installed. The pow/view Docker image includes it; when running from source, install the PostgreSQL 18 client.'

/** Answer of GET /api/export/database/status. */
export interface PgDumpStatus {
  available: boolean
  /** pg_dump version such as "18.1", or null when it is missing */
  version: string | null
}

export interface DatabaseExportRequest {
  connection: string
  database: string
  content: ExportContent
  format: ExportFormat
  /** whole schemas; exclusive with `tables` (pg_dump ANDs --schema and --table) */
  schemas?: string[]
  /** individual tables; exclusive with `schemas` */
  tables?: { schema: string; name: string }[]
}
