// The input validators of the server functions in this folder. They live here, not in the
// *.functions.ts files, so the client build can drop them: it strips every .validator(...) call,
// which leaves this module with no browser importer and so drops the server-only SSH schema.
// The tests build the same schemas from here.
import { s, type Infer } from '@/lib/schema'
import { CONNECTION_COLORS } from '@/lib/types'
import { sshInputOptional } from '@/lib/ssh-input.server'

export function connectionValidators() {
  const connectionInput = s.object({
    name: s.string().max(120),
    color: s.enum(CONNECTION_COLORS),
    host: s.string().trim().min(1, 'Host is required'),
    port: s.number().int().min(1).max(65535),
    database: s.string().trim().min(1, 'Database is required'),
    user: s.string().trim().min(1, 'User is required'),
    password: s.string().optional(),
    clearPassword: s.boolean().optional(),
    ssl: s.enum(['disable', 'require', 'verify-full']),
    readOnly: s.boolean(),
    // omitted on update = keep; the store defaults new connections to false
    production: s.boolean().optional(),
    // omitted on update = keep; the store defaults new connections to 'read'
    aiAccess: s.enum(['off', 'read', 'write']).optional(),
    // undefined = keep the tunnel (update), null = remove it
    ssh: sshInputOptional,
  })
  const connectionId = s.object({ id: s.string() })
  return {
    connectionInput,
    connectionId,
    updateConnection: s.object({ id: s.string(), input: connectionInput }),
    testConnection: s.object({ id: s.string().optional(), input: connectionInput }),
  }
}

/** The connection form input, after validation. */
export type ConnectionInput = Infer<ReturnType<typeof connectionValidators>['connectionInput']>



/** `connections` takes ids or exact names. */


/** The saved query inputs. The limits match saved-queries.server.ts (the server checks them again). */

/** A filter condition, as the table page sends it. */

/** A sort column, as the table page sends it. */

/** The saved view inputs. The limits match saved-views.server.ts (the server checks them again). */


/** The Roles draft. The server checks names, numbers, dates and passwords again. */

/** The New database draft. The server checks names, numbers and the options per version again. */
