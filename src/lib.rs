//! Read [al-Maktaba al-Shamela](https://shamela.ws) (المكتبة الشاملة) books.
//!
//! - [`bok`]: Shamela 3 `.bok` files (Microsoft Access / Jet databases).
//! - [`package`]: Shamela 4 `ID-MAJOR-MINOR.zip` book packages and the
//!   `master.db` catalog.
//! - [`api`]: Shamela 4 package URL helpers (does not perform HTTP requests).
//! - [`lucene`]: Lucene 9/10 stored-fields reader.
//!
//! ```no_run
//! # #[cfg(all(feature = "bok", feature = "package"))]
//! # fn main() -> shamela::Result<()> {
//! let book = shamela::bok::read("book.bok")?;
//! // or: let book = shamela::package::read("708-1-0.zip", None)?;
//! println!("{} - {}", book.title, book.authors.join("، "));
//! for page in &book.pages {
//!     println!("--- {:?}", shamela::Book::page_label(page)); // Some("ج ٢ ص ١٥")
//!     for paragraph in &page.paragraphs {
//!         println!("{}", paragraph.text);
//!     }
//! }
//! # Ok(())
//! # }
//! # #[cfg(not(all(feature = "bok", feature = "package")))]
//! # fn main() {}
//! ```
#![forbid(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#[cfg(feature = "package")]
pub mod api;
#[cfg(feature = "bok")]
pub mod bok;
pub mod book;
pub mod lucene;
#[cfg(feature = "package")]
pub mod package;
#[cfg(feature = "package")]
mod sqlite;
pub mod text;

pub use book::{Book, Heading, Page, Paragraph};

/// Error returned when reading a book or catalog.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// I/O error.
    Io(std::io::Error),
    /// Invalid or corrupted file format.
    Format(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Format(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            Error::Format(_) => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

/// Convenience alias for `std::result::Result<T, Error>`.
pub type Result<T> = std::result::Result<T, Error>;
