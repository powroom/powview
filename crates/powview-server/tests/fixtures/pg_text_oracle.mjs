// Spike B oracle: prints the result of pg_text_query.sql exactly as the
// reference implementation reads it (src/server/pool.server.ts `rawTypes`,
// `rowMode: 'array'`). The Rust test in ../spike_pg_text.rs must produce the
// same JSON.
//
// Run from the repository root so the `pg` package from the reference
// implementation is used:
//
//   POWVIEW_SPIKE_DATABASE_URL=postgres://demo:demo@127.0.0.1:55432/shop \
//     bun crates/powview-server/tests/fixtures/pg_text_oracle.mjs \
//     > crates/powview-server/tests/fixtures/pg_text_expected.json
import { readFileSync } from 'node:fs'

import pg from 'pg'

// Exact copy of `rawTypes` in src/server/pool.server.ts: every value stays the
// text PostgreSQL printed, except booleans, which become real booleans.
const rawTypes = {
  getTypeParser(oid) {
    if (oid === 16) return (value) => value === 't'
    return (value) => value
  },
}

const url = process.env.POWVIEW_SPIKE_DATABASE_URL
if (!url) {
  console.error('POWVIEW_SPIKE_DATABASE_URL is not set')
  process.exit(1)
}

const fixture = (name) => readFileSync(new URL(name, import.meta.url), 'utf8')
const client = new pg.Client({ connectionString: url, application_name: 'powview-spike-bun' })

await client.connect()
try {
  await client.query(fixture('./pg_text_spike.sql'))
  await client.query("SET TIME ZONE 'UTC'")
  await client.query("SET DateStyle = 'ISO, MDY'")
  const result = await client.query({
    text: fixture('./pg_text_query.sql'),
    rowMode: 'array',
    types: rawTypes,
    queryMode: 'extended',
  })
  // Built-in type OIDs are stable across sessions; OIDs at or above
  // FirstNormalObjectId (16384) belong to objects this session created in
  // pg_temp and change on every run. The value comparison still covers them,
  // and a real implementation resolves names from pg_type like describeFields.
  const output = {
    columns: result.fields.map((field) => ({
      name: field.name,
      oid: field.dataTypeID >= 16384 ? null : field.dataTypeID,
    })),
    rows: result.rows,
  }
  console.log(JSON.stringify(output, null, 2))
} finally {
  await client.end()
}
