import type { SchemaDiagram } from '@/lib/diagram'
import { apiGet } from './client'

export const schemaDiagram = (input: {
  connectionId: string
  database: string
  schema: string
}): Promise<SchemaDiagram> => apiGet('/api/explorer/diagram', input)
