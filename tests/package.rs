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
