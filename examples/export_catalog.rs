//! Writes a compact catalog from a Shamela 4 installation:
//! `export_catalog SHAMELA_DIR OUTPUT`, where `SHAMELA_DIR` holds
//! `database/master.db` and `database/store/book`.
use shamela::package::Catalog;
use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [dir, output] = args.as_slice() else {
        return Err("usage: export_catalog SHAMELA_DIR OUTPUT".into());
    };
    let database = Path::new(dir).join("database");
    let mut catalog = Catalog::open(database.join("master.db"))?;
    catalog.read_cards(database.join("store").join("book"))?;
    let bytes = catalog.to_compact();
    let cards = catalog.books().iter().filter(|b| b.card.is_some()).count();
    std::fs::write(output, &bytes)?;
    println!(
        "{} books ({cards} with cards), {} categories, version {:?}: {} KiB",
        catalog.books().len(),
        catalog.categories.len(),
        catalog.version,
        bytes.len() / 1024
    );
    Ok(())
}
