//! CSV import against a real server. Needs `POWVIEW_TEST_DATABASE_URL` (see `common`).

mod common;

use std::io;
use std::time::Duration;

use bytes::Bytes;
use common::text;
use futures_util::stream;
use powview_core::postgres::{Cell, ConnectOptions, PgError, Pool};
use powview_core::transfer::import_csv::{ImportError, ImportMapping, ImportRequest, import_csv};
use tokio_util::io::StreamReader;
use tokio_util::task::TaskTracker;

/// A database for one test, with the tables that `setup` makes.
struct Shop {
    pool: Pool,
    tasks: TaskTracker,
    database: String,
}

impl Shop {
    /// `None` when no URL is configured.
    async fn open(tag: &str, setup: &[&str]) -> Option<Self> {
        let database = common::database(tag).await?;
        let options = ConnectOptions {
            database: database.clone(),
            ..common::options()?
        };
        let (pool, tasks) = common::tracked_pool(options);
        let mut connection = pool.get().await.expect("a connection");
        for statement in setup {
            connection.execute(*statement).await.expect(statement);
        }
        Some(Self {
            pool,
            tasks,
            database,
        })
    }

    /// Imports a file, and waits until the connection is back in the pool.
    async fn import(&self, request: &ImportRequest, file: &str) -> Result<u64, ImportError> {
        let result = import_csv(&self.pool, request, file.as_bytes()).await;
        common::settle(&self.tasks).await;
        result
    }

    /// What is the same after every import: one connection, which is free and has no transaction.
    async fn assert_clean(&self) {
        assert_eq!(self.pool.size(), 1, "the connection is used again");
        let open = "SELECT count(*) FROM pg_stat_activity
                     WHERE datname = current_database() AND state LIKE 'idle in transaction%'";
        assert_eq!(common::rows(&self.pool, open).await, [[text("0")]]);
    }

    async fn close(self) {
        self.pool.close().await;
        common::drop_database(&self.database).await;
    }
}

/// An import with a header, a comma and NULL for empty values. The columns are in the order of the
/// file.
fn into(table: &str, columns: &[&str]) -> ImportRequest {
    ImportRequest {
        schema: "public".to_owned(),
        table: table.to_owned(),
        mapping: columns
            .iter()
            .enumerate()
            .map(|(source, column)| ImportMapping {
                column: (*column).to_owned(),
                source,
            })
            .collect(),
        delimiter: b',',
        header: true,
        null_empty: true,
    }
}

const PEOPLE: &str = "CREATE TABLE people (id int PRIMARY KEY, name text NOT NULL, note text,
                      born date, tags text[], active boolean DEFAULT true)";

#[tokio::test]
async fn values_take_the_types_of_their_columns() {
    let Some(shop) = Shop::open("import_types", &[PEOPLE]).await else {
        return;
    };
    let request = into("people", &["id", "name", "note", "born", "tags"]);
    let file = "\u{feff}id,name,note,born,tags\r\n\
                1,Ann,hello,2001-02-03,\"{x,\"\"y z\"\"}\"\r\n\
                2,\"Bo, Jr\",,,\r\n\
                3,\"multi\nline\",it's \\ é,,{}\r\n\
                4,Short,,,\r\n";
    assert_eq!(shop.import(&request, file).await.expect("an import"), 4);
    let rows = common::rows(
        &shop.pool,
        "SELECT id, name, note, born::text, tags, active FROM people ORDER BY id",
    )
    .await;
    let yes = Cell::Bool(true);
    assert_eq!(
        rows,
        [
            [
                text("1"),
                text("Ann"),
                text("hello"),
                text("2001-02-03"),
                text("{x,\"y z\"}"),
                yes.clone()
            ],
            [
                text("2"),
                text("Bo, Jr"),
                Cell::Null,
                Cell::Null,
                Cell::Null,
                yes.clone()
            ],
            [
                text("3"),
                text("multi\nline"),
                text("it's \\ é"),
                Cell::Null,
                text("{}"),
                yes.clone()
            ],
            [
                text("4"),
                text("Short"),
                Cell::Null,
                Cell::Null,
                Cell::Null,
                yes
            ],
        ]
    );
    shop.assert_clean().await;
    shop.close().await;
}

#[tokio::test]
async fn a_line_with_too_few_values_imports_nothing() {
    let Some(shop) = Shop::open("import_short", &[PEOPLE]).await else {
        return;
    };
    let request = into("people", &["id", "name", "note"]);
    // The quoted value takes lines 3 and 4, so the short record starts on line 5.
    let file = "id,name,note\n1,Ann,x\n\"multi\nline\",Bo,y\n3,Cy\n";
    let error = shop.import(&request, file).await.expect_err("a short line");
    assert!(
        matches!(
            error,
            ImportError::FieldCount {
                line: 5,
                values: 2,
                first: 3
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "Line 5: the number of values is 2, but in the first line it is 3."
    );
    assert_eq!(
        common::rows(&shop.pool, "SELECT count(*) FROM people").await,
        [[text("0")]]
    );
    shop.assert_clean().await;
    shop.close().await;
}

#[tokio::test]
async fn a_line_with_too_many_values_imports_nothing() {
    let Some(shop) = Shop::open("import_long", &[PEOPLE]).await else {
        return;
    };
    let request = into("people", &["id", "name"]);
    let file = "id,name\n1,Ann\n2,Bo,extra\n";
    let error = shop.import(&request, file).await.expect_err("a long line");
    assert_eq!(
        error.to_string(),
        "Line 3: the number of values is 3, but in the first line it is 2."
    );
    assert_eq!(
        common::rows(&shop.pool, "SELECT count(*) FROM people").await,
        [[text("0")]]
    );
    shop.close().await;
}

#[tokio::test]
async fn the_request_says_how_to_read_the_file() {
    let Some(shop) = Shop::open("import_format", &[PEOPLE]).await else {
        return;
    };
    let mut request = into("people", &[]);
    request.mapping = [("note", 2), ("id", 0), ("name", 2)]
        .map(|(column, source)| ImportMapping {
            column: column.to_owned(),
            source,
        })
        .to_vec();
    request.delimiter = b';';
    request.header = false;
    request.null_empty = false;
    let inserted = shop.import(&request, "1;x,y;a\n2;;\n").await;
    assert_eq!(inserted.expect("an import"), 2);
    assert_eq!(
        common::rows(&shop.pool, "SELECT id, name, note FROM people ORDER BY id").await,
        [
            [text("1"), text("a"), text("a")],
            [text("2"), text(""), text("")]
        ]
    );
    shop.close().await;
}

#[tokio::test]
async fn a_file_of_many_batches_is_loaded_completely() {
    let Some(shop) = Shop::open("import_batches", &[PEOPLE]).await else {
        return;
    };
    let mut file = "id,name\n".to_owned();
    for id in 1..=1_700 {
        file.push_str(&format!("{id},name {id}\n"));
    }
    // Values that are too long to wait for 500 rows.
    let long = "x".repeat(300_000);
    for id in 1_701..=1_710 {
        file.push_str(&format!("{id},{long}\n"));
    }
    let request = into("people", &["id", "name"]);
    assert_eq!(shop.import(&request, &file).await.expect("rows"), 1_710);
    let summary = "SELECT count(*), sum(id), count(*) FILTER (WHERE name = 'name ' || id),
                          count(*) FILTER (WHERE length(name) = 300000) FROM people";
    let expected = ["1710", "1462905", "1700", "10"].map(text);
    assert_eq!(common::rows(&shop.pool, summary).await, [expected]);
    shop.assert_clean().await;
    shop.close().await;
}

#[tokio::test]
async fn a_table_can_have_very_many_columns() {
    let names: Vec<String> = (0..1_000).map(|n| format!("c{n}")).collect();
    let columns: Vec<String> = names.iter().map(|name| format!("{name} int")).collect();
    let table = format!("CREATE TABLE wide ({})", columns.join(", "));
    let Some(shop) = Shop::open("import_wide", &[table.as_str()]).await else {
        return;
    };
    let line = vec!["7"; 1_000].join(",");
    let file = vec![line; 101].join("\n");
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let inserted = shop.import(&into("wide", &names), &file).await;
    // The first line is the header, so the 100 lines after it are the rows.
    assert_eq!(inserted.expect("rows"), 100);
    // Every value is 7, so the 1,000 values of each row add up to 7,000.
    let sum = names.join(" + ");
    assert_eq!(
        common::rows(
            &shop.pool,
            &format!("SELECT count(*) FROM wide WHERE ({sum}) = 7000")
        )
        .await,
        [[text("100")]]
    );
    shop.close().await;
}

#[tokio::test]
async fn a_refused_row_leaves_the_table_as_it_was() {
    let Some(shop) = Shop::open("import_refused", &[PEOPLE]).await else {
        return;
    };
    let request = into("people", &["id", "name"]);
    let refused = async |file: &str| {
        let error = shop.import(&request, file).await.expect_err(file);
        assert!(matches!(error, ImportError::Rows { .. }), "{error:?}");
        shop.assert_clean().await;
        assert_eq!(
            common::rows(&shop.pool, "SELECT id FROM people")
                .await
                .len(),
            0
        );
        error.to_string()
    };

    let error = refused("id,name\n1,A\n2,B\n1,C\n").await;
    assert_eq!(
        error,
        "Lines 2-4: duplicate key value violates unique constraint \"people_pkey\"\n\
         Key (id)=(1) already exists."
    );
    let error = refused("id,name\n\nx,\"A\nB\"\n").await;
    assert_eq!(
        error,
        "Line 3: invalid input syntax for type integer: \"x\""
    );
    let error = refused("id,name\n1,\n").await;
    assert!(
        error.starts_with("Line 2: null value in column \"name\" of relation \"people\" "),
        "{error}"
    );
    let error = refused("id,name\n1,a\0b\n").await;
    assert_eq!(
        error,
        "Line 2: invalid byte sequence for encoding \"UTF8\": 0x00"
    );

    // The batches before the refused one are gone too.
    let mut file = "id,name\n".to_owned();
    for id in 1..=1_200 {
        file.push_str(&format!("{},name\n", if id == 700 { 1 } else { id }));
    }
    let error = refused(&file).await;
    assert!(
        error.starts_with("Lines 502-1001: duplicate key"),
        "{error}"
    );
    shop.close().await;
}

#[tokio::test]
async fn postgresql_decides_what_can_be_filled() {
    let Some(shop) = Shop::open(
        "import_targets",
        &[
            PEOPLE,
            "CREATE TABLE numbered (id int GENERATED ALWAYS AS IDENTITY, name text,
                                    upper text GENERATED ALWAYS AS (upper(name)) STORED)",
            "CREATE VIEW names AS SELECT id, name FROM people",
            "CREATE VIEW totals AS SELECT count(*) AS n FROM people",
            "CREATE FUNCTION skip_even() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RETURN CASE WHEN new.id % 2 = 1 THEN new END; END $$",
            "CREATE TRIGGER skip BEFORE INSERT ON people FOR EACH ROW EXECUTE FUNCTION skip_even()",
        ],
    )
    .await
    else {
        return;
    };
    for (request, code) in [
        (into("nowhere", &["id"]), "42P01"),
        (into("people", &["id", "nope"]), "42703"),
        (into("people", &["id", "id"]), "42701"),
        // Every mapping reads the first column, so the file has all the columns it needs.
        (
            ImportRequest {
                mapping: (0..70_000)
                    .map(|_| ImportMapping {
                        column: "id".to_owned(),
                        source: 0,
                    })
                    .collect(),
                ..into("people", &[])
            },
            "42701",
        ),
        (into("numbered", &["id"]), "428C9"),
        (into("numbered", &["name", "upper"]), "428C9"),
        (into("totals", &["n"]), "55000"),
    ] {
        let error = shop.import(&request, "a,b\n1,2\n").await.expect_err(code);
        match error {
            ImportError::Postgres(PgError::Server(message)) => assert_eq!(message.code, code),
            other => panic!("{code}: {other:?}"),
        }
        shop.assert_clean().await;
    }

    // A view that PostgreSQL can write through works, and the trigger leaves rows out.
    let request = into("names", &["id", "name"]);
    let inserted = shop.import(&request, "id,name\n1,a\n2,b\n3,c\n").await;
    assert_eq!(inserted.expect("an import"), 2);
    assert_eq!(
        common::rows(&shop.pool, "SELECT id FROM people")
            .await
            .len(),
        2
    );
    shop.close().await;
}

#[tokio::test]
async fn a_file_without_rows_is_an_error() {
    let Some(shop) = Shop::open("import_empty", &[PEOPLE]).await else {
        return;
    };
    let mut request = into("people", &["id", "name"]);
    for (file, header) in [("", true), ("\n\n", false), ("id,name\n", true)] {
        request.header = header;
        let error = shop.import(&request, file).await.expect_err("no rows");
        assert_eq!(error.to_string(), "The file has no data rows.");
    }
    let error = shop.import(&into("people", &[]), "1\n").await;
    let error = error.expect_err("nothing to fill");
    assert_eq!(error.to_string(), "Map at least one column.");
    shop.close().await;
}

#[tokio::test]
async fn a_file_that_is_not_utf_8_is_refused_with_its_line() {
    let Some(shop) = Shop::open("import_encoding", &[PEOPLE]).await else {
        return;
    };
    let file: &[u8] = b"id,name\n1,Ann\n2,Ren\xE9\n";
    let error = import_csv(&shop.pool, &into("people", &["id", "name"]), file)
        .await
        .expect_err("Latin-1");
    assert_eq!(
        error.to_string(),
        "Line 3: this is not UTF-8 text. Save the file as UTF-8 and try again."
    );
    // Only the id is imported, so the Latin-1 name is never read. The name column is NOT NULL, so
    // the two rows fail on it, the refusal names their lines, and nothing is kept.
    let inserted = import_csv(&shop.pool, &into("people", &["id"]), file).await;
    match inserted.expect_err("the name column is required") {
        ImportError::Rows {
            first,
            last,
            message,
        } => {
            assert_eq!((first, last), (2, 3));
            assert_eq!(message.code, "23502");
            assert_eq!(message.column.as_deref(), Some("name"));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        common::rows(&shop.pool, "SELECT id FROM people")
            .await
            .len(),
        0
    );
    shop.close().await;
}

#[tokio::test]
async fn an_upload_that_breaks_off_changes_nothing() {
    let Some(shop) = Shop::open("import_broken", &[PEOPLE]).await else {
        return;
    };
    let request = into("people", &["id", "name"]);
    let mut start = "id,name\n".to_owned();
    for id in 1..=1_200 {
        start.push_str(&format!("{id},name\n"));
    }
    let start = Bytes::from(start);

    let broken = stream::iter([
        Ok(start.clone()),
        Err(io::Error::from(io::ErrorKind::ConnectionReset)),
    ]);
    let error = import_csv(&shop.pool, &request, StreamReader::new(broken))
        .await
        .expect_err("the upload broke off");
    match error {
        ImportError::File(error) => assert_eq!(error.kind(), io::ErrorKind::ConnectionReset),
        other => panic!("{other:?}"),
    }
    shop.assert_clean().await;
    assert_eq!(
        common::rows(&shop.pool, "SELECT id FROM people")
            .await
            .len(),
        0
    );

    // The request ends in the middle, for example because the browser went away.
    let endless = futures_util::StreamExt::chain(
        stream::iter([Ok::<_, io::Error>(start)]),
        stream::pending(),
    );
    let import = import_csv(&shop.pool, &request, StreamReader::new(endless));
    let ended = tokio::time::timeout(Duration::from_millis(500), import).await;
    assert!(ended.is_err(), "the upload never ends");
    let rows = tokio::time::timeout(
        Duration::from_secs(10),
        common::rows(&shop.pool, "SELECT id FROM people"),
    );
    assert_eq!(rows.await.expect("no lock is left").len(), 0);
    shop.close().await;
}
