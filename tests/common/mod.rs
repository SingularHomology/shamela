//! Writes small Lucene indexes, so the tests need no real Shamela books,
//! which may not be redistributed.
#![allow(dead_code)]

const MAGIC: u32 = 0x3fd7_6c17;

/// A stored value: text or an integer.
#[derive(Clone)]
pub enum Field {
    Text(&'static str, String),
    Int(&'static str, i64),
}

impl Field {
    fn name(&self) -> &'static str {
        match self {
            Field::Text(n, _) | Field::Int(n, _) => n,
        }
    }
}

/// How the stored fields are compressed and split.
#[derive(Clone, Copy)]
pub struct Options {
    /// DEFLATE (`HighData`) rather than LZ4 (`FastData`).
    pub deflate: bool,
    /// Documents per chunk.
    pub per_chunk: usize,
    /// Bytes of a chunk compressed on their own, as Lucene's dictionary.
    pub dictionary: usize,
    /// Bytes per block after the dictionary; 0 puts everything in the
    /// dictionary.
    pub block: usize,
    /// Write each chunk as slices of `chunk_size` bytes.
    pub sliced: Option<usize>,
    /// The `Lucene94FieldInfos` version: 1 for Lucene 9, 2 for Lucene 10.
    pub field_infos: u32,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            deflate: false,
            per_chunk: 128,
            dictionary: 64,
            block: 100,
            sliced: None,
            field_infos: 1,
        }
    }
}

fn vlong(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8 & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn string(out: &mut Vec<u8>, s: &str) {
    vlong(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

fn header(codec: &str, version: u32) -> Vec<u8> {
    let mut out = MAGIC.to_be_bytes().to_vec();
    string(&mut out, codec);
    out.extend_from_slice(&version.to_be_bytes());
    out.extend_from_slice(&[7; 16]); // segment id
    out.push(0); // no suffix
    out
}

fn footer(out: &mut Vec<u8>) {
    out.extend_from_slice(&[0xc0, 0x28, 0x93, 0xe8]);
    out.extend_from_slice(&[0; 12]);
}

/// `StoredFieldsInts`, packed in blocks of 128 as Lucene writes them.
fn ints(out: &mut Vec<u8>, values: &[u32]) {
    if values.len() == 1 {
        vlong(out, values[0].into());
        return;
    }
    if values.iter().all(|v| *v == values[0]) {
        out.push(0);
        vlong(out, values[0].into());
        return;
    }
    let max = *values.iter().max().unwrap();
    let width = if max <= 0xff {
        8
    } else if max <= 0xffff {
        16
    } else {
        32
    };
    out.push(width as u8);
    let per_long = 64 / width;
    let longs = 128 / per_long;
    let mut k = 0;
    while k + 127 < values.len() {
        for i in 0..longs {
            let mut word = 0u64;
            for j in 0..per_long {
                word |= u64::from(values[k + i + longs * j]) << (width * (per_long - 1 - j));
            }
            out.extend_from_slice(&word.to_le_bytes());
        }
        k += 128;
    }
    for &v in &values[k..] {
        match width {
            8 => out.push(v as u8),
            16 => out.extend_from_slice(&(v as u16).to_le_bytes()),
            _ => out.extend_from_slice(&v.to_le_bytes()),
        }
    }
}

/// LZ4 with literals only, which every LZ4 decoder must accept.
fn lz4(out: &mut Vec<u8>, data: &[u8]) {
    let n = data.len();
    out.push((n.min(15) as u8) << 4);
    if n >= 15 {
        let mut rest = n - 15;
        while rest >= 255 {
            out.push(255);
            rest -= 255;
        }
        out.push(rest as u8);
    }
    out.extend_from_slice(data);
}

/// One run of `data` in Lucene's preset-dictionary layout.
fn compress(out: &mut Vec<u8>, data: &[u8], o: &Options) {
    let (dictionary, block) = if o.block == 0 {
        (data.len(), 0)
    } else {
        (o.dictionary.min(data.len()), o.block)
    };
    vlong(out, dictionary as u64);
    vlong(out, block as u64);
    let pieces: Vec<&[u8]> = std::iter::once(&data[..dictionary])
        .chain(if block == 0 {
            Vec::new()
        } else {
            data[dictionary..].chunks(block).collect()
        })
        .collect();
    if o.deflate {
        for piece in pieces {
            let packed = if piece.is_empty() {
                Vec::new()
            } else {
                miniz_oxide::deflate::compress_to_vec(piece, 6)
            };
            vlong(out, packed.len() as u64);
            out.extend_from_slice(&packed);
        }
    } else {
        let packed: Vec<Vec<u8>> = pieces
            .iter()
            .map(|p| {
                let mut v = Vec::new();
                lz4(&mut v, p);
                v
            })
            .collect();
        for p in &packed {
            vlong(out, p.len() as u64);
        }
        for p in packed {
            out.extend(p);
        }
    }
}

/// The loose files of one segment named `name` (`_0`, `_1`, ...) holding
/// `documents`, as (file name, contents) pairs.
pub fn segment(name: &str, documents: &[Vec<Field>], o: Options) -> Vec<(String, Vec<u8>)> {
    let mut names: Vec<&'static str> = Vec::new();
    for field in documents.iter().flatten() {
        if !names.contains(&field.name()) {
            names.push(field.name());
        }
    }
    let mut fnm = header("Lucene94FieldInfos", o.field_infos);
    vlong(&mut fnm, names.len() as u64);
    for (number, n) in names.iter().enumerate() {
        string(&mut fnm, n);
        vlong(&mut fnm, number as u64);
        fnm.extend_from_slice(&[0, 0, 0]); // flags, index options, doc values
        if o.field_infos >= 2 {
            fnm.push(0);
        }
        fnm.extend_from_slice(&(-1i64).to_le_bytes());
        fnm.extend_from_slice(&[0, 0, 0, 0, 0]); // attributes, points, vectors
    }
    footer(&mut fnm);

    let chunk_size = o.sliced.unwrap_or(1 << 14);
    let mut fdm = header("Lucene90FieldsIndexMeta", 1);
    vlong(&mut fdm, chunk_size as u64);
    footer(&mut fdm);

    let codec = if o.deflate {
        "Lucene90StoredFieldsHighData"
    } else {
        "Lucene90StoredFieldsFastData"
    };
    let mut fdt = header(codec, 1);
    for (base, chunk) in documents.chunks(o.per_chunk).enumerate() {
        let bodies: Vec<Vec<u8>> = chunk
            .iter()
            .map(|document| {
                let mut out = Vec::new();
                for field in document {
                    let number = names.iter().position(|n| *n == field.name()).unwrap() as u64;
                    match field {
                        Field::Text(_, text) => {
                            vlong(&mut out, number << 3);
                            string(&mut out, text);
                        }
                        Field::Int(_, v) => {
                            vlong(&mut out, number << 3 | 2);
                            vlong(&mut out, ((v << 1) ^ (v >> 63)) as u64);
                        }
                    }
                }
                out
            })
            .collect();
        vlong(&mut fdt, (base * o.per_chunk) as u64);
        vlong(
            &mut fdt,
            (chunk.len() as u64) << 2 | o.sliced.is_some() as u64,
        );
        let counts: Vec<u32> = chunk.iter().map(|d| d.len() as u32).collect();
        ints(&mut fdt, &counts);
        let lengths: Vec<u32> = bodies.iter().map(|b| b.len() as u32).collect();
        ints(&mut fdt, &lengths);
        let data = bodies.concat();
        match o.sliced {
            Some(size) => data.chunks(size).for_each(|s| compress(&mut fdt, s, &o)),
            None => compress(&mut fdt, &data, &o),
        }
    }
    footer(&mut fdt);
    vec![
        (format!("{name}.fnm"), fnm),
        (format!("{name}.fdm"), fdm),
        (format!("{name}.fdt"), fdt),
    ]
}

/// `.liv`: which documents of a segment are still live.
pub fn live_docs(name: &str, generation: u32, live: &[bool]) -> (String, Vec<u8>) {
    let mut out = header("Lucene90LiveDocs", 1);
    for word in live.chunks(64) {
        let bits = word
            .iter()
            .enumerate()
            .fold(0u64, |acc, (i, l)| acc | (u64::from(*l) << i));
        out.extend_from_slice(&bits.to_le_bytes());
    }
    footer(&mut out);
    (format!("{name}_{generation}.liv"), out)
}

/// A compound segment: `.cfe` lists the files inside `.cfs`.
pub fn compound(name: &str, files: Vec<(String, Vec<u8>)>) -> Vec<(String, Vec<u8>)> {
    let mut cfs = header("Lucene90CompoundData", 0);
    let mut cfe = header("Lucene90CompoundEntries", 0);
    vlong(&mut cfe, files.len() as u64);
    for (file, bytes) in files {
        let suffix = &file[name.len()..];
        string(&mut cfe, suffix);
        cfe.extend_from_slice(&(cfs.len() as u64).to_le_bytes());
        cfe.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        cfs.extend(bytes);
    }
    footer(&mut cfs);
    footer(&mut cfe);
    vec![(format!("{name}.cfs"), cfs), (format!("{name}.cfe"), cfe)]
}

/// A small deterministic random number generator (xorshift).
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}
