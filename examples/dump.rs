//! Prints a Shamela book or catalog: `dump BOOK.bok|ID-MAJOR-MINOR.zip`
//! or `dump master.db [STORE_BOOK_DIR] [QUERY]`.
use shamela::{package::Catalog, Book};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = args.first().ok_or("usage: dump FILE")?;
    if path.ends_with(".db") {
        let mut catalog = Catalog::open(path)?;
        if let Some(store) = args.get(1).filter(|s| !s.is_empty()) {
            catalog.read_cards(store)?;
        }
        println!(
            "{} books, {} categories, version {:?}",
            catalog.books().len(),
            catalog.categories.len(),
            catalog.version
        );
        let query = args.get(2).map(String::as_str).unwrap_or("");
        for book in catalog.search(query, None).iter().take(10) {
            let authors: Vec<&str> = book.authors.iter().map(|a| a.name.as_str()).collect();
            println!(
                "{:>6} {} — {} [{}] {}",
                book.id,
                book.name,
                authors.join("، "),
                book.category.as_deref().unwrap_or("?"),
                shamela::api::package_url(book.package())
            );
            if let Some(card) = &book.card {
                println!(
                    "       {}",
                    card.lines().take(2).collect::<Vec<_>>().join(" | ")
                );
            }
        }
        return Ok(());
    }
    let book: Book = if path.ends_with(".zip") {
        shamela::package::read(path, None)?
    } else {
        shamela::bok::read(path)?
    };
    println!("id {:?}: {} — {:?}", book.id, book.title, book.authors);
    println!(
        "{} pages, {} headings",
        book.pages.len(),
        book.headings.len()
    );
    for heading in book.headings.iter().take(10) {
        println!(
            "{}{} (page {})",
            "  ".repeat(heading.level as usize),
            heading.text,
            heading.page
        );
    }
    for page in book.pages.iter().take(3) {
        println!("--- page {} {:?}", page.id, Book::page_label(page));
        for paragraph in page.paragraphs.iter().take(4) {
            let text: String = paragraph.text.chars().take(100).collect();
            println!(
                "{}{text}",
                if paragraph.heading.is_some() {
                    "# "
                } else {
                    ""
                }
            );
        }
        for note in &page.footnotes {
            println!("  ^ {note}");
        }
    }
    Ok(())
}
