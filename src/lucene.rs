//! Reader for Lucene 9 and 10 stored fields (`.fdt`/`.fdm`/`.fnm`, compound
//! segments `.cfs`/`.cfe`, and live docs `.liv`). Search structures such as
//! postings, doc values, and points are ignored.
//!
//! Supports `Lucene90CompoundFormat`, `Lucene94FieldInfosFormat`,
//! `Lucene90StoredFieldsFormat` (DEFLATE and LZ4 preset-dictionary modes), and
//! `Lucene90LiveDocsFormat`. Codec headers and footers use big-endian integers;
//! payload data uses little-endian.
use crate::Error;
use miniz_oxide::inflate::core::DecompressorOxide;
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
};

const CODEC_MAGIC: u32 = 0x3fd7_6c17;
const FOOTER_LENGTH: usize = 16;
/// Maximum number of documents permitted in a single chunk.
const MAX_CHUNK_DOCUMENTS: usize = 1 << 16;
/// Upper bound on total documents across a segment or index.
const MAX_DOCUMENTS: usize = 1 << 21;
/// Maximum allowed decompression ratio per chunk (DEFLATE max is ~1032x, LZ4 ~255x).
const MAX_EXPANSION: usize = 1100;
/// Maximum decompressed size of a single chunk.
const MAX_CHUNK_BYTES: usize = 256 << 20;

/// What decoding an index may cost: its decompressed text and the copies of
/// field names its documents hold, together at most 32 times the size of its
/// files, plus a 64 MiB allowance. Real indexes decode to about their own
/// size; compression formats allow a thousand times that.
fn budget_for(input: usize) -> usize {
    input.saturating_mul(32).saturating_add(64 << 20)
}

fn charge(budget: &mut usize, cost: usize) -> Result<(), Error> {
    *budget = budget
        .checked_sub(cost)
        .ok_or_else(|| corrupt("decodes to far more than its files hold"))?;
    Ok(())
}

/// Stored field value.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    /// UTF-8 string field.
    Text(String),
    /// Binary field.
    Bytes(Vec<u8>),
    /// Signed integer field.
    Int(i64),
    /// Floating-point field.
    Float(f64),
}

impl Value {
    /// Returns the string value if this is [`Value::Text`].
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Value::Text(text) => Some(text),
            _ => None,
        }
    }
    /// Returns the integer value, parsing [`Value::Text`] if needed.
    pub fn as_int(&self) -> Option<i64> {
        match self {
            Value::Int(value) => Some(*value),
            Value::Text(text) => text.parse().ok(),
            _ => None,
        }
    }
}

/// Stored fields of a single Lucene document, in stored order. Field names may repeat.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Document {
    pub fields: Vec<(String, Value)>,
}

impl Document {
    /// Returns the first stored value for `name`.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.fields.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }
    /// Returns the first text value for `name`.
    pub fn text(&self, name: &str) -> Option<&str> {
        self.get(name).and_then(Value::as_text)
    }
}

fn corrupt(what: impl std::fmt::Display) -> Error {
    Error::Format(format!("Lucene index: {what}"))
}

struct Input<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Input<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self
            .at
            .checked_add(n)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| corrupt("unexpected end of file"))?;
        let out = &self.bytes[self.at..end];
        self.at = end;
        Ok(out)
    }
    fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }
    fn be_u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn le_u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn le_u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn le_u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn vlong(&mut self) -> Result<u64, Error> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            if shift == 63 && b > 1 {
                return Err(corrupt("variable-length integer too large"));
            }
            value |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(corrupt("variable-length integer too long"))
    }
    fn vint(&mut self) -> Result<u32, Error> {
        u32::try_from(self.vlong()?).map_err(|_| corrupt("integer out of range"))
    }
    fn vsize(&mut self) -> Result<usize, Error> {
        Ok(self.vint()? as usize)
    }
    fn string(&mut self) -> Result<String, Error> {
        let len = self.vsize()?;
        String::from_utf8(self.take(len)?.to_vec()).map_err(|_| corrupt("invalid UTF-8 text"))
    }
    /// Parses a Lucene codec header and returns `(codec_name, version)`.
    fn header(&mut self) -> Result<(String, u32), Error> {
        if self.be_u32()? != CODEC_MAGIC {
            return Err(corrupt("missing codec header"));
        }
        let codec = self.string()?;
        let version = self.be_u32()?;
        self.take(16)?; // segment id
        let suffix = self.byte()? as usize;
        self.take(suffix)?;
        Ok((codec, version))
    }
}

fn zigzag(value: u64) -> i64 {
    ((value >> 1) as i64) ^ -((value & 1) as i64)
}

/// A single Lucene segment (`.fdt`, `.fnm`, `.fdm`, etc.), loaded either from
/// loose files or unpacked from a compound `.cfs`/`.cfe` pair.
pub struct Segment {
    /// Segment name (e.g. `_0`).
    pub name: String,
    files: HashMap<String, Vec<u8>>,
    live: Option<Vec<u64>>,
}

impl Segment {
    fn file(&self, suffix: &str) -> Result<&[u8], Error> {
        self.files
            .get(suffix)
            .map(Vec::as_slice)
            .ok_or_else(|| corrupt(format!("segment {} has no {suffix} file", self.name)))
    }

    /// Reads the field-number-to-name mapping from `.fnm`.
    pub fn field_names(&self) -> Result<HashMap<u32, String>, Error> {
        let mut input = Input::new(self.file(".fnm")?);
        let (codec, version) = input.header()?;
        if codec != "Lucene94FieldInfos" || version > 2 {
            return Err(corrupt(format!(
                "unsupported field infos {codec} {version}"
            )));
        }
        let mut names = HashMap::new();
        for _ in 0..input.vint()? {
            let name = input.string()?;
            let number = input.vint()?;
            input.byte()?; // flags
            input.byte()?; // index options
            input.byte()?; // doc values type
            if version >= 2 {
                input.byte()?; // doc values skip index
            }
            input.take(8)?; // doc values generation
            for _ in 0..input.vint()? {
                input.string()?;
                input.string()?;
            }
            if input.vint()? > 0 {
                input.vint()?; // index dimensions
                input.vint()?; // bytes per dimension
            }
            input.vint()?; // vector dimensions
            input.byte()?; // vector encoding
            input.byte()?; // vector similarity
            names.insert(number, name);
        }
        Ok(names)
    }

    /// The bytes of the segment's files.
    fn size(&self) -> usize {
        let files: usize = self.files.values().map(Vec::len).sum();
        files + self.live.as_ref().map_or(0, |live| live.len() * 8)
    }

    /// Reads all live documents in segment order.
    pub fn documents(&self) -> Result<Vec<Document>, Error> {
        self.documents_within(&mut budget_for(self.size()))
    }

    fn documents_within(&self, budget: &mut usize) -> Result<Vec<Document>, Error> {
        let names = self.field_names()?;
        let chunk_size = {
            let mut meta = Input::new(self.file(".fdm")?);
            meta.header()?;
            match meta.vsize()? {
                0 => return Err(corrupt("chunk size of zero")),
                size => size,
            }
        };
        let fdt = self.file(".fdt")?;
        let mut input = Input::new(fdt);
        let (codec, _) = input.header()?;
        let high = match codec.as_str() {
            "Lucene90StoredFieldsHighData" => true,
            "Lucene90StoredFieldsFastData" => false,
            other => return Err(corrupt(format!("unsupported stored fields {other}"))),
        };
        let end = fdt
            .len()
            .checked_sub(FOOTER_LENGTH)
            .ok_or_else(|| corrupt("stored fields file too short"))?;
        let mut documents = Vec::new();
        // One decompressor, block buffer and chunk buffer serve every chunk.
        let mut state = high.then(Box::<DecompressorOxide>::default);
        let mut buffer = Vec::new();
        let mut data = Vec::new();
        // Deleted documents count too: they keep their place in the segment.
        let mut seen = 0usize;
        while input.at < end {
            input.vint()?; // first document of the chunk
            let token = input.vint()?;
            let count = (token >> 2) as usize;
            let sliced = token & 1 != 0;
            if count == 0 {
                break;
            }
            if count > MAX_CHUNK_DOCUMENTS || seen + count > MAX_DOCUMENTS {
                return Err(corrupt("too many documents"));
            }
            let field_counts = read_ints(&mut input, count)?;
            let lengths = read_ints(&mut input, count)?;
            let total = lengths
                .iter()
                .try_fold(0usize, |sum, &l| sum.checked_add(l as usize))
                .ok_or_else(|| corrupt("chunk too large"))?;
            let allowed = (end - input.at.min(end))
                .saturating_mul(MAX_EXPANSION)
                .clamp(1 << 16, MAX_CHUNK_BYTES);
            if total > allowed {
                return Err(corrupt("chunk larger than its file allows"));
            }
            charge(budget, total)?;
            data.clear();
            data.reserve(total);
            if sliced {
                while data.len() < total {
                    let slice = chunk_size.min(total - data.len());
                    decompress(&mut input, slice, &mut state, &mut buffer, &mut data)?;
                }
            } else {
                decompress(&mut input, total, &mut state, &mut buffer, &mut data)?;
            }
            let mut offset = 0;
            for (fields, length) in field_counts.iter().zip(&lengths) {
                let range = offset..offset + *length as usize;
                offset = range.end;
                if self.is_live(seen) {
                    let bytes = data
                        .get(range)
                        .ok_or_else(|| corrupt("document outside its chunk"))?;
                    documents.push(read_document(bytes, *fields as usize, &names, budget)?);
                }
                seen += 1;
            }
        }
        if self
            .live
            .as_ref()
            .is_some_and(|live| live.len() * 64 < seen)
        {
            return Err(corrupt("live documents file shorter than its segment"));
        }
        Ok(documents)
    }

    fn is_live(&self, index: usize) -> bool {
        self.live.as_ref().is_none_or(|live| {
            live.get(index / 64)
                .is_some_and(|word| word >> (index % 64) & 1 == 1)
        })
    }
}

/// Decodes a `StoredFieldsInts` array (document field counts or byte lengths).
fn read_ints(input: &mut Input, count: usize) -> Result<Vec<u32>, Error> {
    if count == 1 {
        return Ok(vec![input.vint()?]);
    }
    const BLOCK: usize = 128;
    let mut values = vec![0u32; count];
    let bits = input.byte()?;
    let (per_long, width) = match bits {
        0 => {
            let value = input.vint()?;
            return Ok(vec![value; count]);
        }
        8 => (8, 8),
        16 => (4, 16),
        32 => (2, 32),
        other => return Err(corrupt(format!("unsupported integer width {other}"))),
    };
    let longs = BLOCK / per_long;
    let mask = if width == 32 {
        u64::from(u32::MAX)
    } else {
        (1u64 << width) - 1
    };
    let mut k = 0;
    while k + BLOCK - 1 < count {
        for i in 0..longs {
            let word = input.le_u64()?;
            for j in 0..per_long {
                let shift = width * (per_long - 1 - j);
                values[k + i + longs * j] = ((word >> shift) & mask) as u32;
            }
        }
        k += BLOCK;
    }
    for value in &mut values[k..] {
        *value = match width {
            8 => u32::from(input.byte()?),
            16 => u32::from(input.le_u16()?),
            _ => input.le_u32()?,
        };
    }
    Ok(values)
}

fn read_document(
    bytes: &[u8],
    fields: usize,
    names: &HashMap<u32, String>,
    budget: &mut usize,
) -> Result<Document, Error> {
    let mut input = Input::new(bytes);
    let mut document = Document::default();
    for _ in 0..fields {
        let info = input.vlong()?;
        let number = (info >> 3) as u32;
        let value = match info & 7 {
            0 => Value::Text(input.string()?),
            1 => {
                let len = input.vsize()?;
                Value::Bytes(input.take(len)?.to_vec())
            }
            2 => Value::Int(zigzag(input.vlong()?)),
            3 => Value::Float(read_zfloat(&mut input)?),
            4 => Value::Int(read_tlong(&mut input)?),
            5 => Value::Float(read_zdouble(&mut input)?),
            other => return Err(corrupt(format!("unknown stored type {other}"))),
        };
        let name = names
            .get(&number)
            .cloned()
            .unwrap_or_else(|| format!("#{number}"));
        // Each field holds its own copy of its name.
        charge(budget, std::mem::size_of::<(String, Value)>() + name.len())?;
        document.fields.push((name, value));
    }
    Ok(document)
}

// Floats and doubles are written by `Lucene90CompressingStoredFieldsWriter`'s
// `writeZFloat` and `writeZDouble`: the top byte first, then the rest as
// little-endian integers of decreasing width.
fn read_zfloat(input: &mut Input) -> Result<f64, Error> {
    let b = input.byte()?;
    Ok(if b == 0xff {
        f64::from(f32::from_bits(input.le_u32()?))
    } else if b & 0x80 != 0 {
        f64::from(i32::from(b & 0x7f) - 1)
    } else {
        let bits = u32::from(b) << 24 | u32::from(input.le_u16()?) << 8 | u32::from(input.byte()?);
        f64::from(f32::from_bits(bits))
    })
}

fn read_zdouble(input: &mut Input) -> Result<f64, Error> {
    let b = input.byte()?;
    Ok(if b == 0xff {
        f64::from_bits(input.le_u64()?)
    } else if b == 0xfe {
        f64::from(f32::from_bits(input.le_u32()?))
    } else if b & 0x80 != 0 {
        f64::from(i32::from(b & 0x7f) - 1)
    } else {
        let bits = u64::from(b) << 56
            | u64::from(input.le_u32()?) << 24
            | u64::from(input.le_u16()?) << 8
            | u64::from(input.byte()?);
        f64::from_bits(bits)
    })
}

fn read_tlong(input: &mut Input) -> Result<i64, Error> {
    let header = input.byte()?;
    let mut bits = u64::from(header & 0x1f);
    if header & 0x20 != 0 {
        bits |= input.vlong()? << 5;
    }
    let value = zigzag(bits);
    let unit = match header & 0xc0 {
        0xc0 => 86_400_000,
        0x80 => 3_600_000,
        0x40 => 1000,
        _ => 1,
    };
    value
        .checked_mul(unit)
        .ok_or_else(|| corrupt("timestamp out of range"))
}

/// Decompresses a chunk slice of `length` bytes (preset dictionary followed by
/// independent blocks) and appends it to `out`. `state` is the DEFLATE
/// decompressor, or `None` for LZ4; `buffer` is scratch space.
fn decompress(
    input: &mut Input,
    length: usize,
    state: &mut Option<Box<DecompressorOxide>>,
    buffer: &mut Vec<u8>,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    let dictionary_length = input.vsize()?;
    let block_length = input.vsize()?;
    if dictionary_length > length || (block_length == 0 && dictionary_length < length) {
        return Err(corrupt("invalid compressed block sizes"));
    }
    // Each block is decoded after the dictionary in the same buffer, which
    // is reused rather than copied for every block.
    buffer.clear();
    buffer.resize(
        dictionary_length + block_length.min(length - dictionary_length),
        0,
    );
    match state {
        Some(state) => {
            let compressed = input.vsize()?;
            inflate(
                state,
                input.take(compressed)?,
                &mut buffer[..dictionary_length],
                0,
            )?;
        }
        None => {
            // The compressed length of the dictionary and of each block;
            // the blocks are read in order, so they are not needed.
            input.vint()?;
            if block_length > 0 {
                for _ in 0..(length - dictionary_length).div_ceil(block_length) {
                    input.vint()?;
                }
            }
            lz4(input, buffer, 0, dictionary_length)?;
        }
    }
    out.extend_from_slice(&buffer[..dictionary_length]);
    let mut done = dictionary_length;
    while done < length {
        let wanted = block_length.min(length - done);
        let block = &mut buffer[..dictionary_length + wanted];
        match state {
            Some(state) => {
                let compressed = input.vsize()?;
                inflate(state, input.take(compressed)?, block, dictionary_length)?;
            }
            None => lz4(input, block, dictionary_length, wanted)?,
        }
        out.extend_from_slice(&block[dictionary_length..]);
        done += wanted;
    }
    Ok(())
}

/// Inflates raw DEFLATE data into `out[start..]`, using `out[..start]` as the preset dictionary.
fn inflate(
    state: &mut DecompressorOxide,
    data: &[u8],
    out: &mut [u8],
    start: usize,
) -> Result<(), Error> {
    use miniz_oxide::inflate::{
        core::{decompress, inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF},
        TINFLStatus,
    };
    let length = out.len() - start;
    if data.is_empty() {
        return if length == 0 {
            Ok(())
        } else {
            Err(corrupt("missing compressed data"))
        };
    }
    state.init();
    let (status, _, written) = decompress(
        state,
        data,
        out,
        start,
        TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
    );
    if status != TINFLStatus::Done || written != length {
        return Err(corrupt(format!("could not inflate a block ({status:?})")));
    }
    Ok(())
}

/// Decodes a Lucene LZ4 block of `length` bytes into `out[start..]`, using `out[..start]` as dictionary.
fn lz4(input: &mut Input, out: &mut [u8], start: usize, length: usize) -> Result<(), Error> {
    let end = start + length;
    let mut at = start;
    // At least one sequence, even for no bytes: Lucene writes an empty one.
    loop {
        let token = input.byte()?;
        let literals = lz4_length(input, usize::from(token >> 4))?;
        if literals > end - at {
            return Err(corrupt("LZ4 literals overflow"));
        }
        out[at..at + literals].copy_from_slice(input.take(literals)?);
        at += literals;
        if at >= end {
            break;
        }
        let distance = usize::from(input.le_u16()?);
        let matched = lz4_length(input, usize::from(token & 0x0f))?.saturating_add(4);
        if distance == 0 || distance > at || matched > end - at {
            return Err(corrupt("invalid LZ4 match"));
        }
        for i in at..at + matched {
            out[i] = out[i - distance];
        }
        at += matched;
        if at >= end {
            break;
        }
    }
    Ok(())
}

/// Reads an LZ4 extended length (when the 4-bit token nibble is 15).
fn lz4_length(input: &mut Input, mut length: usize) -> Result<usize, Error> {
    if length == 15 {
        loop {
            let b = input.byte()?;
            length = length.saturating_add(usize::from(b));
            if b != 0xff {
                break;
            }
        }
    }
    Ok(length)
}

/// Returns `true` if `file` is needed to read stored fields.
pub fn wanted(file: &str) -> bool {
    file.starts_with('_')
        && [".fdt", ".fdm", ".fnm", ".cfs", ".cfe", ".liv"]
            .iter()
            .any(|suffix| file.ends_with(suffix))
}

/// Loads all segments from an index directory, ordered oldest first.
pub fn segments(dir: &Path) -> Result<Vec<Segment>, Error> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if let Some(file) = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|f| wanted(f))
        {
            files.push((file.to_owned(), std::fs::read(&path)?));
        }
    }
    segments_in(files)
}

/// Loads segments from in-memory `(filename, bytes)` pairs, ordered oldest first.
///
/// Unrelated index files are ignored. Expects a clean index without stale
/// unreferenced segments (as found in book packages or closed indexes).
pub fn segments_in(files: Vec<(String, Vec<u8>)>) -> Result<Vec<Segment>, Error> {
    let mut loose: BTreeMap<String, HashMap<String, Vec<u8>>> = BTreeMap::new();
    let mut live: HashMap<String, (u64, Vec<u8>)> = HashMap::new();
    for (file, bytes) in files {
        let Some(rest) = file.strip_prefix('_') else {
            continue;
        };
        let split = rest.find(['.', '_']).unwrap_or(rest.len());
        let name = format!("_{}", &rest[..split]);
        let suffix = rest[split..].to_owned();
        if let Some(generation) = suffix
            .strip_suffix(".liv")
            .and_then(|g| g.strip_prefix('_'))
        {
            let generation = u64::from_str_radix(generation, 36).unwrap_or(0);
            if live.get(&name).is_none_or(|(old, _)| generation > *old) {
                live.insert(name.clone(), (generation, bytes));
            }
            continue;
        }
        if [".fdt", ".fdm", ".fnm", ".cfs", ".cfe"].contains(&suffix.as_str()) {
            loose.entry(name).or_default().insert(suffix, bytes);
        }
    }
    let mut out = Vec::new();
    for (name, mut files) in loose {
        if let (Some(entries), Some(data)) = (files.remove(".cfe"), files.remove(".cfs")) {
            files.extend(compound(&entries, &data)?);
        }
        let live = match live.remove(&name) {
            Some((_, bytes)) => Some(live_docs(&bytes)?),
            None => None,
        };
        out.push(Segment { name, files, live });
    }
    // Segment names count up in base 36, so newer segments sort later.
    out.sort_by_key(|s| u64::from_str_radix(&s.name[1..], 36).unwrap_or(0));
    Ok(out)
}

fn compound(entries: &[u8], data: &[u8]) -> Result<HashMap<String, Vec<u8>>, Error> {
    let mut input = Input::new(entries);
    input.header()?;
    let mut files = HashMap::new();
    for _ in 0..input.vint()? {
        let suffix = input.string()?;
        let offset = usize::try_from(input.le_u64()?);
        let length = usize::try_from(input.le_u64()?);
        let bytes = offset
            .ok()
            .zip(length.ok())
            .and_then(|(offset, length)| data.get(offset..offset.checked_add(length)?))
            .ok_or_else(|| corrupt("compound entry outside its file"))?;
        if [".fdt", ".fdm", ".fnm"].contains(&suffix.as_str())
            && files.insert(suffix, bytes.to_vec()).is_some()
        {
            return Err(corrupt("compound file lists a file twice"));
        }
    }
    Ok(files)
}

fn live_docs(bytes: &[u8]) -> Result<Vec<u64>, Error> {
    let mut input = Input::new(bytes);
    input.header()?;
    let words = bytes
        .len()
        .checked_sub(input.at + FOOTER_LENGTH)
        .filter(|n| n % 8 == 0)
        .ok_or_else(|| corrupt("damaged live documents file"))?
        / 8;
    (0..words).map(|_| input.le_u64()).collect()
}

/// Reads all live documents from an index directory, ordered oldest segment first.
pub fn read_documents(dir: &Path) -> Result<Vec<Document>, Error> {
    documents_of(segments(dir)?)
}

/// Reads all live documents from `segments` in order.
pub fn documents_of(segments: Vec<Segment>) -> Result<Vec<Document>, Error> {
    let mut budget = budget_for(segments.iter().map(Segment::size).sum());
    let mut documents = Vec::new();
    for segment in segments {
        documents.extend(segment.documents_within(&mut budget)?);
        if documents.len() > MAX_DOCUMENTS {
            return Err(corrupt("too many documents"));
        }
    }
    Ok(documents)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Lucene's `writeZFloat` and `writeZDouble`, to check the readers against.
    fn z_float(f: f32) -> Vec<u8> {
        let bits = f.to_bits();
        if f == (f as i32) as f32 && (-1..=0x7d).contains(&(f as i32)) && bits != 0x8000_0000 {
            vec![0x80 | (f as i32 + 1) as u8]
        } else if bits >> 31 == 0 {
            let mut out = vec![(bits >> 24) as u8];
            out.extend_from_slice(&((bits >> 8) as u16).to_le_bytes());
            out.push(bits as u8);
            out
        } else {
            [&[0xff][..], &bits.to_le_bytes()].concat()
        }
    }

    fn z_double(d: f64) -> Vec<u8> {
        let bits = d.to_bits();
        if d == f64::from(d as i32) && (-1..=0x7c).contains(&(d as i32)) && bits != 1 << 63 {
            vec![0x80 | (d as i32 + 1) as u8]
        } else if d == f64::from(d as f32) {
            [&[0xfe][..], &(d as f32).to_bits().to_le_bytes()].concat()
        } else if bits >> 63 == 0 {
            let mut out = vec![(bits >> 56) as u8];
            out.extend_from_slice(&((bits >> 24) as u32).to_le_bytes());
            out.extend_from_slice(&((bits >> 8) as u16).to_le_bytes());
            out.push(bits as u8);
            out
        } else {
            [&[0xff][..], &bits.to_le_bytes()].concat()
        }
    }

    #[test]
    fn floats_and_doubles_read_as_lucene_writes_them() {
        for f in [1.5f32, 3.75, 1e-20, 123456.79, -2.5, 7.0, -1.0, 0.0] {
            let bytes = z_float(f);
            assert_eq!(
                read_zfloat(&mut Input::new(&bytes)).unwrap(),
                f64::from(f),
                "{f}"
            );
        }
        for d in [
            0.1,
            1e300,
            2.5e-300,
            -1e-300,
            2.5,
            100.0,
            -7.25,
            0.3333333333333333,
        ] {
            let bytes = z_double(d);
            assert_eq!(read_zdouble(&mut Input::new(&bytes)).unwrap(), d, "{d}");
        }
    }

    #[test]
    fn out_of_range_numbers_are_errors() {
        // A day count whose milliseconds do not fit in an i64.
        let mut tlong = vec![0xc0 | 0x20];
        tlong.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f]);
        assert!(read_tlong(&mut Input::new(&tlong)).is_err());
        assert_eq!(read_tlong(&mut Input::new(&[0x40 | 4])).unwrap(), 2000);

        let mut vlong = vec![0xff; 9];
        vlong.push(0x01);
        assert_eq!(Input::new(&vlong).vlong().unwrap(), u64::MAX);
        *vlong.last_mut().unwrap() = 0x02;
        assert!(Input::new(&vlong).vlong().is_err());
    }
}
