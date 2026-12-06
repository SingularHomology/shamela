mod common;

use common::{segment, Field, Options, Rng};
use rusqlite::Connection;
use shamela::package::{self, Catalog, CatalogAuthor, CatalogBook, PackageName};
use std::io::Write;

const BOOK: u32 = 708;

const SCHEMA: &str = "
    CREATE TABLE page (id INTEGER, part TEXT, page INTEGER, number INTEGER, services TEXT);
    CREATE TABLE title (id INTEGER, page INTEGER, parent INTEGER);
    INSERT INTO page VALUES (1, '1', 5, NULL, NULL), (2, '1', 6, NULL, NULL),
                            (3, '2', 1, NULL, NULL);
    INSERT INTO title VALUES (10, 1, 0), (11, 3, 10);";

/// A made-up book package: two volumes, a heading on page 1 and one on
/// page 3 under it, and footnotes on page 2, in its text and on their own.
fn package_bytes() -> Vec<u8> {
    package_with(SCHEMA)
}

fn package_with(schema: &str) -> Vec<u8> {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(schema).unwrap();
    let sqlite = db.serialize(rusqlite::MAIN_DB).unwrap().to_vec();
    let page = |id: u32, body: &str| {
        vec![
            Field::Text("id", format!("{BOOK}-{id}")),
            Field::Text("body", body.into()),
        ]
    };
    let mut second = page(2, "النص الثاني(١)(٢)\r_________\r(١) حاشية في النص.");
    second.push(Field::Text("foot", "(٢) حاشية.".into()));
    let pages = vec![
        page(
            1,
            "<span data-type=\"title\" id=toc-10>كتاب الطهارة</span>\rالنص الأول",
        ),
        second,
        page(
            3,
            "<span data-type='title' id=toc-11>باب المياه</span>\rالنص الثالث &amp; الأخير",
        ),
    ];
    let titles = vec![page(10, "كتاب الطهارة"), page(11, "باب المياه")];

    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    zip.start_file(format!("{BOOK}-1-0.sqlite"), options)
        .unwrap();
    zip.write_all(&sqlite).unwrap();
    for (folder, documents, deflate) in [("page", pages, false), ("title", titles, true)] {
        let lucene = Options {
            deflate,
            ..Default::default()
        };
        for (name, bytes) in segment("_0", &documents, lucene) {
            zip.start_file(format!("{folder}/{name}"), options).unwrap();
            zip.write_all(&bytes).unwrap();
        }
    }
    zip.finish().unwrap().into_inner()
}

fn entry() -> CatalogBook {
    CatalogBook {
        id: BOOK,
        name: "كتاب تجريبي".into(),
        category: Some("الفقه".into()),
        authors: vec![CatalogAuthor {
            id: 1,
            name: "مؤلف".into(),
            death: Some(450),
        }],
        major: 1,
        minor: 0,
        printed: true,
        card: Some("الكتاب: كتاب تجريبي".into()),
    }
}

#[test]
fn a_package_reads_into_pages_headings_and_footnotes() {
    let book = package::read_bytes(&package_bytes(), Some(&entry())).unwrap();
    assert_eq!(book.id, Some(BOOK));
    assert_eq!(book.title, "كتاب تجريبي");
    assert_eq!(book.authors, ["مؤلف"]);
    assert_eq!(book.death_hijri, Some(450));

    let headings: Vec<(&str, u32, u8)> = book
        .headings
        .iter()
        .map(|h| (h.text.as_str(), h.page, h.level))
        .collect();
    assert_eq!(headings, [("كتاب الطهارة", 1, 1), ("باب المياه", 3, 2)]);

    assert_eq!(book.pages.len(), 3);
    let first = &book.pages[0];
    assert_eq!((first.part.as_deref(), first.number), (Some("1"), Some(5)));
    assert_eq!(first.paragraphs[0].text, "كتاب الطهارة");
    assert_eq!(first.paragraphs[0].heading, Some(0));
    assert_eq!(first.paragraphs[1].text, "النص الأول");
    assert_eq!(
        book.pages[1].footnotes,
        ["(١) حاشية في النص.", "(٢) حاشية."]
    );
    assert_eq!(book.pages[2].paragraphs[1].text, "النص الثالث & الأخير");
    assert_eq!(
        shamela::Book::page_label(&book.pages[2]).as_deref(),
        Some("ج ٢ ص ١")
    );
}

#[test]
fn packages_on_disk_carry_their_catalog_entry() {
    let dir = std::env::temp_dir().join(format!("shamela-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(
        PackageName {
            id: BOOK,
            major: 1,
            minor: 0,
        }
        .file_name(),
    );
    std::fs::write(&path, package_bytes()).unwrap();

    let bare = package::read(&path, None).unwrap();
    assert_eq!(bare.id, Some(BOOK));
    assert_eq!(bare.title, "");
    let renamed = dir.join("1-1-0.zip");
    std::fs::copy(&path, &renamed).unwrap();
    assert_eq!(package::read(&renamed, None).unwrap().pages, bare.pages);

    // A damaged entry is an error, and adding one replaces it.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&renamed)
        .unwrap();
    let mut zip = zip::ZipWriter::new_append(file).unwrap();
    zip.start_file(
        package::ENTRY_FILE,
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(b"{not json").unwrap();
    zip.finish().unwrap();
    assert!(package::read_entry(&renamed).is_err());
    package::add_entry(&renamed, &entry()).unwrap();
    assert_eq!(package::read_entry(&renamed).unwrap(), Some(entry()));
    let archive = zip::ZipArchive::new(std::fs::File::open(&renamed).unwrap()).unwrap();
    let entries = archive
        .file_names()
        .filter(|n| n.as_deref().ok() == Some(package::ENTRY_FILE));
    assert_eq!(entries.count(), 1);

    package::add_entry(&path, &entry()).unwrap();
    assert_eq!(package::read_entry(&path).unwrap(), Some(entry()));
    let named = package::read(&path, None).unwrap();
    assert_eq!(named.title, "كتاب تجريبي");
    assert_eq!(named.pages, bare.pages);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_catalog_reads_searches_and_packs() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE category (category_id INTEGER, category_name TEXT, category_order INTEGER);
         CREATE TABLE author (author_id INTEGER, author_name TEXT, death_number INTEGER);
         CREATE TABLE book (book_id INTEGER, book_name TEXT, book_category INTEGER,
                            authors TEXT, main_author INTEGER, printed INTEGER,
                            major_online INTEGER, minor_online INTEGER, hidden INTEGER);
         CREATE TABLE version (key TEXT, value INTEGER);
         INSERT INTO category VALUES (1, 'الفقه', 2), (2, 'العقيدة', 1);
         INSERT INTO author VALUES (1, 'أبو إسحاق', 476), (2, 'الشارح', 99999);
         INSERT INTO book VALUES
             (708, ' المهذَّب ', 1, '2, 1', 1, 1, 1, 4, NULL),
             (709, 'كتاب مخفي', 1, '1', 1, 0, 1, 0, 1),
             (710, 'رسالة في التوحيد', 2, '2', 2, 0, 2, 0, 0);
         INSERT INTO version VALUES ('master', 1284);",
    )
    .unwrap();
    let catalog = Catalog::from_bytes(&db.serialize(rusqlite::MAIN_DB).unwrap()).unwrap();
    assert_eq!(catalog.version, Some(1284));
    assert_eq!(
        catalog.categories,
        ["العقيدة", "الفقه"],
        "in Shamela's order"
    );
    assert_eq!(catalog.books().len(), 2, "hidden books are left out");

    let book = catalog.book(708).unwrap();
    assert_eq!(book.name, "المهذَّب");
    let authors: Vec<&str> = book.authors.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(authors, ["أبو إسحاق", "الشارح"], "the main author first");
    assert_eq!(book.authors[1].death, None, "99999 marks a living author");
    assert_eq!(book.package().file_name(), "708-1-4.zip");
    assert_eq!(
        shamela::api::package_url(book.package()),
        "https://ready.shamela.ws/ready/708-1-4.zip"
    );

    // Diacritics and alef forms do not matter; titles rank before authors.
    let ids = |q: &str| {
        catalog
            .search(q, None)
            .iter()
            .map(|b| b.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids("المهذب"), [708]);
    assert_eq!(ids("ابو اسحاق"), [708]);
    assert_eq!(ids("الشارح"), [708, 710]);
    assert_eq!(catalog.search("", Some("العقيدة")).len(), 1);

    let packed = Catalog::from_compact(&catalog.to_compact()).unwrap();
    assert_eq!(packed.books(), catalog.books());
}

#[test]
fn damaged_packages_are_errors_not_panics() {
    let bytes = package_bytes();
    let mut rng = Rng(0x5eed_0002);
    for round in 0..500 {
        let mut damaged = bytes.clone();
        if round % 2 == 0 {
            damaged.truncate(rng.below(bytes.len()));
        } else {
            for _ in 0..4 {
                let at = rng.below(damaged.len());
                damaged[at] = rng.next() as u8;
            }
        }
        let _ = package::read_bytes(&damaged, None);
    }
    assert!(package::read_bytes(b"not a zip", None).is_err());
    assert!(Catalog::from_bytes(b"not a database").is_err());
}

#[test]
fn databases_cannot_run_queries_of_their_own() {
    // As views, `page` and `book` could run any query, even endless ones.
    let view = "CREATE VIEW {} AS WITH RECURSIVE n(x) AS
        (SELECT 1 UNION ALL SELECT x + 1 FROM n LIMIT 1000) SELECT x AS {} FROM n;";
    let book = format!(
        "CREATE TABLE title (id, page, parent); {}",
        view.replacen("{}", "page", 1)
            .replacen("{}", "id, '1' AS part, x AS page", 1)
    );
    let error = package::read_bytes(&package_with(&book), None).unwrap_err();
    assert!(error.to_string().starts_with("Book database"), "{error}");

    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(&format!(
        "CREATE TABLE category (category_id, category_name, category_order);
         CREATE TABLE author (author_id, author_name, death_number);
         {}",
        view.replacen("{}", "book", 1).replacen(
            "{}",
            "book_id, 'b' AS book_name, NULL AS book_category, '' AS authors,
             NULL AS main_author, 0 AS printed, 1 AS major_online, 0 AS minor_online,
             0 AS hidden",
            1
        )
    ))
    .unwrap();
    // An ordinary connection runs the view.
    let rows: i64 = db
        .query_row("SELECT count(*) FROM book", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1000);
    let error = Catalog::from_bytes(&db.serialize(rusqlite::MAIN_DB).unwrap()).unwrap_err();
    assert!(error.to_string().starts_with("Catalog"), "{error}");
}

#[test]
fn a_missing_catalog_is_a_file_error() {
    let missing = Catalog::open("/nonexistent/master.db").unwrap_err();
    assert!(matches!(missing, shamela::Error::Io(_)), "{missing}");
}

/// A `master.db` with the given authors and books.
fn master_db(authors: &str, books: &str) -> Vec<u8> {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(&format!(
        "CREATE TABLE category (category_id INTEGER, category_name TEXT, category_order INTEGER);
         CREATE TABLE author (author_id INTEGER, author_name TEXT, death_number INTEGER);
         CREATE TABLE book (book_id INTEGER, book_name TEXT, book_category INTEGER,
                            authors TEXT, main_author INTEGER, printed INTEGER,
                            major_online INTEGER, minor_online INTEGER, hidden INTEGER);
         CREATE TABLE version (key TEXT, value INTEGER);
         INSERT INTO category VALUES (1, 'الفقه', 1);
         {authors}
         {books}"
    ))
    .unwrap();
    db.serialize(rusqlite::MAIN_DB).unwrap().to_vec()
}

#[test]
fn books_list_each_author_once() {
    let db = master_db(
        "INSERT INTO author VALUES (1, 'الأول', 0), (2, 'الثاني', 0), (3, 'الثالث', 0);",
        "INSERT INTO book VALUES (1, 'كتاب', 1, '3,2,3,2,1,3', 1, 0, 1, 0, 0);",
    );
    let catalog = Catalog::from_bytes(&db).unwrap();
    let ids: Vec<u32> = catalog
        .book(1)
        .unwrap()
        .authors
        .iter()
        .map(|a| a.id)
        .collect();
    assert_eq!(ids, [1, 3, 2], "the main author, then the others in order");
}

#[test]
fn a_catalog_cannot_repeat_more_text_than_it_holds() {
    // One author with a 100 KB name, credited a thousand times over on each
    // of a thousand books, would be 100 GB of names. Crediting each author
    // once makes it 100 MB, still far more than the file, which is refused.
    let credits = vec!["1"; 1000].join(",");
    let db = master_db(
        &format!(
            "INSERT INTO author VALUES (1, '{}', 0);",
            "ا".repeat(50_000)
        ),
        &format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000)
             INSERT INTO book SELECT i, 'كتاب', 1, '{credits}', NULL, 0, 1, 0, 0 FROM n;"
        ),
    );
    let error = Catalog::from_bytes(&db).unwrap_err().to_string();
    assert!(error.contains("repeat more text"), "{error}");
}

#[test]
fn compact_catalogs_cannot_repeat_more_text_than_they_hold() {
    let books: Vec<String> = (1..=1000)
        .map(|i| format!(r#"{{"id":{i},"name":"x","authors":[1,1,1],"major":1,"minor":0}}"#))
        .collect();
    let json = format!(
        r#"{{"version":null,"categories":[],"authors":[{{"id":1,"name":"{}","death":null}}],"books":[{}]}}"#,
        "a".repeat(100_000),
        books.join(",")
    );
    let compact = miniz_oxide::deflate::compress_to_vec(json.as_bytes(), 6);
    let error = Catalog::from_compact(&compact).unwrap_err().to_string();
    assert!(error.contains("repeat more text"), "{error}");
}

#[test]
fn entries_whose_contents_outgrow_their_declared_size_are_refused() {
    // The 2 GiB limit on a package adds up declared sizes, so the zip reader
    // must not read past them.
    let mut bytes = package_bytes();
    let name = format!("{BOOK}-1-0.sqlite");
    let mut patched = 0;
    for at in 0..bytes.len().saturating_sub(46) {
        let signature = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let (size_at, name_length_at, name_at) = match signature {
            0x0403_4b50 => (at + 22, at + 26, at + 30),
            0x0201_4b50 => (at + 24, at + 28, at + 46),
            _ => continue,
        };
        let length = u16::from_le_bytes([bytes[name_length_at], bytes[name_length_at + 1]]);
        if bytes.get(name_at..name_at + usize::from(length)) == Some(name.as_bytes()) {
            bytes[size_at..size_at + 4].copy_from_slice(&100u32.to_le_bytes());
            patched += 1;
        }
    }
    assert_eq!(patched, 2, "the local and central headers");
    assert!(package::read_bytes(&bytes, None).is_err());
}

#[cfg(unix)]
#[test]
fn adding_an_entry_does_not_follow_a_planted_link() {
    let dir = std::env::temp_dir().join(format!("shamela-link-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{BOOK}-1-0.zip"));
    std::fs::write(&path, package_bytes()).unwrap();
    let victim = dir.join("victim");
    std::fs::write(&victim, "untouched").unwrap();
    // Links where the first temporary names of this process would go.
    for call in 0..16 {
        let partial = dir.join(format!(
            "{BOOK}-1-0.zip.{}-{call}.partial",
            std::process::id()
        ));
        std::os::unix::fs::symlink(&victim, &partial).unwrap();
    }

    package::add_entry(&path, &CatalogBook::default()).unwrap();
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
    assert!(package::read_entry(&path).unwrap().is_some());
    // Only the planted links, the package and the victim are left.
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 18);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_title_listed_many_times_is_one_heading() {
    // Every row of `title` names heading 10, whose text would otherwise be
    // copied once a row.
    let rows: Vec<String> = (0..2000).map(|_| "(10, 1, 0)".to_string()).collect();
    let schema = format!(
        "CREATE TABLE page (id INTEGER, part TEXT, page INTEGER, number INTEGER, services TEXT);
         CREATE TABLE title (id INTEGER, page INTEGER, parent INTEGER);
         INSERT INTO page VALUES (1, '1', 5, NULL, NULL), (2, '1', 6, NULL, NULL),
                                 (3, '2', 1, NULL, NULL);
         INSERT INTO title VALUES {};",
        rows.join(",")
    );
    let book = package::read_bytes(&package_with(&schema), None).unwrap();
    assert_eq!(book.headings.len(), 1);
}
