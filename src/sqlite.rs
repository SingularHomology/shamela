//! A read-only reader for the SQLite 3 file format, enough to scan ordinary
//! tables, which is all Shamela's book databases and `master.db` need.
//!
//! No SQL is run. A table is looked up in the schema and its rows are read in
//! rowid order, decoding only the columns asked for and handing each row to
//! the caller without keeping it.
//!
//! A damaged or hostile file costs work and memory in proportion to its size:
//! a scan reads each page at most once, cells on a page may not share bytes,
//! and the text a scan hands out, defaults included, is limited to a few times
//! the size of the file.

use std::{borrow::Cow, ops::ControlFlow};

/// The most rows one scan reads: as many as a book's Lucene documents.
const MAX_ROWS: usize = 1 << 21;

/// The longest table definition read. Shamela's are a few hundred bytes.
const MAX_SQL: usize = 256 << 10;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value<'a> {
    Null,
    Integer(i64),
    Real(f64),
    Text(Cow<'a, str>),
    Blob(Cow<'a, [u8]>),
}

impl Value<'_> {
    /// The same value, lending any text instead of copying it.
    fn lend(&self) -> Value<'_> {
        match self {
            Value::Null => Value::Null,
            Value::Integer(n) => Value::Integer(*n),
            Value::Real(r) => Value::Real(*r),
            Value::Text(t) => Value::Text(Cow::Borrowed(t)),
            Value::Blob(b) => Value::Blob(Cow::Borrowed(b)),
        }
    }

    fn len(&self) -> usize {
        match self {
            Value::Text(t) => t.len(),
            Value::Blob(b) => b.len(),
            _ => 0,
        }
    }
}

/// How a column converts the values stored in it, from its declared type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Affinity {
    Integer,
    Text,
    Blob,
    Real,
    Numeric,
}

impl Affinity {
    /// SQLite's rules, in SQLite's order: "INT" first, so "POINT" is an integer.
    fn of(declared: &str) -> Self {
        let declared = declared.to_ascii_uppercase();
        let has = |words: &[&str]| words.iter().any(|w| declared.contains(w));
        if has(&["INT"]) {
            Self::Integer
        } else if has(&["CHAR", "CLOB", "TEXT"]) {
            Self::Text
        } else if has(&["BLOB"]) || declared.trim().is_empty() {
            Self::Blob
        } else if has(&["REAL", "FLOA", "DOUB"]) {
            Self::Real
        } else {
            Self::Numeric
        }
    }
}

#[derive(Debug)]
struct Column {
    name: String,
    affinity: Affinity,
    /// The value of rows written before the column was added.
    default: Value<'static>,
}

#[derive(Debug)]
pub(crate) struct Table {
    root: u32,
    columns: Vec<Column>,
    /// The `INTEGER PRIMARY KEY` column, whose value is the rowid.
    rowid: Option<usize>,
}

impl Table {
    fn column(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub(crate) fn affinity(&self, column: &str) -> Option<Affinity> {
        Some(self.columns[self.column(column)?].affinity)
    }
}

/// Which fields of a record to decode, and where each goes in a row.
struct Plan {
    /// For each column up to the last one wanted, its first slot in the row.
    slot: Vec<Option<usize>>,
    /// The column in each slot of the row.
    wanted: Vec<usize>,
}

impl Plan {
    fn new(wanted: &[usize]) -> Self {
        let mut slot = vec![None; wanted.iter().max().map_or(0, |&c| c + 1)];
        for (s, &c) in wanted.iter().enumerate() {
            slot[c].get_or_insert(s);
        }
        Self {
            slot,
            wanted: wanted.to_vec(),
        }
    }
}

/// An emptied row's allocation, free of the record it borrowed from.
fn recycle_into(mut row: Vec<Value<'_>>) -> Vec<Value<'static>> {
    row.clear();
    // Collecting a vector's emptied iterator reuses its allocation.
    row.into_iter().map(|_| Value::Null).collect()
}

/// An interior page on the way down to the current one.
struct Interior<'a> {
    page: &'a [u8],
    pointers: usize,
    count: usize,
    right: u32,
    /// The next child to visit; `count` is the rightmost one.
    next: usize,
}

pub(crate) struct Database<'a> {
    bytes: &'a [u8],
    page_size: usize,
    /// The bytes of each page that hold data, before any reserved tail.
    usable: usize,
    pages: usize,
    /// `Some(true)` for UTF-16LE text, `Some(false)` for UTF-16BE.
    utf16: Option<bool>,
}

impl<'a> Database<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Result<Self, String> {
        let header = bytes
            .get(..100)
            .filter(|h| h.starts_with(b"SQLite format 3\0"))
            .ok_or("not an SQLite database")?;
        let page_size = match u16::from_be_bytes([header[16], header[17]]) {
            1 => 65536,
            n => usize::from(n),
        };
        if !page_size.is_power_of_two() || page_size < 512 {
            return Err(format!("invalid page size {page_size}"));
        }
        if header[19] > 2 {
            return Err(format!(
                "file format version {} is not supported",
                header[19]
            ));
        }
        // Fixed by the file format; the overflow arithmetic depends on them.
        if header[21..24] != [64, 32, 32] {
            return Err("invalid payload fractions".into());
        }
        let usable = page_size - usize::from(header[20]);
        if usable < 480 {
            return Err("too many reserved bytes per page".into());
        }
        let utf16 = match be32(header, 56)? {
            0 | 1 => None,
            2 => Some(true),
            3 => Some(false),
            n => return Err(format!("unknown text encoding {n}")),
        };
        Ok(Self {
            bytes,
            page_size,
            usable,
            pages: bytes.len().div_ceil(page_size),
            utf16,
        })
    }

    /// Finds an ordinary table by name, ignoring ASCII case as SQLite does.
    pub(crate) fn table(&self, name: &str) -> Result<Table, String> {
        let schema = Table {
            root: 1,
            columns: ["type", "name", "tbl_name", "rootpage", "sql"]
                .map(|name| Column {
                    name: name.into(),
                    affinity: Affinity::Blob,
                    default: Value::Null,
                })
                .into(),
            rowid: None,
        };
        let (names, details) = (Plan::new(&[0, 1]), Plan::new(&[3, 4]));
        let mut found = None;
        self.scan(1, |rowid, payload| {
            let row = self.record(&schema, &names, rowid, payload, Vec::new())?;
            let is =
                |v: &Value, text: &str| matches!(v, Value::Text(t) if t.eq_ignore_ascii_case(text));
            if !(is(&row[0], "table") && is(&row[1], name)) {
                return Ok(ControlFlow::Continue(()));
            }
            let row = self.record(&schema, &details, rowid, payload, Vec::new())?;
            // Virtual tables have no pages of their own, and page 1 is the schema's.
            let root = match row[0] {
                Value::Integer(n) => u32::try_from(n).ok().filter(|&n| n > 1),
                _ => None,
            };
            let sql = match &row[1] {
                Value::Text(sql) if sql.len() > MAX_SQL => {
                    Err(format!("{name} has too long a definition"))
                }
                Value::Text(sql) => Ok(sql.to_string()),
                _ => Err(format!("{name} has no definition")),
            };
            found = Some((root, sql));
            Ok(ControlFlow::Break(()))
        })?;
        let (root, sql) = found.ok_or_else(|| format!("no such table: {name}"))?;
        let root = root.ok_or_else(|| format!("{name} is not an ordinary table"))?;
        let (columns, rowid) = columns(&sql?)?;
        Ok(Table {
            root,
            columns,
            rowid,
        })
    }

    /// Hands each row of `table` to `row` in rowid order, holding the values
    /// of `columns`.
    pub(crate) fn for_each(
        &self,
        table: &Table,
        columns: &[&str],
        mut row: impl FnMut(&[Value<'_>]),
    ) -> Result<(), String> {
        self.try_for_each(table, columns, |values| {
            row(values);
            ControlFlow::Continue(())
        })
    }

    /// [`Self::for_each`], until `row` breaks off.
    pub(crate) fn try_for_each(
        &self,
        table: &Table,
        columns: &[&str],
        mut row: impl FnMut(&[Value<'_>]) -> ControlFlow<()>,
    ) -> Result<(), String> {
        let wanted = columns
            .iter()
            .map(|name| table.column(name).ok_or(format!("no such column: {name}")))
            .collect::<Result<Vec<_>, _>>()?;
        let plan = Plan::new(&wanted);
        // Text is at most three times its stored size, as U+FFFD for each bad
        // byte; the rest leaves room for defaults.
        let mut budget = self.bytes.len().saturating_mul(3).saturating_add(1 << 20);
        // One row's values at a time, in an allocation kept from row to row.
        let mut spare: Vec<Value<'static>> = Vec::with_capacity(plan.wanted.len());
        self.scan(table.root, |rowid, payload| {
            let values = self.record(table, &plan, rowid, payload, std::mem::take(&mut spare))?;
            budget = values
                .iter()
                .try_fold(budget, |left, v| left.checked_sub(v.len()))
                .ok_or("the table holds more text than the file")?;
            let flow = row(&values);
            spare = recycle_into(values);
            Ok(flow)
        })
    }

    /// Hands each row's rowid and record to `row`, walking the table's tree
    /// in order, until `row` breaks off.
    fn scan(
        &self,
        root: u32,
        mut row: impl FnMut(i64, &[u8]) -> Result<ControlFlow<()>, String>,
    ) -> Result<(), String> {
        let mut seen = vec![0u64; self.pages.div_ceil(64)];
        // The bytes of the current page that its cells take up.
        let mut taken = vec![0u64; self.usable.div_ceil(64)];
        let mut payload = Vec::new();
        let mut rows = 0;
        let mut path: Vec<Interior<'a>> = Vec::new();
        let mut next = Some(root);
        loop {
            if let Some(number) = next.take() {
                let page = self.page(number, &mut seen)?;
                let start = if number == 1 { 100 } else { 0 };
                let interior = match page[start] {
                    0x05 => true,
                    0x0d => false,
                    _ => return Err(format!("page {number} is not part of a table")),
                };
                let count = usize::from(be16(page, start + 3)?);
                let pointers = start + if interior { 12 } else { 8 };
                let content = pointers + 2 * count;
                if content > page.len() {
                    return Err(format!("page {number} has more cells than fit"));
                }
                taken.fill(0);
                // Each cell lies after the pointers and shares no byte with another.
                let mut take = |from: usize, to: usize| {
                    if from < content || to > page.len() || !claim(&mut taken, from, to) {
                        return Err(format!("page {number} has overlapping cells"));
                    }
                    Ok(())
                };
                let cell = |i: usize| be16(page, pointers + 2 * i).map(usize::from);
                if interior {
                    for i in 0..count {
                        let from = cell(i)?;
                        let mut at = from + 4;
                        varint(page, &mut at)?;
                        take(from, at)?;
                    }
                    path.push(Interior {
                        page,
                        pointers,
                        count,
                        right: be32(page, start + 8)?,
                        next: 0,
                    });
                } else {
                    for i in 0..count {
                        rows += 1;
                        if rows > MAX_ROWS {
                            return Err(format!("more than {MAX_ROWS} rows"));
                        }
                        let from = cell(i)?;
                        let mut at = from;
                        let size = varint(page, &mut at)?;
                        let rowid = varint(page, &mut at)? as i64;
                        let size = usize::try_from(size)
                            .ok()
                            .filter(|&s| s <= self.bytes.len())
                            .ok_or("a record is larger than the file")?;
                        let local = self.local_size(size);
                        let overflow = if local < size { 4 } else { 0 };
                        take(from, at + local + overflow)?;
                        let here = &page[at..at + local];
                        let flow = if overflow == 0 {
                            row(rowid, here)?
                        } else {
                            payload.clear();
                            payload.extend_from_slice(here);
                            let mut next = be32(page, at + local)?;
                            while payload.len() < size {
                                let overflow = self.page(next, &mut seen)?;
                                next = be32(overflow, 0)?;
                                let take = (size - payload.len()).min(self.usable - 4);
                                payload.extend_from_slice(&overflow[4..4 + take]);
                            }
                            row(rowid, &payload)?
                        };
                        if flow.is_break() {
                            return Ok(());
                        }
                    }
                }
            }
            let Some(up) = path.last_mut() else {
                return Ok(());
            };
            if up.next < up.count {
                let at = usize::from(be16(up.page, up.pointers + 2 * up.next)?);
                next = Some(be32(up.page, at)?);
            } else if up.next == up.count {
                next = Some(up.right);
            } else {
                path.pop();
                continue;
            }
            up.next += 1;
        }
    }

    /// The usable part of a page by number, refused if this scan has already
    /// read it: a tree or overflow chain that loops or shares pages is damaged.
    fn page(&self, number: u32, seen: &mut [u64]) -> Result<&'a [u8], String> {
        let index = (number as usize)
            .checked_sub(1)
            .filter(|&i| i < self.pages)
            .ok_or_else(|| format!("page {number} is outside the file"))?;
        let bit = 1 << (index % 64);
        if seen[index / 64] & bit != 0 {
            return Err(format!("page {number} is reached twice"));
        }
        seen[index / 64] |= bit;
        let start = index * self.page_size;
        self.bytes
            .get(start..start + self.page_size)
            .map(|page| &page[..self.usable])
            .ok_or_else(|| format!("page {number} is truncated"))
    }

    /// How much of a record of `size` bytes is kept on its leaf page.
    fn local_size(&self, size: usize) -> usize {
        let max = self.usable - 35;
        if size <= max {
            return size;
        }
        let min = (self.usable - 12) * 32 / 255 - 23;
        let rest = min + (size - min) % (self.usable - 4);
        if rest <= max {
            rest
        } else {
            min
        }
    }

    /// Decodes the fields of a record that `plan` asks for.
    fn record<'r>(
        &self,
        table: &'r Table,
        plan: &Plan,
        rowid: i64,
        record: &'r [u8],
        mut row: Vec<Value<'r>>,
    ) -> Result<Vec<Value<'r>>, String> {
        // Each slot starts as its column's default, which rows written before
        // the column was added do not hold, and each wanted field replaces
        // the default in the first slot of its column.
        row.clear();
        row.extend(
            plan.wanted
                .iter()
                .map(|&column| table.columns[column].default.lend()),
        );
        let mut at = 0;
        let header = usize::try_from(varint(record, &mut at)?)
            .ok()
            .filter(|&h| h >= at && h <= record.len())
            .ok_or("invalid record header")?;
        let types = &record[..header];
        let mut body = header;
        // Fields after the last one wanted are not read.
        for field in 0..plan.slot.len() {
            if at == header {
                break;
            }
            let serial = varint(types, &mut at)?;
            let length = match serial {
                0 | 8 | 9 => 0,
                1..=4 => serial as usize,
                5 => 6,
                6 | 7 => 8,
                10 | 11 => return Err("reserved field type".into()),
                n => usize::try_from((n - 12) / 2).map_err(|_| "field too large")?,
            };
            let data = record
                .get(body..)
                .and_then(|rest| rest.get(..length))
                .ok_or("a field runs past its record")?;
            body += length;
            if let Some(slot) = plan.slot[field] {
                row[slot] = match self.value(serial, data) {
                    // A whole number in a REAL column is stored as an integer to save space.
                    Value::Integer(n)
                        if table
                            .columns
                            .get(field)
                            .is_some_and(|c| c.affinity == Affinity::Real) =>
                    {
                        Value::Real(n as f64)
                    }
                    value => value,
                };
            }
        }
        for (slot, &column) in plan.wanted.iter().enumerate() {
            let first = plan.slot[column].unwrap_or(slot);
            if Some(column) == table.rowid {
                row[slot] = Value::Integer(rowid);
            } else if first < slot {
                row[slot] = row[first].clone();
            }
        }
        Ok(row)
    }

    fn value<'r>(&self, serial: u64, data: &'r [u8]) -> Value<'r> {
        match serial {
            0 => Value::Null,
            8 => Value::Integer(0),
            9 => Value::Integer(1),
            1..=6 => {
                let sign = if data[0] & 0x80 == 0 { 0 } else { -1 };
                Value::Integer(data.iter().fold(sign, |n, &b| (n << 8) | i64::from(b)))
            }
            7 => {
                let mut bits = [0; 8];
                bits.copy_from_slice(data);
                match f64::from_be_bytes(bits) {
                    r if r.is_nan() => Value::Null,
                    r => Value::Real(r),
                }
            }
            n if n % 2 == 0 => Value::Blob(Cow::Borrowed(data)),
            _ => Value::Text(match self.utf16 {
                None => String::from_utf8_lossy(data),
                Some(little) => Cow::Owned(
                    char::decode_utf16(data.chunks_exact(2).map(|p| {
                        if little {
                            u16::from_le_bytes([p[0], p[1]])
                        } else {
                            u16::from_be_bytes([p[0], p[1]])
                        }
                    }))
                    .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect(),
                ),
            }),
        }
    }
}

/// Marks bytes `from..to` as taken, unless any of them already is.
fn claim(taken: &mut [u64], from: usize, to: usize) -> bool {
    if from >= to {
        return false;
    }
    let (first, last) = (from / 64, (to - 1) / 64);
    let mask = |word: usize| {
        let low = if word == first { from % 64 } else { 0 };
        let high = if word == last { (to - 1) % 64 } else { 63 };
        (u64::MAX >> (63 - high)) & (u64::MAX << low)
    };
    let words = &mut taken[first..=last];
    if words
        .iter()
        .zip(first..)
        .any(|(word, w)| word & mask(w) != 0)
    {
        return false;
    }
    for (word, w) in words.iter_mut().zip(first..) {
        *word |= mask(w);
    }
    true
}

fn be16(bytes: &[u8], at: usize) -> Result<u16, String> {
    match bytes.get(at..).and_then(|b| b.get(..2)) {
        Some(&[a, b]) => Ok(u16::from_be_bytes([a, b])),
        _ => Err("truncated page".into()),
    }
}

fn be32(bytes: &[u8], at: usize) -> Result<u32, String> {
    match bytes.get(at..).and_then(|b| b.get(..4)) {
        Some(&[a, b, c, d]) => Ok(u32::from_be_bytes([a, b, c, d])),
        _ => Err("truncated page".into()),
    }
}

/// SQLite's variable-length integer: up to eight bytes of seven bits, then
/// one of eight.
fn varint(bytes: &[u8], at: &mut usize) -> Result<u64, String> {
    // Most numbers in a record fit in one byte.
    if let Some(&byte) = bytes.get(*at).filter(|&&b| b < 0x80) {
        *at += 1;
        return Ok(u64::from(byte));
    }
    let mut next = || {
        let byte = *bytes.get(*at).ok_or("truncated number")?;
        *at += 1;
        Ok::<_, String>(byte)
    };
    let mut value = 0u64;
    for _ in 0..8 {
        let byte = next()?;
        value = (value << 7) | u64::from(byte & 0x7f);
        if byte < 0x80 {
            return Ok(value);
        }
    }
    Ok((value << 8) | u64::from(next()?))
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Word(String),
    /// An identifier in "double quotes", `backticks` or [brackets].
    Quoted(String),
    /// A 'string literal'.
    Text(String),
    Number(String),
    Symbol(char),
}

impl Token {
    fn is(&self, keyword: &str) -> bool {
        matches!(self, Token::Word(w) if w.eq_ignore_ascii_case(keyword))
    }

    fn name(&self) -> Option<&str> {
        match self {
            Token::Word(s) | Token::Quoted(s) | Token::Text(s) => Some(s),
            _ => None,
        }
    }
}

fn tokens(sql: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {}
            '-' if chars.peek() == Some(&'-') => {
                chars.by_ref().find(|&c| c == '\n');
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut star = false;
                for c in chars.by_ref() {
                    if star && c == '/' {
                        break;
                    }
                    star = c == '*';
                }
            }
            '\'' | '"' | '`' | '[' => {
                let close = if c == '[' { ']' } else { c };
                let mut text = String::new();
                while let Some(c) = chars.next() {
                    if c == close {
                        // A doubled quote stands for itself; brackets have no escape.
                        if close != ']' && chars.peek() == Some(&close) {
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    text.push(c);
                }
                out.push(if c == '\'' {
                    Token::Text(text)
                } else {
                    Token::Quoted(text)
                });
            }
            c if c.is_ascii_digit()
                || (c == '.' && chars.peek().is_some_and(char::is_ascii_digit)) =>
            {
                let mut text = String::from(c);
                while let Some(&c) = chars.peek() {
                    let hex = text.len() > 1 && text[..2].eq_ignore_ascii_case("0x");
                    let exponent = !hex && matches!(text.chars().last(), Some('e' | 'E'));
                    if c.is_ascii_alphanumeric() || c == '.' || (exponent && (c == '+' || c == '-'))
                    {
                        text.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                out.push(Token::Number(text));
            }
            c if c.is_alphanumeric() || c == '_' || c == '$' => {
                let mut text = String::from(c);
                while let Some(&c) = chars.peek() {
                    if c.is_alphanumeric() || c == '_' || c == '$' {
                        text.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                out.push(Token::Word(text));
            }
            c => out.push(Token::Symbol(c)),
        }
    }
    out
}

/// The tokens outside parentheses, with their positions.
fn top_level(tokens: &[Token]) -> impl Iterator<Item = (usize, &Token)> {
    let mut depth = 0usize;
    tokens.iter().enumerate().filter(move |(_, t)| {
        let outside = depth == 0;
        match t {
            Token::Symbol('(') => depth += 1,
            Token::Symbol(')') => depth = depth.saturating_sub(1),
            _ => {}
        }
        outside
    })
}

/// Splits `tokens` at the commas outside parentheses.
fn split_list(tokens: &[Token]) -> Vec<&[Token]> {
    let mut parts = Vec::new();
    let mut start = 0;
    for (i, token) in top_level(tokens) {
        if *token == Token::Symbol(',') {
            parts.push(&tokens[start..i]);
            start = i + 1;
        }
    }
    parts.push(&tokens[start..]);
    parts
}

/// What is inside the parentheses that `tokens` starts with.
fn group(tokens: &[Token]) -> Option<&[Token]> {
    if tokens.first() != Some(&Token::Symbol('(')) {
        return None;
    }
    let mut depth = 0usize;
    for (i, token) in tokens.iter().enumerate() {
        match token {
            Token::Symbol('(') => depth += 1,
            Token::Symbol(')') => {
                depth -= 1;
                if depth == 0 {
                    return Some(&tokens[1..i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Where `PRIMARY KEY` starts in `tokens`, outside parentheses.
fn primary_key(tokens: &[Token]) -> Option<usize> {
    top_level(tokens)
        .find(|&(i, t)| t.is("PRIMARY") && tokens.get(i + 1).is_some_and(|k| k.is("KEY")))
        .map(|(i, _)| i)
}

/// Keywords that end a column's type and begin its constraints.
const CONSTRAINTS: [&str; 11] = [
    "CONSTRAINT",
    "PRIMARY",
    "NOT",
    "NULL",
    "UNIQUE",
    "CHECK",
    "DEFAULT",
    "COLLATE",
    "REFERENCES",
    "GENERATED",
    "AS",
];

/// The tokens of `tokens` up to the first constraint keyword outside parentheses.
fn until_constraint(tokens: &[Token]) -> &[Token] {
    let end = top_level(tokens)
        .find(|(_, t)| CONSTRAINTS.iter().any(|k| t.is(k)))
        .map_or(tokens.len(), |(i, _)| i);
    &tokens[..end]
}

/// The columns of a `CREATE TABLE` statement, and which of them is the rowid.
fn columns(sql: &str) -> Result<(Vec<Column>, Option<usize>), String> {
    let tokens = tokens(sql);
    let open = tokens
        .iter()
        .position(|t| *t == Token::Symbol('('))
        .ok_or("a table definition has no columns")?;
    let list = group(&tokens[open..]).ok_or("a table definition is not closed")?;
    let options = &tokens[open + list.len() + 2..];
    if options
        .windows(2)
        .any(|w| w[0].is("WITHOUT") && w[1].is("ROWID"))
    {
        return Err("WITHOUT ROWID tables are not supported".into());
    }

    let mut columns = Vec::new();
    // Whether each column's declared type is exactly INTEGER, as the rowid's must be.
    let mut integer = Vec::new();
    let mut rowid = None;
    let mut table_key = None;
    for definition in split_list(list) {
        let first = definition.first().ok_or("an empty column definition")?;
        if ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"]
            .iter()
            .any(|k| first.is(k))
        {
            if let Some(at) = primary_key(definition) {
                let keys = group(&definition[at + 2..]).unwrap_or(&[]);
                if let [only] = split_list(keys)[..] {
                    table_key = only.first().and_then(Token::name).map(str::to_owned);
                }
            }
            continue;
        }
        let name = first.name().ok_or("a column has no name")?.to_owned();
        let declared = until_constraint(&definition[1..]);
        let constraints = &definition[1 + declared.len()..];
        if top_level(constraints).any(|(_, t)| t.is("GENERATED") || t.is("AS")) {
            return Err("generated columns are not supported".into());
        }
        let declared_text: Vec<&str> = declared
            .iter()
            .map(|t| match t {
                Token::Word(s) | Token::Quoted(s) | Token::Text(s) | Token::Number(s) => s.as_str(),
                Token::Symbol('(') => "(",
                Token::Symbol(_) => " ",
            })
            .collect();
        let affinity = Affinity::of(&declared_text.join(" "));
        let is_integer =
            matches!(declared, [t] if t.name().is_some_and(|n| n.eq_ignore_ascii_case("INTEGER")));
        // A quirk SQLite keeps: INTEGER PRIMARY KEY DESC is not the rowid.
        if is_integer
            && primary_key(constraints)
                .is_some_and(|at| !constraints.get(at + 2).is_some_and(|t| t.is("DESC")))
        {
            rowid = Some(columns.len());
        }
        // The last DEFAULT counts; ON DELETE SET DEFAULT is not one.
        let default = top_level(constraints)
            .filter(|&(i, t)| t.is("DEFAULT") && !(i > 0 && constraints[i - 1].is("SET")))
            .last()
            .map_or(Value::Null, |(at, _)| {
                literal(until_constraint(&constraints[at + 1..]), affinity)
            });
        columns.push(Column {
            name,
            affinity,
            default,
        });
        integer.push(is_integer);
    }
    if let Some(key) = table_key {
        let column = columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(&key));
        if let Some(i) = column.filter(|&i| integer[i]) {
            rowid = rowid.or(Some(i));
        }
    }
    Ok((columns, rowid))
}

/// A DEFAULT value as SQLite reads it for rows written before the column was
/// added. Anything but a plain literal would need evaluating, and reads as NULL.
fn literal(mut tokens: &[Token], affinity: Affinity) -> Value<'static> {
    while let Some(inner) = group(tokens).filter(|inner| inner.len() + 2 == tokens.len()) {
        tokens = inner;
    }
    while let [Token::Symbol('+'), rest @ ..] = tokens {
        tokens = rest;
    }
    match tokens {
        [Token::Symbol('-'), Token::Number(n)] => number_literal(n, true, affinity),
        [Token::Number(n)] => number_literal(n, false, affinity),
        [Token::Text(s)] => with_affinity(s, affinity),
        [t] if t.is("TRUE") => integer_literal(1, affinity),
        [t] if t.is("FALSE") => integer_literal(0, affinity),
        [t, Token::Text(hex)] if t.is("X") => {
            hex_blob(hex).map_or(Value::Null, |b| Value::Blob(Cow::Owned(b)))
        }
        _ => Value::Null,
    }
}

/// A number written in SQL. SQLite reads a hexadecimal one, or a decimal
/// one that fits in 32 bits, as an integer, and any other as the text it was
/// written as, then applies the column's affinity: for a column with none,
/// numeric, but without turning reals into integers.
fn number_literal(written: &str, negative: bool, affinity: Affinity) -> Value<'static> {
    let integer = match written.get(..2) {
        Some(p) if p.eq_ignore_ascii_case("0x") => u64::from_str_radix(&written[2..], 16)
            .ok()
            .map(|n| n as i64),
        _ => written.parse::<i32>().ok().map(i64::from),
    };
    if let Some(n) = integer {
        return match n.checked_neg() {
            _ if !negative => integer_literal(n, affinity),
            Some(n) => integer_literal(n, affinity),
            // SQLite negates the smallest integer into the real 2^63.
            None if affinity == Affinity::Text => {
                Value::Text(Cow::Borrowed("9.2233720368547758e+18"))
            }
            None => Value::Real(9_223_372_036_854_775_808.0),
        };
    }
    let text = if negative {
        format!("-{written}")
    } else {
        written.to_owned()
    };
    if affinity == Affinity::Blob {
        return match numeric_text(&text) {
            Some((Value::Integer(n), false)) => Value::Integer(n),
            Some(_) => text.trim().parse().map_or(Value::Null, Value::Real),
            None => Value::Text(Cow::Owned(text)),
        };
    }
    with_affinity(&text, affinity)
}

fn integer_literal(n: i64, affinity: Affinity) -> Value<'static> {
    match affinity {
        Affinity::Text => Value::Text(Cow::Owned(n.to_string())),
        Affinity::Real => Value::Real(n as f64),
        _ => Value::Integer(n),
    }
}

/// Text stored in a column of the given affinity.
fn with_affinity(text: &str, affinity: Affinity) -> Value<'static> {
    let converted = match affinity {
        Affinity::Text | Affinity::Blob => None,
        _ => numeric_text(text).map(|(value, _)| value),
    };
    match (converted, affinity) {
        (None, _) => Value::Text(Cow::Owned(text.to_owned())),
        (Some(Value::Integer(n)), Affinity::Real) => Value::Real(n as f64),
        (Some(value), _) => value,
    }
}

/// The number text spells, if SQLite would read it as one: decimal only,
/// with spaces allowed around it. Whole numbers come back as integers, along
/// with whether the text was written as a real.
fn numeric_text(text: &str) -> Option<(Value<'static>, bool)> {
    let text = text.trim_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (mantissa, exponent) = match digits.find(['e', 'E']) {
        Some(e) => (&digits[..e], Some(&digits[e + 1..])),
        None => (digits, None),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let valid = (!whole.is_empty() || !fraction.is_empty())
        && all_digits(whole)
        && all_digits(fraction)
        && exponent.is_none_or(|e| {
            let e = e.strip_prefix(['+', '-']).unwrap_or(e);
            !e.is_empty() && all_digits(e)
        });
    if !valid {
        return None;
    }
    let written_real = mantissa.contains('.') || exponent.is_some();
    if !written_real {
        if let Ok(n) = text.parse::<i64>() {
            return Some((Value::Integer(n), false));
        }
    }
    let real: f64 = text.parse().ok()?;
    // SQLite turns a real that is a whole number in range into an integer.
    let value = if real.fract() == 0.0
        && real > -9.223_372_036_854_776e18
        && real < 9.223_372_036_854_776e18
    {
        Value::Integer(real as i64)
    } else {
        Value::Real(real)
    };
    Some((value, true))
}

fn hex_blob(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect()
}

/// The reader is checked against real SQLite: every table SQLite writes must
/// read back exactly as SQLite itself reads it.
#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{types::Value as Sql, Connection};

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        fn text(&mut self, length: u64) -> String {
            const CHARS: [char; 8] = ['a', 'Z', '0', ' ', 'ب', 'ﷲ', 'é', '𝔸'];
            (0..length).map(|_| CHARS[self.below(8) as usize]).collect()
        }

        fn value(&mut self, page_size: u64) -> Sql {
            match self.below(9) {
                0 => Sql::Null,
                1 => Sql::Integer(self.below(300) as i64 - 150),
                2 => Sql::Integer(self.next() as i64 >> self.below(64)),
                3 => Sql::Real((self.next() as i64 >> 20) as f64 / 1024.0),
                4 => Sql::Real(self.below(1000) as f64),
                5 => {
                    let n = self.below(40);
                    Sql::Text(self.text(n))
                }
                // Long enough to spill onto overflow pages.
                6 => {
                    let n = self.below((page_size * 3).min(12_000));
                    Sql::Text(self.text(n))
                }
                7 => Sql::Blob(
                    (0..self.below((page_size * 2).min(20_000)))
                        .map(|_| self.next() as u8)
                        .collect(),
                ),
                _ => Sql::Integer(self.below(2) as i64),
            }
        }
    }

    type Row = Vec<Value<'static>>;

    fn ours(value: Sql) -> Value<'static> {
        match value {
            Sql::Null => Value::Null,
            Sql::Integer(n) => Value::Integer(n),
            Sql::Real(r) => Value::Real(r),
            Sql::Text(t) => Value::Text(Cow::Owned(t)),
            Sql::Blob(b) => Value::Blob(Cow::Owned(b)),
        }
    }

    fn owned(value: &Value) -> Value<'static> {
        match value {
            Value::Null => Value::Null,
            Value::Integer(n) => Value::Integer(*n),
            Value::Real(r) => Value::Real(*r),
            Value::Text(t) => Value::Text(Cow::Owned(t.to_string())),
            Value::Blob(b) => Value::Blob(Cow::Owned(b.to_vec())),
        }
    }

    fn sqlite_rows(db: &Connection, table: &str, columns: &[&str]) -> Vec<Row> {
        let sql = format!("SELECT {} FROM {table} ORDER BY rowid", columns.join(", "));
        let mut statement = db.prepare(&sql).unwrap();
        statement
            .query_map([], |row| {
                (0..columns.len())
                    .map(|i| row.get::<_, Sql>(i).map(ours))
                    .collect()
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn read(bytes: &[u8], table: &str, columns: &[&str]) -> Result<Vec<Row>, String> {
        let db = Database::new(bytes)?;
        let mut rows = Vec::new();
        db.for_each(&db.table(table)?, columns, |row| {
            rows.push(row.iter().map(owned).collect())
        })?;
        Ok(rows)
    }

    fn bytes(db: &mut Connection) -> Vec<u8> {
        db.serialize(rusqlite::MAIN_DB).unwrap().to_vec()
    }

    fn assert_same(db: &mut Connection, table: &str, columns: &[&str]) {
        let expected = sqlite_rows(db, table, columns);
        let actual = read(&bytes(db), table, columns).unwrap();
        assert_eq!(actual.len(), expected.len(), "{table}: row count");
        for (i, (a, e)) in actual.iter().zip(&expected).enumerate() {
            assert_eq!(a, e, "{table}: row {i}");
        }
    }

    #[test]
    fn random_tables_read_as_sqlite_reads_them() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for page_size in [512, 1024, 4096, 65536] {
            for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
                let mut db = Connection::open_in_memory().unwrap();
                db.execute_batch(&format!(
                    "PRAGMA page_size = {page_size}; PRAGMA encoding = '{encoding}';
                     CREATE TABLE t(id INTEGER PRIMARY KEY, a, b TEXT, c INTEGER, d BLOB, e REAL, f NUMERIC);
                     CREATE TABLE plain(x, y);
                     CREATE INDEX t_b ON t(b);"
                ))
                .unwrap();
                let rows = if page_size == 512 { 3000 } else { 400 };
                for _ in 0..rows {
                    let id = rng.next() as i64 >> 16;
                    let values: Vec<Sql> = (0..6).map(|_| rng.value(page_size)).collect();
                    db.execute(
                        "INSERT OR REPLACE INTO t VALUES (?, ?, ?, ?, ?, ?, ?)",
                        rusqlite::params_from_iter(std::iter::once(Sql::Integer(id)).chain(values)),
                    )
                    .unwrap();
                    db.execute(
                        "INSERT INTO plain VALUES (?, ?)",
                        [rng.value(page_size), rng.value(page_size)],
                    )
                    .unwrap();
                }
                // Freed pages and holes in pages must not be read as rows.
                db.execute_batch(
                    "DELETE FROM t WHERE id % 7 = 0; DELETE FROM plain WHERE rowid % 5 = 0;",
                )
                .unwrap();
                assert_same(&mut db, "t", &["id", "a", "b", "c", "d", "e", "f"]);
                assert_same(&mut db, "t", &["e", "id", "a", "a"]);
                assert_same(&mut db, "plain", &["y", "x"]);
            }
        }
    }

    #[test]
    fn added_columns_read_their_defaults() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v); INSERT INTO t(v) VALUES (1), ('x');",
        )
        .unwrap();
        let added = [
            "a INTEGER DEFAULT 7",
            "b TEXT DEFAULT 'it''s'",
            "c DEFAULT -3",
            "d REAL DEFAULT 2",
            "e TEXT DEFAULT 5",
            "f INTEGER DEFAULT '12'",
            "g INTEGER DEFAULT 1e3",
            "h NUMERIC DEFAULT '2.5'",
            "i DEFAULT X'00ff'",
            "j TEXT DEFAULT NULL",
            "k INTEGER NOT NULL DEFAULT 0 CHECK (k >= 0)",
            "l VARCHAR(20) DEFAULT 'kept' COLLATE NOCASE",
            "m DEFAULT TRUE",
            "n REAL DEFAULT -0.5",
            "o INTEGER DEFAULT 0x10",
            "p",
        ];
        let mut names = vec!["id", "v"];
        for column in added {
            db.execute_batch(&format!("ALTER TABLE t ADD COLUMN {column}"))
                .unwrap();
            names.push(&column[..1]);
        }
        // Rows written after the change hold every column themselves.
        db.execute_batch("INSERT INTO t(v) VALUES (2)").unwrap();
        assert_same(&mut db, "t", &names);
    }

    #[test]
    fn rowid_aliases_follow_sqlite() {
        let tables = [
            "CREATE TABLE a(id INTEGER PRIMARY KEY, v)",
            "CREATE TABLE b(id INTEGER, v, PRIMARY KEY(id))",
            "CREATE TABLE c(id INTEGER PRIMARY KEY DESC, v)",
            "CREATE TABLE d(id INT PRIMARY KEY, v)",
            "CREATE TABLE e(\"Id\" integer primary key asc, v)",
            "CREATE TABLE f(id INTEGER NOT NULL PRIMARY KEY, v)",
            "CREATE TABLE g(id INTEGER, v, CONSTRAINT pk PRIMARY KEY (id DESC))",
            "CREATE TABLE h(id INTEGER, v INTEGER, PRIMARY KEY(id, v))",
            "CREATE TABLE i(id integer(10) primary key, v)",
            "CREATE TABLE [j] ( -- a comment, with a comma\n id INTEGER /* , */ PRIMARY KEY, v TEXT)",
            "CREATE TABLE k(v, id INTEGER UNIQUE, PRIMARY KEY(v))",
        ];
        let mut db = Connection::open_in_memory().unwrap();
        for (table, sql) in ('a'..).zip(tables) {
            db.execute_batch(sql).unwrap();
            for id in [10, 20, 5] {
                db.execute(
                    &format!("INSERT INTO {table}(id, v) VALUES (?, ?)"),
                    [id, id * 2],
                )
                .unwrap();
            }
            assert_same(&mut db, &table.to_string(), &["id", "v"]);
        }
    }

    #[test]
    fn only_ordinary_tables_are_read() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE real_one(id INTEGER PRIMARY KEY, v);
             CREATE VIEW page AS SELECT 1 AS id;
             CREATE INDEX idx ON real_one(v);
             CREATE TABLE kv(k TEXT PRIMARY KEY, v) WITHOUT ROWID;",
        )
        .unwrap();
        let file = bytes(&mut db);
        let error = |table: &str| read(&file, table, &[]).unwrap_err();
        assert_eq!(error("page"), "no such table: page");
        assert_eq!(error("idx"), "no such table: idx");
        assert_eq!(error("kv"), "WITHOUT ROWID tables are not supported");
        assert!(read(&file, "REAL_ONE", &["ID"]).unwrap().is_empty());
        assert_eq!(
            read(&file, "real_one", &["nope"]).unwrap_err(),
            "no such column: nope"
        );
    }

    #[test]
    fn damaged_files_are_errors_not_panics() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "PRAGMA page_size = 512;
             CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b, c REAL);",
        )
        .unwrap();
        for _ in 0..600 {
            db.execute(
                "INSERT INTO t(a, b, c) VALUES (?, ?, ?)",
                [rng.value(512), rng.value(512), rng.value(512)],
            )
            .unwrap();
        }
        let good = bytes(&mut db);
        for round in 0..3000 {
            let mut file = good.clone();
            if round % 10 == 0 {
                file.truncate(rng.below(file.len() as u64) as usize);
            }
            for _ in 0..1 + rng.below(8) {
                if file.is_empty() {
                    break;
                }
                let at = rng.below(file.len() as u64) as usize;
                // Mostly in the first pages, where the schema and tree are.
                let at = if round % 2 == 0 {
                    at % 2048.min(file.len())
                } else {
                    at
                };
                file[at] = rng.next() as u8;
            }
            let _ = read(&file, "t", &["id", "a", "b", "c"]);
        }

        // A tree page that points back at itself.
        let mut looped = good.clone();
        let db = Database::new(&good).unwrap();
        let root = db.table("t").unwrap().root as usize;
        let start = (root - 1) * 512;
        assert_eq!(looped[start], 0x05, "the table needs an interior root page");
        looped[start + 8..start + 12].copy_from_slice(&(root as u32).to_be_bytes());
        let error = read(&looped, "t", &["id"]).unwrap_err();
        assert!(error.contains("reached twice"), "{error}");
    }

    #[test]
    fn whole_numbers_in_real_columns_read_as_reals() {
        // Plain inserts store them as integers on disk; the random test's
        // path through an index stores them as floats, so it needs its own test.
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE t(e REAL, n NUMERIC); INSERT INTO t VALUES (5, 5.0), (5.0, 2.5), (-7, 1e20);")
            .unwrap();
        assert_same(&mut db, "t", &["e", "n"]);
    }

    /// Every literal SQLite accepts as an added column's default, in every
    /// kind of column, reads as SQLite reads it.
    #[test]
    fn defaults_convert_as_sqlite_converts_them() {
        let literals = [
            "7",
            "-3",
            "+5",
            "0",
            "-0",
            "2.5",
            "-0.5",
            "2.50",
            "1e3",
            "1E3",
            "1e+3",
            "3.0e+5",
            ".5",
            "5.",
            "1e20",
            "1e400",
            "0x10",
            "0X1f",
            "0x7fffffff",
            "0x80000000",
            "0xffffffffff",
            "-0x8000000000000000",
            "-0xffffffffffffffff",
            "-0x1",
            "2147483647",
            "2147483648",
            "-2147483648",
            "5000000000",
            "9223372036854775807",
            "-9223372036854775808",
            "9223372036854775808",
            "4503599627370497.0",
            "9007199254740993",
            "'12'",
            "' 12 '",
            "'0x10'",
            "'1e3'",
            "'2.5'",
            "'3.0e+5'",
            "'abc'",
            "'NaN'",
            "'inf'",
            "'-infinity'",
            "'1e'",
            "'.'",
            "'+'",
            "'it''s'",
            "''",
            "NULL",
            "TRUE",
            "FALSE",
            "X'00ff'",
            "x'AB'",
            "(5)",
            "((-2.5))",
            "('7')",
        ];
        let types = [
            "",
            "INTEGER",
            "TEXT",
            "REAL",
            "NUMERIC",
            "BLOB",
            "VARCHAR(9)",
            "BOOLEAN",
        ];
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1);")
            .unwrap();
        let mut names = Vec::new();
        for (i, literal) in literals.iter().enumerate() {
            for (j, kind) in types.iter().enumerate() {
                let name = format!("c{i}_{j}");
                db.execute_batch(&format!(
                    "ALTER TABLE t ADD COLUMN {name} {kind} DEFAULT {literal}"
                ))
                .unwrap_or_else(|e| panic!("{kind} DEFAULT {literal}: {e}"));
                names.push(name);
            }
        }
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let expected = sqlite_rows(&db, "t", &names);
        let actual = read(&bytes(&mut db), "t", &names).unwrap();
        let mut wrong = Vec::new();
        for (k, (a, e)) in actual[0].iter().zip(&expected[0]).enumerate() {
            let same = match (a, e) {
                (Value::Real(x), Value::Real(y)) => x.to_bits() == y.to_bits() || x == y,
                _ => a == e,
            };
            if !same {
                let (i, j) = (k / types.len(), k % types.len());
                wrong.push(format!(
                    "{} DEFAULT {}: ours {a:?}, SQLite {e:?}",
                    types[j], literals[i]
                ));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn column_constraints_are_read_as_sqlite_reads_them() {
        let tables = [
            // AS inside a CHECK is not a generated column.
            "CREATE TABLE a(id INTEGER PRIMARY KEY CHECK (CAST(id AS INTEGER) > 0), v)",
            // Of several DEFAULTs the last counts, and SET DEFAULT is not one.
            "CREATE TABLE b(id INTEGER PRIMARY KEY, v)",
            "CREATE TABLE c(id \"INTEGER\" PRIMARY KEY, v)",
            "CREATE TABLE d(id [INTEGER] PRIMARY KEY, v)",
            "CREATE TABLE e(id INTEGER CHECK ((CAST(v AS TEXT) <> 'x') AND id > 0) PRIMARY KEY, v)",
            "CREATE TABLE f(id INTEGER, v, CHECK (v <> 'PRIMARY KEY'), PRIMARY KEY (id))",
        ];
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        for (table, sql) in ('a'..).zip(tables) {
            db.execute_batch(sql).unwrap();
            for id in [10, 20, 5] {
                db.execute(
                    &format!("INSERT INTO {table}(id, v) VALUES (?, ?)"),
                    [id, id * 2],
                )
                .unwrap();
            }
        }
        db.execute_batch(
            "ALTER TABLE b ADD COLUMN w TEXT DEFAULT 'first' DEFAULT 'last';
             ALTER TABLE b ADD COLUMN x INTEGER DEFAULT 4 REFERENCES a(id) ON DELETE SET DEFAULT;
             ALTER TABLE b ADD COLUMN y TEXT CHECK (y <> 'DEFAULT') DEFAULT 'kept';",
        )
        .unwrap();
        for table in ["a", "c", "d", "e", "f"] {
            assert_same(&mut db, table, &["id", "v"]);
        }
        assert_same(&mut db, "b", &["id", "v", "w", "x", "y"]);
    }

    /// A one-table database with 4 KiB pages whose table is on page 2.
    fn one_table(rows: &[&str]) -> Vec<u8> {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "PRAGMA page_size = 4096; CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);",
        )
        .unwrap();
        for v in rows {
            db.execute("INSERT INTO t(v) VALUES (?)", [v]).unwrap();
        }
        let file = bytes(&mut db);
        assert_eq!(Database::new(&file).unwrap().table("t").unwrap().root, 2);
        file
    }

    #[test]
    fn cells_that_share_bytes_are_refused() {
        let mut file = one_table(&["x".repeat(100).as_str()]);
        let page = 4096;
        assert_eq!(file[page], 0x0d);
        let cell = [file[page + 8], file[page + 9]];
        // A thousand pointers to the one record would read it a thousand times.
        file[page + 3..page + 5].copy_from_slice(&1000u16.to_be_bytes());
        for i in 0..1000 {
            file[page + 8 + 2 * i..page + 10 + 2 * i].copy_from_slice(&cell);
        }
        let error = read(&file, "t", &["v"]).unwrap_err();
        assert!(error.contains("overlapping cells"), "{error}");

        // Nor may a cell lie in the page header or its pointers.
        let mut file = one_table(&["a", "b"]);
        file[page + 8..page + 10].copy_from_slice(&3u16.to_be_bytes());
        let error = read(&file, "t", &["v"]).unwrap_err();
        assert!(error.contains("overlapping cells"), "{error}");
    }

    #[test]
    fn defaults_cannot_multiply_into_more_text_than_the_file() {
        // Valid SQLite: 20,000 rows that predate a column with a 200 KiB default
        // would hand out 4 GB of it.
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY);")
            .unwrap();
        db.execute_batch(&format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20000)
             INSERT INTO t SELECT i FROM n;
             ALTER TABLE t ADD COLUMN v TEXT DEFAULT '{}';",
            "d".repeat(200 << 10)
        ))
        .unwrap();
        let file = bytes(&mut db);
        let db = Database::new(&file).unwrap();
        let table = db.table("t").unwrap();
        let mut rows = 0;
        let error = db.for_each(&table, &["v"], |_| rows += 1).unwrap_err();
        assert!(error.contains("more text than the file"), "{error}");
        assert!(rows * (200 << 10) <= 3 * file.len() + (1 << 20));
        // Columns that do not hand out the default still read.
        assert_eq!(read(&file, "t", &["id"]).unwrap().len(), 20000);
    }

    #[test]
    fn overlong_table_definitions_are_refused() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(&format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT DEFAULT '{}')",
            "d".repeat(MAX_SQL)
        ))
        .unwrap();
        let error = read(&bytes(&mut db), "t", &["id"]).unwrap_err();
        assert_eq!(error, "t has too long a definition");
    }

    #[test]
    fn a_stored_nan_reads_as_null() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE t(v REAL); INSERT INTO t VALUES (1.5);")
            .unwrap();
        let mut file = bytes(&mut db);
        let at = file
            .windows(8)
            .position(|w| w == 1.5f64.to_be_bytes())
            .unwrap();
        file[at..at + 8].copy_from_slice(&f64::NAN.to_be_bytes());
        assert_eq!(read(&file, "t", &["v"]).unwrap(), vec![vec![Value::Null]]);
    }
}
