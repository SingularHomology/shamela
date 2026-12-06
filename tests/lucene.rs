mod common;

use common::{compound, live_docs, segment, Field, Options, Rng};
use shamela::lucene::{documents_of, segments_in, Value};

fn documents(n: usize) -> Vec<Vec<Field>> {
    (0..n)
        .map(|i| {
            vec![
                Field::Text("id", format!("708-{i}")),
                // Lengths vary so the packed integers need more than one width.
                Field::Text("body", format!("{} {i}", "نص الصفحة ".repeat(i % 40 + 1))),
                Field::Int("n", i as i64 - 100),
            ]
        })
        .collect()
}

fn read(files: Vec<(String, Vec<u8>)>) -> Vec<shamela::lucene::Document> {
    documents_of(segments_in(files).unwrap()).unwrap()
}

fn check(read: &[shamela::lucene::Document], written: &[Vec<Field>]) {
    assert_eq!(read.len(), written.len());
    for (document, fields) in read.iter().zip(written) {
        for field in fields {
            match field {
                Field::Text(name, text) => assert_eq!(document.text(name), Some(text.as_str())),
                Field::Int(name, v) => assert_eq!(document.get(name), Some(&Value::Int(*v))),
            }
        }
    }
}

#[test]
fn every_compression_and_chunk_layout_reads_back() {
    let written = documents(300);
    let layouts = [
        Options::default(),
        Options {
            deflate: true,
            ..Default::default()
        },
        Options {
            block: 0,
            ..Default::default()
        },
        Options {
            deflate: true,
            block: 0,
            ..Default::default()
        },
        Options {
            per_chunk: 1,
            ..Default::default()
        },
        Options {
            per_chunk: 300,
            ..Default::default()
        },
        Options {
            sliced: Some(500),
            ..Default::default()
        },
        Options {
            deflate: true,
            sliced: Some(500),
            ..Default::default()
        },
        Options {
            field_infos: 2,
            ..Default::default()
        },
        // Lucene gives chunks under 160 bytes no dictionary at all.
        Options {
            dictionary: 0,
            block: 10,
            ..Default::default()
        },
        Options {
            deflate: true,
            dictionary: 0,
            block: 10,
            ..Default::default()
        },
        Options {
            per_chunk: 1,
            dictionary: 0,
            ..Default::default()
        },
    ];
    for (i, options) in layouts.into_iter().enumerate() {
        let read = read(segment("_0", &written, options));
        assert_eq!(read.len(), written.len(), "layout {i}");
        check(&read, &written);
    }
}

#[test]
fn compound_segments_and_deleted_documents() {
    let first = documents(10);
    let second = documents(5);
    let mut files = segment("_0", &first, Options::default());
    files.extend(compound("_1", segment("_1", &second, Options::default())));
    // Generation 2 replaces generation 1: only even documents are live.
    files.push(live_docs("_0", 1, &[false; 10]));
    files.push(live_docs(
        "_0",
        2,
        &(0..10).map(|i| i % 2 == 0).collect::<Vec<_>>(),
    ));
    files.push(("segments_3".into(), b"ignored".to_vec()));
    let read = read(files);
    let expected: Vec<Vec<Field>> = first.into_iter().step_by(2).chain(second).collect();
    check(&read, &expected);
}

#[test]
fn damaged_indexes_are_errors_not_panics() {
    let written = documents(200);
    // Blocks as big as Lucene's, so each round stays quick in debug builds.
    let sized = Options {
        dictionary: 1024,
        block: 8192,
        ..Default::default()
    };
    for options in [
        sized,
        Options {
            deflate: true,
            ..sized
        },
    ] {
        let files = segment("_0", &written, options);
        let mut rng = Rng(0x5eed_0001 + options.deflate as u64);
        for round in 0..2000 {
            let mut damaged = files.clone();
            let file = &mut damaged[rng.below(3)].1;
            match round % 3 {
                0 => {
                    let at = rng.below(file.len());
                    file[at] ^= 1 << rng.below(8);
                }
                1 => {
                    let at = rng.below(file.len());
                    file[at] = [0, 0x7f, 0x80, 0xff][rng.below(4)];
                }
                _ => {
                    let at = rng.below(file.len());
                    file.truncate(at);
                }
            }
            // An error or a result are both fine; a panic is not.
            let _ = segments_in(damaged).and_then(documents_of);
        }
    }
}

/// One document's segment files, with `chunks` as its stored fields
/// instead.
fn with_chunks(chunks: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut files = segment("_0", &documents(1), Options::default());
    let mut fdt = segment("_0", &[], Options::default())[2].1.clone();
    let footer = fdt.split_off(fdt.len() - 16);
    fdt.extend_from_slice(chunks);
    fdt.extend(footer);
    files[2].1 = fdt;
    files
}

fn error(files: Vec<(String, Vec<u8>)>) -> String {
    segments_in(files)
        .and_then(documents_of)
        .unwrap_err()
        .to_string()
}

#[test]
fn huge_claimed_sizes_are_refused_before_allocating() {
    // A single document of 3 fields that claims to be 4 GB long.
    let mut chunk = vec![0, 1 << 2, 3, 0xff, 0xff, 0xff, 0xff, 0x0f];
    chunk.extend_from_slice(&[0; 32]);
    let error = error(with_chunks(&chunk));
    assert!(error.contains("larger than its file allows"), "{error}");
}

#[test]
fn documents_without_fields_cannot_multiply() {
    // Each 8 bytes claim 65536 documents with no fields and no data.
    let chunks = [0, 0x81, 0x80, 0x10, 0, 0, 0, 0].repeat(40);
    let error = error(with_chunks(&chunks));
    assert!(error.contains("too many documents"), "{error}");
}

#[test]
fn damaged_compound_and_live_files_are_refused() {
    let written = documents(10);
    let files = segment("_1", &written, Options::default());
    let twice = [files.clone(), files[2..].to_vec()].concat();
    assert!(error(compound("_1", twice)).contains("twice"));

    let mut truncated = segment("_0", &written, Options::default());
    let (name, mut live) = live_docs("_0", 1, &[true; 10]);
    live.truncate(live.len() - 3);
    truncated.push((name, live));
    assert!(error(truncated).contains("live documents"));

    let mut short = segment("_0", &written, Options::default());
    short.push(live_docs("_0", 1, &[]));
    assert!(error(short).contains("live documents"));
}

#[test]
fn field_names_are_not_copied_past_a_budget() {
    // One 4 KB field name used by 30,000 tiny fields would be 120 MB of
    // copies from an index of a few hundred kilobytes.
    let name: &'static str = Box::leak("n".repeat(4096).into_boxed_str());
    let document: Vec<Field> = (0..30_000).map(|_| Field::Int(name, 0)).collect();
    let files = segment("_0", &[document], Options::default());
    let input: usize = files.iter().map(|f| f.1.len()).sum();
    assert!(input < 1 << 20, "{input}");
    let error = documents_of(segments_in(files).unwrap()).unwrap_err();
    assert!(error.to_string().contains("far more"), "{error}");
}
