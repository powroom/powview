import { queryOptions } from '@tanstack/react-query'
import { schemaDiagram } from '@/api/diagram'
import { keys } from './queries'
import type { RelationKind } from './types'

export interface DiagramColumn {
  name: string
  /** format_type() output, e.g. "integer" or "character varying(255)" */
  type: string
  nullable: boolean
  isPrimaryKey: boolean
  isForeignKey: boolean
}

/** A relation of the diagrammed schema (ordinary, partitioned, view, matview or foreign table). */
export interface DiagramTable {
  name: string
  kind: RelationKind
  /** all non-dropped columns in attnum order */
  columns: DiagramColumn[]
  estimatedRows: number | null
}

/** A foreign key whose source table is one of the schema's diagram tables. */
export interface DiagramForeignKey {
  name: string
  fromTable: string
  fromColumns: string[]
  /** may be another schema (drawn as a ghost node) */
  toSchema: string
  toTable: string
  toColumns: string[]
}

export interface SchemaDiagram {
  schema: string
  tables: DiagramTable[]
  foreignKeys: DiagramForeignKey[]
  /** true when the schema has more tables than the server sends; `tables` holds the first ones by name */
  truncated: boolean
}

export const schemaDiagramQuery = (connectionId: string, database: string, schema: string) =>
  queryOptions({
    queryKey: [...keys.db(connectionId, database), 'diagram', schema],
    queryFn: () => schemaDiagram({ connectionId, database, schema }),
  })
