//! Lists that are grouped by schema.

use powview_core::admin::introspect::SchemaInfo;
use powview_core::query::literal::display_ident;

use crate::mcp::text::{escape, short_comment};

/// The lines of a list: one for each schema, with the lines of its items below it.
pub(super) struct BySchema {
    /// The lines.
    pub(super) lines: Vec<String>,
    /// For each line, how many items there are up to it.
    items: Vec<usize>,
}

impl BySchema {
    /// The items of each schema, as `items` writes them. `empty` is the mark of a schema that has
    /// none.
    pub(super) fn new(
        schemas: &[SchemaInfo],
        empty: &str,
        items: impl Fn(&str) -> Vec<String>,
    ) -> Self {
        let mut list = Self {
            lines: Vec::new(),
            items: Vec::new(),
        };
        let mut count = 0;
        for schema in schemas {
            let own = items(&schema.name);
            let mark = if own.is_empty() { empty } else { "" };
            list.push(
                count,
                format!(
                    "schema {}{mark}{}",
                    escape(&display_ident(&schema.name)),
                    short_comment(schema.comment.as_deref()),
                ),
            );
            for line in own {
                count += 1;
                list.push(count, line);
            }
        }
        list
    }

    /// Adds a line. `count` is the number of items up to it.
    fn push(&mut self, count: usize, line: String) {
        self.lines.push(line);
        self.items.push(count);
    }

    /// How many items the first `lines` lines have.
    pub(super) fn items_in(&self, lines: usize) -> usize {
        match lines {
            0 => 0,
            _ => self.items[lines - 1],
        }
    }
}
