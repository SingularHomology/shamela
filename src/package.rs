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
//! Archives are read in memory without extracting files to disk.
use crate::{book::levels_from_parents, lucene, text, Book, Error, Heading, Page, Result};
use rusqlite::{Connection, OpenFlags};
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
        // The zip reader stops at an entry's declared size, so declared
        // sizes bound what is read.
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
        let mut bytes = Vec::with_capacity(file.size().min(1 << 26) as usize);
        file.by_ref()
            .take(MAX_UNPACKED)
            .read_to_end(&mut bytes)
            .map_err(Error::Io)?;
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

fn open_memory(bytes: &[u8]) -> Result<Connection> {
    let sql = |e: rusqlite::Error| Error::Format(format!("Book database: {e}"));
    let mut db = Connection::open_in_memory_with_flags(
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sql)?;
    harden(&db).map_err(sql)?;
    db.deserialize_read_exact(rusqlite::MAIN_DB, bytes, bytes.len(), true)
        .map_err(sql)?;
    Ok(db)
}

/// Configures SQLite defensive flags and disables views, triggers, and trusted schemas.
fn harden(db: &Connection) -> rusqlite::Result<()> {
    use rusqlite::config::DbConfig;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
    Ok(())
}

/// Collects rows, skipping individual type-conversion errors while propagating I/O or format errors.
fn rows<T>(rows: impl Iterator<Item = rusqlite::Result<T>>, what: &str) -> Result<Vec<T>> {
    let mut out = Vec::new();
    for row in rows {
        match row {
            Ok(row) => out.push(row),
            Err(
                rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::FromSqlConversionFailure(..)
                | rusqlite::Error::IntegralValueOutOfRange(..),
            ) => {}
            Err(e) => return Err(Error::Format(format!("{what}: {e}"))),
        }
    }
    Ok(out)
}

fn assemble(
    sqlite: &[u8],
    page_documents: Vec<lucene::Document>,
    title_documents: Vec<lucene::Document>,
    id: Option<u32>,
    entry: Option<&CatalogBook>,
) -> Result<Book> {
    let sql = |e: rusqlite::Error| Error::Format(format!("Book database: {e}"));
    let db = open_memory(sqlite)?;
    let mut layout: Vec<(u32, Option<String>, Option<u32>)> = rows(
        db.prepare("SELECT id, part, page FROM page ORDER BY id")
            .map_err(sql)?
            .query_map([], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, Option<rusqlite::types::Value>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })
            .map_err(sql)?,
        "Book database",
    )?
    .into_iter()
    .map(|(id, part, page)| {
        let part = part.and_then(|v| match v {
            rusqlite::types::Value::Text(t) => Some(t),
            rusqlite::types::Value::Integer(n) => Some(n.to_string()),
            _ => None,
        });
        (
            id,
            part.filter(|p| !p.is_empty() && p != "0"),
            page.and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0),
        )
    })
    .collect();
    let tree: Vec<(u32, u32, u32)> = rows(
        db.prepare("SELECT id, page, parent FROM title ORDER BY id")
            .map_err(sql)?
            .query_map([], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, Option<u32>>(1)?.unwrap_or(0),
                    row.get::<_, Option<u32>>(2)?.unwrap_or(0),
                ))
            })
            .map_err(sql)?,
        "Book database",
    )?;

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
    if archive.index_for_name(ENTRY_FILE).is_some() {
        // Zip archives cannot drop a file in place: copy the rest.
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(format!(".{}.partial", std::process::id()));
        let temporary = std::path::PathBuf::from(temporary);
        let copied = copy_with_entry(&mut archive, &temporary, &json);
        // Windows cannot replace a file that is still open.
        drop(archive);
        if let Err(e) = copied.and_then(|()| Ok(std::fs::rename(&temporary, path)?)) {
            let _ = std::fs::remove_file(&temporary);
            return Err(e);
        }
    } else {
        drop(archive);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?;
        let mut writer = zip::ZipWriter::new_append(file).map_err(zip_error)?;
        write_entry(&mut writer, &json)?;
        writer.finish().map_err(zip_error)?;
    }
    Ok(())
}

/// Copies `archive` to `to` while replacing `catalog-entry.json` with `json`.
fn copy_with_entry(
    archive: &mut zip::ZipArchive<std::fs::File>,
    to: &Path,
    json: &[u8],
) -> Result<()> {
    let mut writer = zip::ZipWriter::new(std::fs::File::create(to)?);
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
    /// Opens a `master.db` SQLite database read-only and loads the catalog.
    pub fn open(master_db: impl AsRef<Path>) -> Result<Self> {
        let sql = |e: rusqlite::Error| Error::Format(format!("Catalog: {e}"));
        let path = master_db.as_ref();
        // SQLite reports a missing or unreadable file as its own error.
        std::fs::File::open(path)?;
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(sql)?;
        harden(&db).map_err(sql)?;
        Self::from_connection(&db)
    }

    /// Loads a `master.db` catalog from an in-memory byte slice.
    pub fn from_bytes(master_db: &[u8]) -> Result<Self> {
        Self::from_connection(&open_memory(master_db)?)
    }

    fn from_connection(db: &Connection) -> Result<Self> {
        let sql = |e: rusqlite::Error| Error::Format(format!("Catalog: {e}"));
        let mut categories: Vec<(u32, String, i64)> = rows(
            db.prepare("SELECT category_id, category_name, category_order FROM category")
                .map_err(sql)?
                .query_map([], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    ))
                })
                .map_err(sql)?,
            "Catalog",
        )?;
        categories.sort_by_key(|c| (c.2, c.0));
        let category_names: HashMap<u32, String> = categories
            .iter()
            .map(|(id, name, _)| (*id, name.clone()))
            .collect();
        let authors: HashMap<u32, CatalogAuthor> = rows(
            db.prepare("SELECT author_id, author_name, death_number FROM author")
                .map_err(sql)?
                .query_map([], |r| {
                    Ok(CatalogAuthor {
                        id: r.get(0)?,
                        name: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        death: r
                            .get::<_, Option<i64>>(2)?
                            .and_then(|d| i32::try_from(d).ok())
                            .filter(|d| *d > 0 && *d < 99999),
                    })
                })
                .map_err(sql)?,
            "Catalog",
        )?
        .into_iter()
        .map(|a| (a.id, a))
        .collect();
        let mut statement = db
            .prepare(
                "SELECT book_id, book_name, book_category, authors, main_author, printed, \
                 major_online, minor_online FROM book WHERE hidden IS NULL OR hidden = 0 \
                 ORDER BY book_id",
            )
            .map_err(sql)?;
        let books = rows(
            statement
                .query_map([], |r| {
                    let author_ids: Option<rusqlite::types::Value> = r.get(3)?;
                    let main: Option<u32> = r.get(4)?;
                    Ok((
                        r.get::<_, u32>(0)?,
                        r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        r.get::<_, Option<u32>>(2)?,
                        author_ids,
                        main,
                        r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                        r.get::<_, Option<u32>>(6)?.unwrap_or(0),
                        r.get::<_, Option<u32>>(7)?.unwrap_or(0),
                    ))
                })
                .map_err(sql)?,
            "Catalog",
        )?
        .into_iter()
        .map(
            |(id, name, category, author_ids, main, printed, major, minor)| {
                let mut ids: Vec<u32> = match author_ids {
                    Some(rusqlite::types::Value::Text(t)) => t
                        .split(|c: char| !c.is_ascii_digit())
                        .filter_map(|s| s.parse().ok())
                        .collect(),
                    Some(rusqlite::types::Value::Integer(n)) => {
                        u32::try_from(n).ok().into_iter().collect()
                    }
                    _ => Vec::new(),
                };
                if let Some(main) = main {
                    ids.retain(|a| *a != main);
                    ids.insert(0, main);
                }
                CatalogBook {
                    id,
                    name: name.trim().to_owned(),
                    category: category.and_then(|c| category_names.get(&c).cloned()),
                    authors: ids.iter().filter_map(|a| authors.get(a).cloned()).collect(),
                    major,
                    minor,
                    printed: printed == 1,
                    card: None,
                }
            },
        )
        .collect();
        let version = db
            .query_row("SELECT value FROM version WHERE key = 'master'", [], |r| {
                r.get(0)
            })
            .ok();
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
        let mut books: Vec<CatalogBook> = compact
            .books
            .into_iter()
            .map(|book| CatalogBook {
                id: book.id,
                name: book.name,
                category: book
                    .category
                    .and_then(|c| compact.categories.get(c).cloned()),
                authors: book
                    .authors
                    .iter()
                    .filter_map(|a| authors.get(a).map(|&a| a.clone()))
                    .collect(),
                major: book.major,
                minor: book.minor,
                printed: book.printed,
                card: book.card,
            })
            .collect();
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
}
