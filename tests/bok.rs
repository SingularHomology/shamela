#![cfg(feature = "bok")]
//! Real `.bok` files are Access databases that cannot be made here, so these
//! tests only check that damaged input is refused cleanly.

#[test]
fn files_that_are_not_access_databases_are_errors_not_panics() {
    let mut page = vec![0u8; 4096];
    page[..4].copy_from_slice(&[0, 1, 0, 0]);
    page[4..19].copy_from_slice(b"Standard Jet DB");
    for bytes in [Vec::new(), b"not a database".to_vec(), vec![0; 8192], page] {
        assert!(shamela::bok::read_bytes(bytes).is_err());
    }
    assert!(shamela::bok::read("/nonexistent/book.bok").is_err());
}
