//! URL helpers for Shamela 4 book packages.
//!
//! Packages are hosted at `https://ready.shamela.ws/ready/ID-MAJOR-MINOR.zip`,
//! using the `major_online` and `minor_online` versions from `master.db`
//! (see [`CatalogBook::package`](crate::package::CatalogBook::package)).
//! This module only constructs URLs and does not make network requests.
use crate::package::PackageName;

/// Base URL for Shamela 4 book packages.
pub const PACKAGE_BASE: &str = "https://ready.shamela.ws/ready/";

/// Returns the download URL for a book package.
pub fn package_url(package: PackageName) -> String {
    format!("{PACKAGE_BASE}{}", package.file_name())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let package = PackageName {
            id: 708,
            major: 1,
            minor: 0,
        };
        assert_eq!(
            package_url(package),
            "https://ready.shamela.ws/ready/708-1-0.zip"
        );
    }
}
