//! Prints the stored fields of a Lucene index: `lucene_fields DIR [LIMIT]`.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = args.first().ok_or("usage: lucene_fields DIR [LIMIT]")?;
    let limit = args
        .get(1)
        .and_then(|l| l.parse().ok())
        .unwrap_or(usize::MAX);
    for document in shamela::lucene::read_documents(std::path::Path::new(dir))?
        .iter()
        .take(limit)
    {
        for (name, value) in &document.fields {
            println!("{name}: {value:?}");
        }
        println!("---");
    }
    Ok(())
}
