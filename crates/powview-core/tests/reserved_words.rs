//! The reserved words of the running server are all in the list of pow/view.
//!
//! The quoting of identifiers depends on the list in `query::literal`. This test asks the test
//! server for its keywords and checks that each reserved one is in the list. It needs
//! `POWVIEW_TEST_DATABASE_URL` (see `common`); without it the test returns early.

mod common;

use powview_core::query::literal::RESERVED_WORDS;

#[tokio::test]
async fn every_reserved_word_of_the_server_is_in_the_list() {
    let Some(mut connection) = common::connect().await else {
        return;
    };
    let rows = connection
        .query(
            "SELECT word FROM pg_get_keywords() WHERE catcode IN ('R', 'T') ORDER BY word",
            &[],
        )
        .await
        .expect("pg_get_keywords is readable");
    let words: Vec<String> = rows
        .iter()
        .map(|row| row.get("word").expect("a word"))
        .collect();
    assert!(!words.is_empty(), "the server reports its reserved words");

    for word in words {
        assert!(
            RESERVED_WORDS.contains(&word.as_str()),
            "the server reserves {word}, which the list lacks"
        );
    }
}
