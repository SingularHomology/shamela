//! Shamela 3 `.bok` reader (Microsoft Access Jet 3 / Jet 4 databases).
//!
//! A `.bok` file typically contains three tables:
//! - `Main`: book metadata (`BkId`, `Bk`, `Betaka`, `Auth`, `AuthInf`, `cat`,
//!   `HigriD`, etc.).
//! - `b<BkId>`: pages (`id`, `nass`, `part`, `page`, and `sora`/`aya` for
//!   tafsir books).
//! - `t<BkId>`: table of contents (`id` referencing the page id, `tit`, `lvl`).
//!
//! Tables are matched by column names as a fallback when exported or merged
//! files rename them.
use crate::{text, Book, Error, Heading, Page, Result};
use jetdb::{FileError, PageReader, TableDef, TableRows, Value};
use std::{collections::HashMap, path::Path};

impl From<FileError> for Error {
    fn from(e: FileError) -> Self {
        match e {
            FileError::Io(e) => Error::Io(e),
            other => Error::Format(format!("Access database: {other}")),
        }
    }
}

/// Reads a `.bok` file from disk.
pub fn read(path: impl AsRef<Path>) -> Result<Book> {
    let mut reader = PageReader::open(path)?;
    read_from(&mut reader)
}

/// Reads a `.bok` file from an in-memory byte buffer.
pub fn read_bytes(bytes: Vec<u8>) -> Result<Book> {
    let mut reader = PageReader::open_reader(std::io::Cursor::new(bytes))?;
    read_from(&mut reader)
}

fn read_from(reader: &mut PageReader) -> Result<Book> {
    let catalog = jetdb::read_catalog(reader)?;
    let mut tables = Vec::new();
    for entry in catalog
        .iter()
        .filter(|e| e.object_type == jetdb::ObjectType::Table && !e.name.starts_with("MSys"))
    {
        if let Ok(def) = jetdb::read_table_def(reader, &entry.name, entry.table_page) {
            tables.push(def);
        }
    }
    let find = |wanted: &[&str], prefix: char| {
        let matching: Vec<&TableDef> = tables
            .iter()
            .filter(|t| wanted.iter().all(|w| column(t, w).is_some()))
            .collect();
        // Prefer `b123` over a stray copy when a file holds both.
        matching
            .iter()
            .find(|t| {
                let mut name = t.name.chars();
                name.next().is_some_and(|c| c.eq_ignore_ascii_case(&prefix))
                    && name.as_str().chars().all(|c| c.is_ascii_digit())
            })
            .or(matching.first())
            .copied()
    };
    let pages_table = find(&["nass", "id"], 'b')
        .ok_or_else(|| Error::Format("This .bok file has no page table".into()))?;
    let titles_table = find(&["tit", "id"], 't');
    let main_table = tables
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case("Main"))
        .or_else(|| {
            tables
                .iter()
                .find(|t| column(t, "Bk").is_some() && column(t, "Betaka").is_some())
        });

    let mut book = Book::default();
    if let Some(main) = main_table {
        if let Some(row) = rows(
            reader,
            main,
            &["BkId", "Bk", "Betaka", "Auth", "cat", "HigriD"],
        )?
        .into_iter()
        .next()
        {
            book.id = int(&row[0]).and_then(|id| u32::try_from(id).ok());
            book.title = string(&row[1]).unwrap_or_default();
            book.card = string(&row[2]).map(|card| card.replace("\r\n", "\n").replace('\r', "\n"));
            book.authors = string(&row[3]).into_iter().collect();
            book.category = string(&row[4]);
            book.death_hijri = int(&row[5])
                .and_then(|y| i32::try_from(y).ok())
                .filter(|y| *y > 0);
        }
    }
    if book.id.is_none() {
        book.id = pages_table
            .name
            .strip_prefix(['b', 'B'])
            .and_then(|id| id.parse().ok());
    }

    let mut headings: Vec<Heading> = Vec::new();
    if let Some(titles) = titles_table {
        for (order, row) in rows(reader, titles, &["id", "tit", "lvl"])?
            .into_iter()
            .enumerate()
        {
            let (Some(page), Some(title)) = (int(&row[0]), string(&row[1])) else {
                continue;
            };
            let title = text::heading(&title);
            if title.is_empty() {
                continue;
            }
            headings.push(Heading {
                id: order as u32 + 1,
                page: u32::try_from(page).unwrap_or(0),
                level: int(&row[2]).map_or(1, |l| l.clamp(1, 16) as u8),
                text: title,
            });
        }
    }
    // Stable, so headings on one page keep the file's order.
    headings.sort_by_key(|h| h.page);
    book.headings = headings;

    let mut pages: Vec<Page> = rows(reader, pages_table, &["id", "nass", "part", "page"])?
        .into_iter()
        .filter_map(|row| {
            let id = u32::try_from(int(&row[0])?).ok()?;
            let raw = string(&row[1]).unwrap_or_default();
            let (paragraphs, footnotes) = text::parse_page(&raw, &|_| None);
            Some(Page {
                id,
                part: string(&row[2]).filter(|p| !p.is_empty() && p != "0"),
                number: int(&row[3])
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| *n > 0),
                paragraphs,
                footnotes,
            })
        })
        .collect();
    pages.sort_by_key(|p| p.id);
    if pages.is_empty() {
        return Err(Error::Format("This .bok file has no pages".into()));
    }
    book.pages = pages;
    if book.title.is_empty() {
        book.title = book
            .card
            .as_deref()
            .and_then(|card| card.lines().find_map(|l| l.strip_prefix("الكتاب:")))
            .map(|t| t.trim().to_owned())
            .unwrap_or_default();
    }
    book.anchor_headings();
    Ok(book)
}

fn column(table: &TableDef, name: &str) -> Option<usize> {
    table
        .columns
        .iter()
        .position(|c| c.name.eq_ignore_ascii_case(name))
}

/// Reads the requested columns from every row, filling missing columns with `Null`.
fn rows(reader: &mut PageReader, table: &TableDef, names: &[&str]) -> Result<Vec<Vec<Value>>> {
    let indexes: Vec<Option<usize>> = names.iter().map(|n| column(table, n)).collect();
    let read: Vec<usize> = indexes.iter().flatten().copied().collect();
    let calculated = HashMap::new();
    let mut cursor = TableRows::new(table, &calculated).with_columns(&read);
    let mut out = Vec::new();
    while let Some(row) = cursor.next_row(reader)? {
        let mut values = row.values;
        out.push(
            indexes
                .iter()
                .map(|i| match i {
                    Some(i) => std::mem::replace(&mut values[*i], Value::Null),
                    None => Value::Null,
                })
                .collect(),
        );
    }
    cursor.warn_skipped(&table.name);
    Ok(out)
}

fn string(value: &Value) -> Option<String> {
    match value {
        Value::Text(text) => Some(text.trim().to_owned()).filter(|t| !t.is_empty()),
        Value::Null => None,
        Value::Byte(n) => Some(n.to_string()),
        Value::Int(n) => Some(n.to_string()),
        Value::Long(n) => Some(n.to_string()),
        Value::BigInt(n) => Some(n.to_string()),
        Value::Double(n) => Some(n.to_string()),
        _ => None,
    }
}

fn int(value: &Value) -> Option<i64> {
    match value {
        Value::Byte(n) => Some(i64::from(*n)),
        Value::Int(n) => Some(i64::from(*n)),
        Value::Long(n) => Some(i64::from(*n)),
        Value::BigInt(n) => Some(*n),
        Value::Double(n) if n.fract() == 0.0 => Some(*n as i64),
        Value::Float(n) if n.fract() == 0.0 => Some(*n as i64),
        Value::Text(text) => text.trim().parse().ok(),
        _ => None,
    }
}
