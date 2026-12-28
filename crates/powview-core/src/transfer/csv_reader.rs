//! Reads the records of a CSV file while the file arrives.
//!
//! `csv-core` knows the format. This module feeds it and remembers on which line a record starts,
//! for error messages. The browser reads the start of the same files for its preview
//! (`src/lib/csv.ts`); both read `tests/fixtures/csv.json` the same way.

use std::io::{self, Cursor};

use csv_core::ReadRecordResult;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, Chain};

use crate::json_file::BYTE_ORDER_MARK;

/// The records of a CSV file, read one by one.
pub(super) struct CsvReader<R> {
    file: Chain<Cursor<Vec<u8>>, R>,
    parser: csv_core::Reader,
    position: Position,
    /// The values of the last record, one after the other.
    text: Vec<u8>,
    /// Where each of these values ends.
    ends: Vec<usize>,
}

/// A record of a CSV file.
pub(super) struct Record<'a> {
    /// The line on which it starts, counted from 1.
    pub(super) line: u64,
    text: &'a [u8],
    ends: &'a [usize],
}

/// The place in a file where the next byte belongs.
struct Position {
    line: u64,
    after_carriage_return: bool,
}

impl<R: AsyncBufRead + Unpin> CsvReader<R> {
    /// Starts to read a file whose values are separated by the ASCII character `delimiter`.
    pub(super) async fn open(mut file: R, delimiter: u8) -> io::Result<Self> {
        let mut start = Vec::new();
        let length = BYTE_ORDER_MARK.len() as u64;
        (&mut file).take(length).read_to_end(&mut start).await?;
        if start == BYTE_ORDER_MARK {
            start.clear();
        }
        Ok(Self {
            file: Cursor::new(start).chain(file),
            parser: csv_core::ReaderBuilder::new().delimiter(delimiter).build(),
            position: Position {
                line: 1,
                after_carriage_return: false,
            },
            text: vec![0; 1024],
            ends: vec![0; 32],
        })
    }

    /// The next record, or `None` at the end of the file. Empty lines are skipped.
    pub(super) async fn next(&mut self) -> io::Result<Option<Record<'_>>> {
        self.skip_line_ends().await?;
        let line = self.position.line;
        let (mut length, mut values) = (0, 0);
        loop {
            // The end of the file is an empty piece, for this reader and for the parser.
            let piece = self.file.fill_buf().await?;
            let (result, read, written, ended) =
                self.parser
                    .read_record(piece, &mut self.text[length..], &mut self.ends[values..]);
            self.position.pass(&piece[..read]);
            self.file.consume(read);
            length += written;
            values += ended;
            match result {
                ReadRecordResult::InputEmpty => {}
                ReadRecordResult::OutputFull => self.text.resize(self.text.len() * 2, 0),
                ReadRecordResult::OutputEndsFull => self.ends.resize(self.ends.len() * 2, 0),
                ReadRecordResult::Record => {
                    return Ok(Some(Record {
                        line,
                        text: &self.text[..length],
                        ends: &self.ends[..values],
                    }));
                }
                ReadRecordResult::End => return Ok(None),
            }
        }
    }

    /// Goes to the start of the next record. The parser would skip these line ends as well, but
    /// then nobody knows on which line the record starts.
    async fn skip_line_ends(&mut self) -> io::Result<()> {
        loop {
            let piece = self.file.fill_buf().await?;
            let line_ends = piece
                .iter()
                .take_while(|byte| matches!(byte, b'\r' | b'\n'))
                .count();
            let done = line_ends == 0 || line_ends < piece.len();
            self.position.pass(&piece[..line_ends]);
            self.file.consume(line_ends);
            if done {
                return Ok(());
            }
        }
    }
}

impl<'a> Record<'a> {
    /// How many values the record has.
    pub(super) fn values(&self) -> usize {
        self.ends.len()
    }

    /// The value in the column `index`, counted from 0. `None` when the record is shorter.
    pub(super) fn get(&self, index: usize) -> Option<&'a [u8]> {
        let end = *self.ends.get(index)?;
        let start = index.checked_sub(1).map_or(0, |before| self.ends[before]);
        Some(&self.text[start..end])
    }
}

impl Position {
    /// Moves past `bytes`. A line ends with a line feed, a carriage return, or both.
    fn pass(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if byte == b'\r' || (byte == b'\n' && !self.after_carriage_return) {
                self.line += 1;
            }
            self.after_carriage_return = byte == b'\r';
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use futures_util::stream;
    use serde::Deserialize;
    use tokio_util::io::StreamReader;

    use super::CsvReader;

    /// A file that the browser and the server read the same way.
    #[derive(Deserialize)]
    struct Case {
        name: String,
        text: String,
        delimiter: char,
        records: Vec<Vec<String>>,
        /// The line on which each record starts.
        lines: Vec<u64>,
    }

    /// Reads a file that arrives in pieces of `size` bytes.
    async fn read(text: &[u8], delimiter: u8, size: usize) -> (Vec<Vec<String>>, Vec<u64>) {
        let pieces: Vec<_> = text
            .chunks(size)
            .map(|piece| Ok::<_, std::io::Error>(Bytes::copy_from_slice(piece)))
            .collect();
        let file = StreamReader::new(stream::iter(pieces));
        let mut reader = CsvReader::open(file, delimiter).await.expect("a file");
        let (mut records, mut lines) = (Vec::new(), Vec::new());
        while let Some(record) = reader.next().await.expect("a record") {
            let values = (0..).map_while(|index| record.get(index));
            records.push(
                values
                    .map(|value| String::from_utf8(value.to_vec()).expect("UTF-8"))
                    .collect(),
            );
            lines.push(record.line);
        }
        assert!(reader.next().await.expect("the end").is_none());
        (records, lines)
    }

    #[tokio::test]
    async fn the_cases_read_the_same_in_pieces_of_every_size() {
        let cases: Vec<Case> =
            serde_json::from_str(include_str!("../../tests/fixtures/csv.json")).expect("the cases");
        for case in cases {
            let delimiter = u8::try_from(case.delimiter).expect("an ASCII delimiter");
            for size in 1..=case.text.len().max(1) {
                let (records, lines) = read(case.text.as_bytes(), delimiter, size).await;
                let place = format!("{} in pieces of {size}", case.name);
                assert_eq!(records, case.records, "{place}");
                assert_eq!(lines, case.lines, "{place}");
            }
        }
    }

    #[tokio::test]
    async fn long_records_and_values_pass() {
        let long = "x".repeat(100_000);
        let wide = vec!["1"; 5_000].join(",");
        let (records, lines) = read(format!("{long}\n{wide}\n").as_bytes(), b',', 8_192).await;
        assert_eq!(records[0], [long]);
        assert_eq!(records[1].len(), 5_000);
        assert_eq!(lines, [1, 2]);
    }
}
