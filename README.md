[![crates.io](https://img.shields.io/crates/v/shamela.svg)](https://crates.io/crates/shamela)
[![docs.rs](https://img.shields.io/docsrs/shamela)](https://docs.rs/shamela)
[![License: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue.svg)](LICENSE)

A Rust library for reading [al-Maktaba al-Shamela (المكتبة الشاملة)](https://shamela.ws) books into a single model of pages, paragraphs, footnotes, and a table of contents. Everything is handled in-process and in pure Rust, with no external dependencies (no Microsoft Access drivers, SQLite, Java, or Lucene needed).

Supported formats:

- **Shamela 3** ([`shamela::bok`]): `.bok` files (Microsoft Access / Jet databases)
- **Shamela 4** ([`shamela::package`]): `ID-MAJOR-MINOR.zip` book packages (SQLite and Lucene indexes)
- **Shamela 4 catalog** ([`shamela::package::Catalog`]): `master.db` (books, authors, and categories)

## Usage

```toml
[dependencies]
shamela = "0.1"
```

Reading a book:

```rust
// Shamela 3 (.bok)
let book = shamela::bok::read("book.bok")?;

// Shamela 4 (.zip package)
let book = shamela::package::read("708-1-0.zip", None)?;

println!("{} - {}", book.title, book.authors.join("، "));
for page in &book.pages {
    for paragraph in &page.paragraphs {
        println!("{}", paragraph.text);
    }
    for note in &page.footnotes {
        println!("^ {note}");
    }
}
```

Using the Shamela 4 catalog:

```rust
use shamela::package::Catalog;

let catalog = Catalog::open("database/master.db")?;
for entry in catalog.search("المهذب", None).iter().take(5) {
    println!("{} {}", entry.name, shamela::api::package_url(entry.package()));
}

// Pass a catalog entry to populate title, authors, and card metadata
let book = shamela::package::read("708-1-0.zip", catalog.book(708))?;
```

See the [API docs](https://docs.rs/shamela) for the full `Book` struct, `read_bytes` variants, and compact catalog serialization.

## Features

Both features are enabled by default:

- `bok`: Shamela 3 `.bok` support
- `package`: Shamela 4 `.zip` packages, `Catalog`, and `api` URL helpers

---------------------

Not affiliated with al-Maktaba al-Shamela.

[`shamela::bok`]: https://docs.rs/shamela/latest/shamela/bok/
[`shamela::package`]: https://docs.rs/shamela/latest/shamela/package/
[`shamela::package::Catalog`]: https://docs.rs/shamela/latest/shamela/package/struct.Catalog.html
