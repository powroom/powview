import type { SchemaDiagram } from '@/lib/diagram'
import { apiGet, type FnArgs } from './client'

export const schemaDiagramFn = ({
  data,
}: FnArgs<{ connectionId: string; database: string; schema: string }>): Promise<SchemaDiagram> =>
  apiGet('/api/explorer/diagram', data)
