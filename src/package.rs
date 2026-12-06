//! Shamela 4 book package (`.zip`) and `master.db` catalog reader.
//!
//! A Shamela 4 book package (`ID-MAJOR-MINOR.zip`) contains:
//! - `ID-MAJOR-MINOR.sqlite`: `page(id, part, page, number, services)` for page
//!   metadata and `title(id, page, parent)` for the table of contents tree.
//! - `page/`: Lucene index of page bodies (`id = "BOOK-PAGE"`, `body`, and
//!   optionally `foot`).
//! - `title/`: Lucene index of heading texts (`id = "BOOK-TITLE"`, `body`).
//! - Optional `catalog-entry.json` (see [`add_entry`]) providing book metadata
//!   not stored in the package itself.
//!
//! Archives are read in memory without extracting files to disk, and their
//! SQLite databases with the crate's own reader, which runs no SQL.
use crate::{
    book::levels_from_parents,
    lucene,
    sqlite::{self, Affinity, Value},
    text, Book, Error, Heading, Page, Result,
};
use std::ops::ControlFlow;
use std::{collections::HashMap, io::Read, path::Path};

/// Filename for an embedded catalog entry inside a book package.
pub const ENTRY_FILE: &str = "catalog-entry.json";

/// Maximum total uncompressed size allowed for a book package.
pub const MAX_UNPACKED: u64 = 2 << 30;

/// Parsed identifier from a package filename (`ID-MAJOR-MINOR.zip`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackageName {
    /// Shamela book ID.
    pub id: u32,
    pub major: u32,
    pub minor: u32,
}

impl PackageName {
    /// Parses a package filename or path such as `708-1-0.zip`.
    pub fn parse(file_name: &str) -> Option<Self> {
        let stem = file_name.rsplit(['/', '\\']).next()?;
        let stem = stem.split('.').next()?;
        let mut parts = stem.split('-').map(|p| p.parse::<u32>().ok());
        let name = Self {
            id: parts.next()??,
            major: parts.next()??,
            minor: parts.next()??,
        };
        parts.next().is_none().then_some(name)
    }
    /// Formats the package filename as `ID-MAJOR-MINOR.zip`.
    pub fn file_name(&self) -> String {
        format!("{}-{}-{}.zip", self.id, self.major, self.minor)
    }
}

/// Reads a Shamela 4 book package from disk.
///
/// If `entry` is provided, its metadata (title, authors, card, category) is
/// applied to the returned [`Book`]; otherwise, an embedded
/// `catalog-entry.json` is used if present.
pub fn read(path: impl AsRef<Path>, entry: Option<&CatalogBook>) -> Result<Book> {
    let path = path.as_ref();
    let file = std::fs::File::open(path)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(PackageName::parse);
    read_from(file, name.map(|n| n.id), entry)
}

/// Reads a Shamela 4 book package from an in-memory byte slice.
pub fn read_bytes(bytes: &[u8], entry: Option<&CatalogBook>) -> Result<Book> {
    read_from(std::io::Cursor::new(bytes), None, entry)
}

fn zip_error(e: zip::result::ZipError) -> Error {
    match e {
        zip::result::ZipError::Io(e) => Error::Io(e),
        other => Error::Format(format!("Book package: {other}")),
    }
}

fn read_from<R: Read + std::io::Seek>(
    source: R,
    id: Option<u32>,
    entry: Option<&CatalogBook>,
) -> Result<Book> {
    let mut archive = zip::ZipArchive::new(source).map_err(zip_error)?;
    let mut sqlite: Option<(String, Vec<u8>)> = None;
    let mut carried: Option<CatalogBook> = None;
    let mut pages = Vec::new();
    let mut titles = Vec::new();
    let mut unpacked = 0u64;
    for index in 0..archive.len() {
        let mut file = archive.by_index(index).map_err(zip_error)?;
        if !file.is_file() || file.is_symlink() {
            continue;
        }
        let name = file.name().map_err(zip_error)?.replace('\\', "/");
        let mut parts = name.rsplit('/');
        let leaf = parts.next().unwrap_or_default().to_owned();
        let parent = parts.next().unwrap_or_default();
        // Declared sizes are summed upfront and enforced per entry below.
        unpacked = unpacked.saturating_add(file.size());
        if unpacked > MAX_UNPACKED {
            return Err(Error::Format(
                "Book package unpacks to too much data".into(),
            ));
        }
        if leaf == ENTRY_FILE && parent.is_empty() && entry.is_none() && file.size() < 1 << 20 {
            let mut bytes = Vec::new();
            file.by_ref().take(1 << 20).read_to_end(&mut bytes)?;
            carried = serde_json::from_slice(&bytes).ok();
            continue;
        }
        let target = if leaf.ends_with(".sqlite") && sqlite.is_none() {
            0
        } else if parent == "page" && lucene::wanted(&leaf) {
            1
        } else if parent == "title" && lucene::wanted(&leaf) {
            2
        } else {
            continue;
        };
        let declared = file.size();
        let mut bytes = Vec::with_capacity(declared.min(1 << 26) as usize);
        // Never more than the declared size, whatever the zip reader does.
        file.by_ref()
            .take(declared.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(Error::Io)?;
        if bytes.len() as u64 > declared {
            return Err(Error::Format(
                "Book package holds more than it declares".into(),
            ));
        }
        match target {
            0 => sqlite = Some((leaf, bytes)),
            1 => pages.push((leaf, bytes)),
            _ => titles.push((leaf, bytes)),
        }
    }
    let (sqlite_name, sqlite) =
        sqlite.ok_or_else(|| Error::Format("Book package has no .sqlite file".into()))?;
    if pages.is_empty() {
        return Err(Error::Format("Book package has no page index".into()));
    }
    let entry = entry.or(carried.as_ref());
    // The package's own database names the book, unlike a file that may
    // have been renamed.
    let id = PackageName::parse(&sqlite_name)
        .map(|n| n.id)
        .or(entry.map(|e| e.id))
        .or(id);
    assemble(
        &sqlite,
        lucene::documents_of(lucene::segments_in(pages)?)?,
        lucene::documents_of(lucene::segments_in(titles)?)?,
        id,
        entry,
    )
}

/// Extracts the local ID from a `"BOOK-LOCAL"` document ID, checking book ownership if known.
fn local_id(document: &lucene::Document, book: Option<u32>) -> Option<u32> {
    let id = document.text("id")?;
    let (owner, local) = id.split_once('-')?;
    if let Some(book) = book {
        if owner.parse::<u32>().ok()? != book {
            return None;
        }
    }
    local.parse().ok()
}

/// Hands each row of a table, holding the given columns, to `row`.
fn each_row(
    db: &sqlite::Database,
    table: &str,
    columns: &[&str],
    row: impl FnMut(&[Value<'_>]),
) -> std::result::Result<(), String> {
    db.for_each(&db.table(table)?, columns, row)
}

// Typed reads of a column. NULL is `Some(None)`; a value of another type, or
// out of range, is `None`, and the row it is in is skipped.

fn optional_i64(value: &Value) -> Option<Option<i64>> {
    match value {
        Value::Null => Some(None),
        Value::Integer(n) => Some(Some(*n)),
        _ => None,
    }
}

fn optional_u32(value: &Value) -> Option<Option<u32>> {
    optional_i64(value)?.map(u32::try_from).transpose().ok()
}

fn optional_text<'v>(value: &'v Value) -> Option<Option<&'v str>> {
    match value {
        Value::Null => Some(None),
        Value::Text(t) => Some(Some(t)),
        _ => None,
    }
}

/// A row of the `page` table: id, part, and printed page number.
fn page_row(row: &[Value]) -> Option<(u32, Option<String>, Option<u32>)> {
    let [id, part, page] = row else {
        return None;
    };
    let part = match part {
        Value::Text(t) => Some(t.to_string()),
        Value::Integer(n) => Some(n.to_string()),
        _ => None,
    };
    Some((
        optional_u32(id)??,
        part.filter(|p| !p.is_empty() && p != "0"),
        optional_i64(page)?
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0),
    ))
}

/// A row of the `title` table: id, page, and parent.
fn title_row(row: &[Value]) -> Option<(u32, u32, u32)> {
    let [id, page, parent] = row else {
        return None;
    };
    Some((
        optional_u32(id)??,
        optional_u32(page)?.unwrap_or(0),
        optional_u32(parent)?.unwrap_or(0),
    ))
}

/// Whether `hidden IS NULL OR hidden = 0` holds, comparing as SQLite does
/// for a column of this affinity.
fn visible(hidden: &Value, affinity: Affinity) -> bool {
    match hidden {
        Value::Null | Value::Integer(0) => true,
        Value::Real(r) => *r == 0.0,
        Value::Text(t) => affinity == Affinity::Text && t == "0",
        _ => false,
    }
}

fn assemble(
    sqlite: &[u8],
    page_documents: Vec<lucene::Document>,
    title_documents: Vec<lucene::Document>,
    id: Option<u32>,
    entry: Option<&CatalogBook>,
) -> Result<Book> {
    let error = |e: String| Error::Format(format!("Book database: {e}"));
    let db = sqlite::Database::new(sqlite).map_err(error)?;
    // Sorted by id further down, once pages missing from the table are added.
    let mut layout: Vec<(u32, Option<String>, Option<u32>)> = Vec::new();
    each_row(&db, "page", &["id", "part", "page"], |row| {
        layout.extend(page_row(row));
    })
    .map_err(error)?;
    let mut tree: Vec<(u32, u32, u32)> = Vec::new();
    each_row(&db, "title", &["id", "page", "parent"], |row| {
        tree.extend(title_row(row));
    })
    .map_err(error)?;
    tree.sort_by_key(|title| title.0);
    // A title listed twice is one heading: its text is not copied again.
    tree.dedup_by_key(|title| title.0);

    let title_text: HashMap<u32, String> = title_documents
        .iter()
        .filter_map(|d| Some((local_id(d, id)?, d.text("body")?.to_owned())))
        .collect();
    let levels = levels_from_parents(
        &tree
            .iter()
            .map(|&(id, _, parent)| (id, parent))
            .collect::<Vec<_>>(),
    );
    let mut headings: Vec<Heading> = tree
        .iter()
        .zip(levels)
        .filter_map(|(&(title, page, _), level)| {
            let text = text::heading(title_text.get(&title)?);
            (!text.is_empty()).then_some(Heading {
                id: title,
                page,
                level,
                text,
            })
        })
        .collect();
    headings.sort_by_key(|h| (h.page, h.id));
    let heading_index: HashMap<u32, usize> = headings
        .iter()
        .enumerate()
        .map(|(i, h)| (h.id, i))
        .collect();

    // Each page's text and, in some books, its footnotes kept apart.
    let mut texts: HashMap<u32, (&str, Option<&str>)> = HashMap::new();
    for document in &page_documents {
        let Some(page) = local_id(document, id) else {
            continue;
        };
        let body = document.text("body").unwrap_or_default();
        texts.insert(page, (body, document.text("foot")));
    }
    // Pages the database does not list still belong to the book.
    let listed: std::collections::HashSet<u32> = layout.iter().map(|l| l.0).collect();
    layout.extend(
        texts
            .keys()
            .filter(|p| !listed.contains(p))
            .map(|&p| (p, None, None)),
    );
    layout.sort_by_key(|l| l.0);

    let pages: Vec<Page> = layout
        .into_iter()
        .map(|(page, part, number)| {
            let (body, foot) = texts.remove(&page).unwrap_or_default();
            let (paragraphs, mut footnotes) =
                text::parse_page(body, &|toc| heading_index.get(&toc).copied());
            footnotes.extend(foot.map(text::footnotes).unwrap_or_default());
            Page {
                id: page,
                part,
                number,
                paragraphs,
                footnotes,
            }
        })
        .collect();
    if pages.iter().all(|p| p.paragraphs.is_empty()) {
        return Err(Error::Format("Book package has no text".into()));
    }
    let mut book = Book {
        id,
        pages,
        headings,
        ..Default::default()
    };
    if let Some(entry) = entry {
        book.title = entry.name.clone();
        book.authors = entry.authors.iter().map(|a| a.name.clone()).collect();
        book.card = entry.card.clone();
        book.category = entry.category.clone();
        book.death_hijri = entry.authors.first().and_then(|a| a.death);
    }
    book.anchor_headings();
    Ok(book)
}

/// An author entry in the Shamela 4 catalog.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CatalogAuthor {
    /// Shamela author ID.
    pub id: u32,
    pub name: String,
    /// Hijri death year (`None` if living or unknown).
    pub death: Option<i32>,
}

/// A book entry in the Shamela 4 catalog.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CatalogBook {
    /// Shamela book ID.
    pub id: u32,
    /// Book title.
    pub name: String,
    /// Category name (`قسم`), if present.
    pub category: Option<String>,
    /// Authors, with the primary author first.
    pub authors: Vec<CatalogAuthor>,
    /// Server package major version.
    pub major: u32,
    /// Server package minor version.
    pub minor: u32,
    /// Whether page numbers correspond to a printed edition.
    pub printed: bool,
    /// Bibliographic card, populated by [`Catalog::read_cards`].
    pub card: Option<String>,
}

impl CatalogBook {
    /// Returns the [`PackageName`] for this book's current server version.
    pub fn package(&self) -> PackageName {
        PackageName {
            id: self.id,
            major: self.major,
            minor: self.minor,
        }
    }
}

/// Reads the embedded `catalog-entry.json` from a book package, if present.
pub fn read_entry(path: impl AsRef<Path>) -> Result<Option<CatalogBook>> {
    let mut archive = zip::ZipArchive::new(std::fs::File::open(path)?).map_err(zip_error)?;
    let file = match archive.by_name(ENTRY_FILE) {
        Ok(file) => file,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(e) => return Err(zip_error(e)),
    };
    let mut bytes = Vec::new();
    file.take(1 << 20).read_to_end(&mut bytes)?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| Error::Format(format!("Catalog entry: {e}")))
}

/// Embeds `entry` as `catalog-entry.json` in the package at `path`, replacing any existing entry.
pub fn add_entry(path: impl AsRef<Path>, entry: &CatalogBook) -> Result<()> {
    let path = path.as_ref();
    let json = serde_json::to_vec_pretty(entry).map_err(|e| Error::Format(e.to_string()))?;
    let mut archive = zip::ZipArchive::new(std::fs::File::open(path)?).map_err(zip_error)?;
    // The package is copied with the new entry and the copy renamed over it,
    // so a crash leaves either the old package or the new one, never half of
    // one. Zip archives cannot drop a file in place anyway.
    let (file, temporary) = create_temporary(path)?;
    let copied = copy_with_entry(&mut archive, file, &json);
    // Windows cannot replace a file that is still open.
    drop(archive);
    if let Err(e) = copied.and_then(|()| Ok(std::fs::rename(&temporary, path)?)) {
        let _ = std::fs::remove_file(&temporary);
        return Err(e);
    }
    Ok(())
}

/// A new file next to `path`, with a name no other call is using. It is
/// created with `create_new`, which never opens an existing file or follows
/// a symbolic link put in its place.
fn create_temporary(path: &Path) -> Result<(std::fs::File, std::path::PathBuf)> {
    static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut last = None;
    for _ in 0..100 {
        let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".{}-{call}.partial", std::process::id()));
        let name = std::path::PathBuf::from(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&name)
        {
            Ok(file) => return Ok((file, name)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e.into()),
        }
    }
    Err(last.map_or_else(|| Error::Format("no temporary file".into()), Error::Io))
}

/// Copies `archive` to `to` while replacing `catalog-entry.json` with `json`.
fn copy_with_entry(
    archive: &mut zip::ZipArchive<std::fs::File>,
    to: std::fs::File,
    json: &[u8],
) -> Result<()> {
    let mut writer = zip::ZipWriter::new(to);
    for index in 0..archive.len() {
        let file = archive.by_index_raw(index).map_err(zip_error)?;
        if file.name_raw() != ENTRY_FILE.as_bytes() {
            writer.raw_copy_file(file).map_err(zip_error)?;
        }
    }
    write_entry(&mut writer, json)?;
    writer.finish().map_err(zip_error)?;
    Ok(())
}

fn write_entry<W: std::io::Write + std::io::Seek>(
    writer: &mut zip::ZipWriter<W>,
    json: &[u8],
) -> Result<()> {
    use std::io::Write;
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    writer.start_file(ENTRY_FILE, options).map_err(zip_error)?;
    writer.write_all(json)?;
    Ok(())
}

/// Maximum decompressed size allowed when reading a compact catalog.
const MAX_COMPACT: usize = 256 << 20;

#[derive(serde::Serialize, serde::Deserialize)]
struct Compact {
    version: Option<u32>,
    categories: Vec<String>,
    authors: Vec<CatalogAuthor>,
    books: Vec<CompactBook>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CompactBook {
    id: u32,
    name: String,
    /// An index into the categories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    category: Option<usize>,
    authors: Vec<u32>,
    major: u32,
    minor: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    printed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    card: Option<String>,
}

/// What a catalog may hold, in bytes, for a source of `size` bytes: books
/// copy their category's and authors' names, so a small hostile source could
/// otherwise name one long author a million times over.
fn catalog_budget(size: usize) -> usize {
    size.saturating_mul(4).saturating_add(64 << 20)
}

/// The bytes a catalog book holds.
fn held(book: &CatalogBook) -> usize {
    std::mem::size_of::<CatalogBook>()
        + book.name.len()
        + book.category.as_ref().map_or(0, String::len)
        + book.card.as_ref().map_or(0, String::len)
        + book
            .authors
            .iter()
            .map(|a| std::mem::size_of::<CatalogAuthor>() + a.name.len())
            .sum::<usize>()
}

/// Shamela 4 catalog loaded from `master.db` or a compact archive.
#[derive(Clone, Debug, Default)]
pub struct Catalog {
    books: Vec<CatalogBook>,
    /// Categories in Shamela's display order.
    pub categories: Vec<String>,
    /// Catalog version from `master.db`, if present.
    pub version: Option<u32>,
    /// Normalized search keys for titles and authors, built lazily on first search.
    keys: std::sync::OnceLock<Vec<(String, String)>>,
}

impl Catalog {
    /// Reads a `master.db` catalog file. Changes Shamela has not yet moved
    /// from a `-wal` file into it are not seen; Shamela does not use one.
    pub fn open(master_db: impl AsRef<Path>) -> Result<Self> {
        let too_large = || Error::Format("Catalog: larger than 2 GiB".into());
        let file = std::fs::File::open(master_db.as_ref())?;
        let size = file.metadata()?.len();
        if size > MAX_UNPACKED {
            return Err(too_large());
        }
        // The size only guides the first allocation; the read itself is capped.
        let mut bytes = Vec::with_capacity(size.min(256 << 20) as usize + 1);
        file.take(MAX_UNPACKED + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_UNPACKED {
            return Err(too_large());
        }
        Self::from_bytes(&bytes)
    }

    /// Loads a `master.db` catalog from an in-memory byte slice.
    pub fn from_bytes(master_db: &[u8]) -> Result<Self> {
        let error = |e: String| Error::Format(format!("Catalog: {e}"));
        let db = sqlite::Database::new(master_db).map_err(error)?;
        let each = |table: &str, columns: &[&str], row: &mut dyn FnMut(&[Value<'_>])| {
            each_row(&db, table, columns, row).map_err(error)
        };

        let mut categories: Vec<(u32, String, i64)> = Vec::new();
        each(
            "category",
            &["category_id", "category_name", "category_order"],
            &mut |row| {
                let [id, name, order] = row else {
                    return;
                };
                let category = || {
                    Some((
                        optional_u32(id)??,
                        optional_text(name)??.to_owned(),
                        optional_i64(order)?.unwrap_or(0),
                    ))
                };
                categories.extend(category());
            },
        )?;
        categories.sort_by_key(|c| (c.2, c.0));
        let category_names: HashMap<u32, &str> = categories
            .iter()
            .map(|(id, name, _)| (*id, name.as_str()))
            .collect();
        let mut authors: HashMap<u32, CatalogAuthor> = HashMap::new();
        each(
            "author",
            &["author_id", "author_name", "death_number"],
            &mut |row| {
                let [id, name, death] = row else {
                    return;
                };
                let author = || {
                    Some(CatalogAuthor {
                        id: optional_u32(id)??,
                        name: optional_text(name)?.unwrap_or_default().to_owned(),
                        death: optional_i64(death)?
                            .and_then(|d| i32::try_from(d).ok())
                            .filter(|d| *d > 0 && *d < 99999),
                    })
                };
                // A later row with the same id wins.
                if let Some(author) = author() {
                    authors.insert(author.id, author);
                }
            },
        )?;

        let book_table = db.table("book").map_err(error)?;
        let hidden = book_table.affinity("hidden").unwrap_or(Affinity::Blob);
        let columns = [
            "book_id",
            "book_name",
            "book_category",
            "authors",
            "main_author",
            "printed",
            "major_online",
            "minor_online",
            "hidden",
        ];
        let mut budget = catalog_budget(master_db.len());
        let mut over_budget = false;
        let mut listed = std::collections::HashSet::new();
        let mut books: Vec<CatalogBook> = Vec::new();
        db.try_for_each(&book_table, &columns, |row| {
            let [id, name, category, author_ids, main, printed, major, minor, hidden_value] = row
            else {
                return ControlFlow::Continue(());
            };
            if !visible(hidden_value, hidden) {
                return ControlFlow::Continue(());
            }
            let mut book = || {
                let main = optional_u32(main)?;
                // The main author first, then the others in order, each once.
                listed.clear();
                let mut list = Vec::new();
                let mut add = |a: u32| {
                    if listed.insert(a) {
                        list.extend(authors.get(&a).cloned());
                    }
                };
                main.map(&mut add);
                match author_ids {
                    Value::Text(t) => t
                        .split(|c: char| !c.is_ascii_digit())
                        .filter_map(|s| s.parse().ok())
                        .for_each(&mut add),
                    Value::Integer(n) => u32::try_from(*n).ok().map_or((), &mut add),
                    _ => {}
                }
                Some(CatalogBook {
                    id: optional_u32(id)??,
                    name: optional_text(name)?.unwrap_or_default().trim().to_owned(),
                    category: optional_u32(category)?
                        .and_then(|c| category_names.get(&c).map(|&n| n.to_owned())),
                    authors: list,
                    major: optional_u32(major)?.unwrap_or(0),
                    minor: optional_u32(minor)?.unwrap_or(0),
                    printed: optional_i64(printed)?.unwrap_or(0) == 1,
                    card: None,
                })
            };
            let Some(book) = book() else {
                return ControlFlow::Continue(());
            };
            match budget.checked_sub(held(&book)) {
                Some(left) => {
                    budget = left;
                    books.push(book);
                    ControlFlow::Continue(())
                }
                None => {
                    over_budget = true;
                    ControlFlow::Break(())
                }
            }
        })
        .map_err(error)?;
        if over_budget {
            return Err(error(
                "the books repeat more text than the file holds".into(),
            ));
        }
        books.sort_by_key(|b| b.id);

        // Like `SELECT value FROM version WHERE key = 'master'`: no row, or
        // a value that is not a number, is no version.
        let mut version = None;
        if let Ok(table) = db.table("version") {
            let _ = db.try_for_each(&table, &["key", "value"], |row| match row {
                [Value::Text(key), value] if key == "master" => {
                    version = optional_u32(value).flatten();
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            });
        }
        Ok(Self {
            books,
            categories: categories.into_iter().map(|c| c.1).collect(),
            version,
            keys: Default::default(),
        })
    }

    /// Populates bibliographic cards from Shamela 4's `store/book` Lucene index.
    pub fn read_cards(&mut self, book_index: impl AsRef<Path>) -> Result<()> {
        let mut cards: HashMap<u32, String> = HashMap::new();
        for document in lucene::read_documents(book_index.as_ref())? {
            let (Some(id), Some(card)) = (
                document.text("id").and_then(|id| id.parse().ok()),
                document.text("body_store"),
            ) else {
                continue;
            };
            cards.insert(id, card.replace("\r\n", "\n").replace('\r', "\n"));
        }
        for book in &mut self.books {
            book.card = cards.remove(&book.id);
        }
        Ok(())
    }

    /// Serializes the catalog into DEFLATE-compressed JSON with deduplicated authors.
    pub fn to_compact(&self) -> Vec<u8> {
        let mut authors: Vec<CatalogAuthor> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for author in self.books.iter().flat_map(|b| &b.authors) {
            if seen.insert(author.id) {
                authors.push(author.clone());
            }
        }
        authors.sort_by_key(|a| a.id);
        let compact = Compact {
            version: self.version,
            categories: self.categories.clone(),
            authors,
            books: self
                .books
                .iter()
                .map(|book| CompactBook {
                    id: book.id,
                    name: book.name.clone(),
                    category: book
                        .category
                        .as_ref()
                        .and_then(|c| self.categories.iter().position(|n| n == c)),
                    authors: book.authors.iter().map(|a| a.id).collect(),
                    major: book.major,
                    minor: book.minor,
                    printed: book.printed,
                    card: book.card.clone(),
                })
                .collect(),
        };
        let json = serde_json::to_vec(&compact).expect("a catalog always serializes");
        miniz_oxide::deflate::compress_to_vec(&json, 10)
    }

    /// Deserializes a catalog produced by [`Catalog::to_compact`].
    pub fn from_compact(bytes: &[u8]) -> Result<Self> {
        let json = miniz_oxide::inflate::decompress_to_vec_with_limit(bytes, MAX_COMPACT)
            .map_err(|e| Error::Format(format!("Compact catalog: {e}")))?;
        let compact: Compact = serde_json::from_slice(&json)
            .map_err(|e| Error::Format(format!("Compact catalog: {e}")))?;
        let authors: HashMap<u32, &CatalogAuthor> =
            compact.authors.iter().map(|a| (a.id, a)).collect();
        let mut budget = catalog_budget(json.len());
        let mut listed = std::collections::HashSet::new();
        let mut books: Vec<CatalogBook> = Vec::with_capacity(compact.books.len());
        for book in compact.books {
            listed.clear();
            let book = CatalogBook {
                id: book.id,
                name: book.name,
                category: book
                    .category
                    .and_then(|c| compact.categories.get(c).cloned()),
                authors: book
                    .authors
                    .iter()
                    .filter(|&&a| listed.insert(a))
                    .filter_map(|a| authors.get(a).map(|&a| a.clone()))
                    .collect(),
                major: book.major,
                minor: book.minor,
                printed: book.printed,
                card: book.card,
            };
            budget = budget.checked_sub(held(&book)).ok_or_else(|| {
                Error::Format("Compact catalog: the books repeat more text than it holds".into())
            })?;
            books.push(book);
        }
        books.sort_by_key(|b| b.id);
        Ok(Self {
            books,
            categories: compact.categories,
            version: compact.version,
            keys: Default::default(),
        })
    }

    /// Returns all non-hidden books sorted by ID.
    pub fn books(&self) -> &[CatalogBook] {
        &self.books
    }

    /// Looks up a book by ID.
    pub fn book(&self, id: u32) -> Option<&CatalogBook> {
        self.books
            .binary_search_by_key(&id, |b| b.id)
            .ok()
            .map(|i| &self.books[i])
    }

    /// Searches books by title and author using normalized Arabic matching
    /// (ignoring diacritics and alef/yeh/teh marbuta variants).
    ///
    /// Every whitespace-separated word in `query` must match either the title or
    /// an author name. Title matches are ranked ahead of author matches.
    pub fn search<'a>(&'a self, query: &str, category: Option<&str>) -> Vec<&'a CatalogBook> {
        let words: Vec<String> = query
            .split_whitespace()
            .map(text::match_key)
            .filter(|w| !w.is_empty())
            .collect();
        let keys = self.keys.get_or_init(|| {
            self.books
                .iter()
                .map(|book| {
                    let authors = book.authors.iter().map(|a| text::match_key(&a.name));
                    (
                        text::match_key(&book.name),
                        authors.collect::<Vec<_>>().join(" "),
                    )
                })
                .collect()
        });
        let mut found: Vec<(u8, &CatalogBook)> = self
            .books
            .iter()
            .zip(keys)
            .filter(|(b, _)| category.is_none_or(|c| b.category.as_deref() == Some(c)))
            .filter_map(|(book, (title, authors))| {
                if words.is_empty() {
                    return Some((0, book));
                }
                let mut in_title = true;
                for word in &words {
                    if !title.contains(word.as_str()) {
                        in_title = false;
                        if !authors.contains(word.as_str()) {
                            return None;
                        }
                    }
                }
                Some((if in_title { 0 } else { 1 }, book))
            })
            .collect();
        found.sort_by_key(|(rank, book)| (*rank, book.name.chars().count()));
        found.into_iter().map(|(_, b)| b).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_carry_their_entry() {
        let dir = std::env::temp_dir().join(format!("shamela-entry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1-1-0.zip");
        let mut writer = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        writer
            .start_file("1-1-0.sqlite", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.finish().unwrap();
        assert_eq!(read_entry(&path).unwrap(), None);
        let mut entry = CatalogBook {
            id: 1,
            name: "كتاب".into(),
            ..Default::default()
        };
        add_entry(&path, &entry).unwrap();
        entry.name = "كتاب آخر".into();
        add_entry(&path, &entry).unwrap();
        assert_eq!(read_entry(&path).unwrap(), Some(entry));
        let archive = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        assert_eq!(archive.len(), 2, "the old entry was replaced, not kept");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn compact_catalogs_round_trip() {
        let author = |id, name: &str| CatalogAuthor {
            id,
            name: name.into(),
            death: Some(id as i32),
        };
        let catalog = Catalog {
            books: vec![
                CatalogBook {
                    id: 2,
                    name: "الثاني".into(),
                    category: Some("الفقه".into()),
                    authors: vec![author(7, "زيد"), author(3, "عمرو")],
                    major: 1,
                    minor: 4,
                    printed: true,
                    card: Some("الكتاب: الثاني".into()),
                },
                CatalogBook {
                    id: 9,
                    name: "التاسع".into(),
                    authors: vec![author(3, "عمرو")],
                    ..Default::default()
                },
            ],
            categories: vec!["العقيدة".into(), "الفقه".into()],
            version: Some(1284),
            keys: Default::default(),
        };
        let read = Catalog::from_compact(&catalog.to_compact()).unwrap();
        assert_eq!(read.books, catalog.books);
        assert_eq!(read.categories, catalog.categories);
        assert_eq!(read.version, Some(1284));
        assert!(Catalog::from_compact(b"not a catalog").is_err());
    }

    #[test]
    fn package_names() {
        let name = PackageName::parse("/x/708-1-0.zip").unwrap();
        assert_eq!(
            name,
            PackageName {
                id: 708,
                major: 1,
                minor: 0
            }
        );
        assert_eq!(name.file_name(), "708-1-0.zip");
        assert_eq!(PackageName::parse("708.zip"), None);
        assert_eq!(PackageName::parse("708-1-0-2.zip"), None);
    }

    /// `visible` must agree with SQLite's `hidden IS NULL OR hidden = 0`,
    /// whatever the column's declared type.
    #[test]
    fn hidden_books_are_filtered_as_sqlite_filters_them() {
        let values =
            "NULL, 0, 1, -1, 0.0, -0.0, 0.5, '0', '00', ' 0', '0.0', '', 'x', X'', X'00', 1e-300";
        for declared in ["", "INTEGER", "TEXT", "REAL", "NUMERIC", "BLOB", "BOOLEAN"] {
            let mut db = rusqlite::Connection::open_in_memory().unwrap();
            db.execute_batch(&format!("CREATE TABLE t(hidden {declared})"))
                .unwrap();
            for value in values.split(", ") {
                db.execute_batch(&format!("INSERT INTO t VALUES ({value})"))
                    .unwrap();
            }
            let expected: Vec<i64> = db
                .prepare("SELECT rowid FROM t WHERE hidden IS NULL OR hidden = 0")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            let file = db.serialize(rusqlite::MAIN_DB).unwrap().to_vec();
            let db = sqlite::Database::new(&file).unwrap();
            let table = db.table("t").unwrap();
            let affinity = table.affinity("hidden").unwrap();
            let mut actual: Vec<i64> = Vec::new();
            let mut rowid = 0;
            db.for_each(&table, &["hidden"], |row| {
                rowid += 1;
                if visible(&row[0], affinity) {
                    actual.push(rowid);
                }
            })
            .unwrap();
            assert_eq!(actual, expected, "hidden {declared}");
        }
    }
}
