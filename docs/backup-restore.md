# Backup and restore

How to export data, back up a database, restore a backup from the app or the CLI, and import CSV files.

## Export a page or a whole table

**Export a page**: the export button in the table toolbar saves the rows you can see as CSV, JSON, SQL INSERT, or a Markdown table. **Copy to clipboard (TSV)** copies them for a spreadsheet.

**Whole table**: the **Whole table** menu downloads every row as CSV, JSON, JSON lines, or SQL INSERT. If you have a filter, a search, or a WHERE condition, the menu says **All matching rows**. Then only the matching rows are downloaded, in the same order as the grid.

- The file is streamed from the server in batches, so big tables are fine.
- Text is written as UTF-8. A database with the encoding `SQL_ASCII` can hold bytes that are not UTF-8. PostgreSQL refuses to send them, and the export stops with its error, so use a database backup for such data.
- Only signed-in users and the local key can export a whole table. API tokens and AI agents get 403.
- From a terminal, use `powview export`. See [powview CLI](ai-and-api.md#powview-cli).

## Database backup

Open **Backup** in the sidebar footer, or use the command palette (Ctrl/⌘+K, then "Export database").

- **Content**: **Everything** (structure and data), **Structure only**, or **Data only**.
- **Scope**: the whole database, chosen schemas, or chosen tables and views. When you pick tables one by one, functions, types, and `CREATE SCHEMA` are not included.
- **Format**: **SQL file** (`.sql`), **Compressed SQL** (`.sql.gz`), or **pg_dump custom** (`.dump`). The file is named `<database>-<YYYYMMDD-HHmm>` with the matching extension.

The backup runs in the background on the server. Close the dialog and keep working, or close the page; when the file is ready, open **Jobs** (the pill at the bottom of the page) and download it. A backup does not include `CREATE DATABASE`. Create the target database before you restore.

**pg_dump**: the Docker image includes pg_dump 19. From source, install the PostgreSQL 19 client, or point `POWVIEW_PG_DUMP` to another pg_dump. pg_dump cannot dump a server that is newer than itself. In that case the backup fails, and the error from pg_dump is shown in Jobs. The backup dialog also shows the pg_dump version in use.

From a terminal:

```bash
docker exec powview powview dump Shop --output - > shop.sql
docker exec powview powview dump Shop --schema public --format custom --output - > public.dump
```

All options are in [powview CLI](ai-and-api.md#powview-cli). CLI backups use the local key, and API tokens are refused.

## Restore

Open **Restore** in the sidebar footer, or use the command palette (Ctrl/⌘+K, then "Restore database"). The button is disabled on read-only connections.

- **File**: `.sql`, `.sql.gz`, or `.dump` (pg_dump custom). The format is read from the file's content, not its name.
- **All or nothing** (on by default): the first error stops the run, and all changes are undone. Turn it off to skip failed statements and keep going. The number of errors shows with the log. A file that has its own `COMMIT` or `ROLLBACK` ends the transaction early, and then only the part after it is undone.
- **Drop existing objects first** (`.dump` only): every object is dropped before it is created again.
- Type the database name to confirm. The file is uploaded first; after that the restore runs in the background, so the dialog can close.
- Only signed-in users and the local key can restore. API tokens and AI agents get 403.

**Restore into an empty database.** A backup file contains `CREATE` commands for tables and other objects. If the target database already has objects with the same names, the restore fails partway or leaves mixed data. Create a new database first, or use **Drop existing objects first** on purpose. Make a backup before a restore if you might need to undo it.

From a terminal:

```bash
powview restore shop shop-20261117-1138.sql
powview restore shop shop-20261117-1138.dump --clean
powview restore shop shop-20261117-1138.sql.gz --keep-going
```

- The format is detected from the file's content. `--keep-going` turns off all-or-nothing. The CLI then exits with code 1 if there were errors.
- `--clean` works only with `.dump` files.
- In Docker, copy the file into the container first: `docker cp shop.sql powview:/tmp/shop.sql`, then run `docker exec powview powview restore shop /tmp/shop.sql`.

Restore needs `psql` and `pg_restore` on the server. The Docker image includes both. From source, install the PostgreSQL 19 client, or set `POWVIEW_PG_BIN` to the folder that holds both. The file size limit is `POWVIEW_MAX_RESTORE_MB` (default 2048 MB).

**Server versions.** A backup made with pg_dump 19, the version in the Docker image, restores into PostgreSQL 14 to 19. pg_dump 17 and later write a `SET transaction_timeout` line, which servers older than 17 do not know. For those servers, pow/view empties that one line before the restore runs. The line numbers in error messages still match your file.

## Jobs

Backups and restores run on the server, not in the browser tab. A small **Jobs** pill at the bottom of the page shows how many are running; open it to see each job, its progress, and the end of the tool's log.

- **Download** a finished backup.
- **Cancel** a running job. An all-or-nothing restore rolls back; a restore that is not all or nothing may already have applied some changes.
- **Remove** a finished job. Its backup file is deleted from the server.
- The restore upload is the one part that needs the open page. Closing the tab during the upload cancels it. After the upload finishes, the restore continues without the page.
- Jobs are kept in the data folder under `jobs/` and removed 24 hours after they finish. Change that with `POWVIEW_JOB_RETENTION_HOURS`. Only the newest 50 finished jobs are kept. At most 3 run at once; the rest wait. Change that with `POWVIEW_MAX_JOBS`.
- When pow/view stops (SIGINT or SIGTERM), a running job is marked **Interrupted** and its tool is stopped. The whole shutdown has a limit of 8 seconds. A job still unfinished when the shutdown ends is marked **Interrupted** when pow/view starts again. Start it again.

The CLI waits for the job and prints its progress, then saves the file or the restore log. The commands are below.

## Restore a backup outside pow/view

Use these commands to restore a backup without pow/view, for example on another server:

```bash
# .sql: plain SQL, run with psql
createdb -h host -U user target_db
psql "postgresql://user:pass@host:5432/target_db" -f shop-20261117-1138.sql

# .sql.gz: SQL compressed with gzip
gunzip -c shop-20261117-1138.sql.gz | psql -d "postgresql://user:pass@host:5432/target_db"

# .dump: pg_dump custom format, restored with pg_restore
pg_restore --no-owner -d "postgresql://user:pass@host:5432/target_db" shop-20261117-1138.dump
```

## CSV import

- Open a table, then click **Import CSV** (the upload icon) in the toolbar. The button appears for tables and partitioned tables, not for views. It is disabled on read-only connections.
- Choose a `.csv`, `.tsv`, or `.txt` file, or drop it on the drop area. The options are:
  - **First row is a header**
  - **Delimiter**: Auto, Comma, Semicolon, Tab, or Pipe
  - **Empty cells become NULL**
  - The preview shows the first 5 rows.
- Each table column is matched to a CSV column by name. Case does not matter, and `_`, `-`, and spaces are ignored. You can change any match, or skip a column to use its default.
- `ALWAYS` identity columns and generated columns are filled by the database, so they cannot be matched. A NOT NULL column with no default must be matched.
- All rows go in one transaction. If one row fails (for example, a value of the wrong type, or a broken constraint), no rows are saved. The error names the CSV row, or the range of rows for a batch.
- Every line must have as many values as the first line. The first line counts even when it is the header. A line with fewer or more values is refused with its line number, and no rows are saved. Empty lines are skipped.
- The file size limit is 200 MB. Change it with `POWVIEW_MAX_IMPORT_MB`.
- Only signed-in users and the local key can import. API tokens and AI agents get 403.
- On a production connection, the import asks you to confirm first. See [Production mode](configuration.md#production-mode).
