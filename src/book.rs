//! Common book representation shared by the Shamela 3 and 4 readers.
use crate::text;

/// A parsed Shamela book.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Book {
    /// Shamela book ID, if available.
    pub id: Option<u32>,
    /// Book title, if provided by the file or catalog entry.
    pub title: String,
    /// Authors, with the primary author first.
    pub authors: Vec<String>,
    /// Bibliographic card (`بطاقة الكتاب`), one field per line.
    pub card: Option<String>,
    /// Shamela category (`قسم`), if available.
    pub category: Option<String>,
    /// Author's Hijri death year, if available.
    pub death_hijri: Option<i32>,
    /// Book pages in reading order.
    pub pages: Vec<Page>,
    /// Table of contents entries, ordered by page.
    pub headings: Vec<Heading>,
}

/// A single page of a book.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Page {
    /// Shamela page ID referenced by [`Heading::page`].
    pub id: u32,
    /// Volume identifier (`الجزء`) for multi-volume books.
    pub part: Option<String>,
    /// Printed page number, if available.
    pub number: Option<u32>,
    /// Page body split into paragraphs.
    pub paragraphs: Vec<Paragraph>,
    /// Footnotes on this page.
    pub footnotes: Vec<String>,
}

/// A paragraph within a [`Page`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Paragraph {
    /// Plain paragraph text with markup stripped and whitespace normalized.
    pub text: String,
    /// Index into [`Book::headings`] if this paragraph is a heading.
    pub heading: Option<usize>,
}

/// A table of contents entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Heading {
    /// Shamela title ID.
    pub id: u32,
    /// Page ID where this heading appears.
    pub page: u32,
    /// Nesting depth (1 for top-level headings).
    pub level: u8,
    /// Heading text.
    pub text: String,
}

/// A paragraph's match key while headings are anchored.
enum Key {
    Unknown,
    Known(String),
    /// The paragraph is a heading already.
    Taken,
}

impl Book {
    /// Links each heading in [`Self::headings`] to its corresponding paragraph,
    /// inserting a heading paragraph if no matching line exists on the target page.
    ///
    /// Expects `headings` to be sorted by page (as produced by the readers).
    /// Headings already linked via Shamela 4 inline markup are left unchanged.
    /// A book that would take unreasonably long has its remaining headings
    /// left out of the text; they stay in [`Self::headings`].
    pub fn anchor_headings(&mut self) {
        /// How much anchoring may do across the book, counting a step for
        /// each paragraph looked at or moved, plus one for every 8 bytes of
        /// text turned into a key and every 32 bytes compared. Real books
        /// need a few million; a page built to hold a hundred thousand
        /// headings and lines, or long ones alike, would otherwise take hours.
        const WORK: usize = 1 << 26;

        let order: std::collections::HashMap<u32, usize> = self
            .pages
            .iter()
            .enumerate()
            .map(|(i, p)| (p.id, i))
            .collect();
        let page_ids: Vec<u32> = {
            let mut ids: Vec<u32> = self.pages.iter().map(|p| p.id).collect();
            ids.sort_unstable();
            ids
        };
        let tied: std::collections::HashSet<usize> = self
            .pages
            .iter()
            .flat_map(|p| p.paragraphs.iter().filter_map(|para| para.heading))
            .collect();
        // Each heading only changes its own page, so the headings are taken
        // page by page, in their order, and each page's keys worked out once.
        let mut by_page: std::collections::BTreeMap<usize, Vec<usize>> = Default::default();
        for (index, heading) in self.headings.iter().enumerate() {
            if tied.contains(&index) {
                continue;
            }
            let page_id = if order.contains_key(&heading.page) {
                heading.page
            } else {
                match page_ids.partition_point(|&id| id <= heading.page) {
                    0 => match page_ids.first() {
                        Some(&id) => id,
                        None => continue,
                    },
                    at => page_ids[at - 1],
                }
            };
            by_page.entry(order[&page_id]).or_default().push(index);
        }
        let mut work = WORK;
        for (page, indexes) in by_page {
            let page = &mut self.pages[page];
            // Each paragraph's key, worked out when first needed: a heading
            // usually matches the first line of its page.
            let mut keys: Vec<Key> = page
                .paragraphs
                .iter()
                .map(|p| {
                    if p.heading.is_none() {
                        Key::Unknown
                    } else {
                        Key::Taken
                    }
                })
                .collect();
            for index in indexes {
                let heading = &self.headings[index];
                // Its key, and room to move every paragraph for an insert.
                let cost = 1 + keys.len() + heading.text.len() / 8;
                let Some(left) = work.checked_sub(cost) else {
                    return;
                };
                work = left;
                let wanted = text::match_key(&heading.text);
                let long = wanted.chars().nth(7).is_some();
                let mut found = None;
                for (at, key) in keys.iter_mut().enumerate() {
                    if let Key::Unknown = key {
                        let text = &page.paragraphs[at].text;
                        let Some(left) = work.checked_sub(1 + text.len() / 8) else {
                            return;
                        };
                        work = left;
                        *key = Key::Known(text::match_key(text));
                    }
                    if let Key::Known(key) = key {
                        let Some(left) = work.checked_sub(1 + key.len().min(wanted.len()) / 32)
                        else {
                            return;
                        };
                        work = left;
                        if !key.is_empty() && (*key == wanted || long && key.starts_with(&wanted)) {
                            found = Some(at);
                            break;
                        }
                    }
                }
                match found {
                    Some(at) => {
                        page.paragraphs[at].heading = Some(index);
                        keys[at] = Key::Taken;
                    }
                    None => {
                        let paragraphs = &page.paragraphs;
                        let at = match paragraphs.iter().position(|p| p.heading > Some(index)) {
                            Some(later) => later,
                            None => paragraphs
                                .iter()
                                .rposition(|p| p.heading.is_some())
                                .map_or(0, |i| i + 1),
                        };
                        page.paragraphs.insert(
                            at,
                            Paragraph {
                                text: heading.text.clone(),
                                heading: Some(index),
                            },
                        );
                        keys.insert(at, Key::Taken);
                    }
                }
            }
        }
    }

    /// Formats a page's volume and printed page number in Shamela style (e.g. `"ج ٢ ص ١٥"`).
    pub fn page_label(page: &Page) -> Option<String> {
        let number = page.number?;
        Some(match &page.part {
            Some(part) if !part.is_empty() => {
                format!(
                    "ج {} ص {}",
                    text::arabic_digits(part),
                    text::arabic_digits(&number.to_string())
                )
            }
            _ => format!("ص {}", text::arabic_digits(&number.to_string())),
        })
    }
}

/// Computes 1-based heading depths from `(id, parent_id)` pairs.
#[cfg(feature = "package")]
pub(crate) fn levels_from_parents(titles: &[(u32, u32)]) -> Vec<u8> {
    let parents: std::collections::HashMap<u32, u32> = titles.iter().copied().collect();
    titles
        .iter()
        .map(|&(id, _)| {
            let mut level = 1u8;
            let mut at = id;
            while let Some(&parent) = parents.get(&at) {
                if parent == 0 || parent == at || level >= 16 {
                    break;
                }
                level += 1;
                at = parent;
            }
            level
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(id: u32, lines: &[&str]) -> Page {
        Page {
            id,
            paragraphs: lines
                .iter()
                .map(|t| Paragraph {
                    text: (*t).into(),
                    heading: None,
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn headings_find_their_paragraphs_or_get_one() {
        let mut book = Book {
            pages: vec![page(1, &["مقدمة", "نص"]), page(3, &["نص آخر"])],
            headings: vec![
                Heading {
                    id: 1,
                    page: 1,
                    level: 1,
                    text: "مُقَدِّمَة".into(),
                },
                Heading {
                    id: 2,
                    page: 2,
                    level: 2,
                    text: "باب الطهارة".into(),
                },
            ],
            ..Default::default()
        };
        book.anchor_headings();
        assert_eq!(
            book.pages[0].paragraphs[0].heading,
            Some(0),
            "diacritics are ignored"
        );
        // Page 2 does not exist, so its heading goes to page 1, after the title there.
        assert_eq!(book.pages[0].paragraphs[1].text, "باب الطهارة");
        assert_eq!(book.pages[0].paragraphs[1].heading, Some(1));
        assert_eq!(book.pages[0].paragraphs.len(), 3);
    }

    #[test]
    fn added_headings_keep_heading_order_and_short_ones_match_exactly() {
        let mut book = Book {
            pages: vec![page(1, &["أول", "نص", "كتاب الصلاة", "نص"])],
            headings: ["أول", "ثان", "كتاب"]
                .iter()
                .enumerate()
                .map(|(i, text)| Heading {
                    id: i as u32,
                    page: 1,
                    level: 1,
                    text: (*text).into(),
                })
                .collect(),
            ..Default::default()
        };
        // Shamela 4 marks the third heading's title in the text.
        book.pages[0].paragraphs[2].heading = Some(2);
        book.anchor_headings();
        let order: Vec<Option<usize>> =
            book.pages[0].paragraphs.iter().map(|p| p.heading).collect();
        assert_eq!(order, [Some(0), None, Some(1), Some(2), None]);

        // Four letters are too few to match the start of a longer title.
        let mut book = Book {
            pages: vec![page(1, &["كتاب الصلاة"])],
            headings: vec![Heading {
                id: 1,
                page: 1,
                level: 1,
                text: "كتاب".into(),
            }],
            ..Default::default()
        };
        book.anchor_headings();
        assert_eq!(book.pages[0].paragraphs[0].text, "كتاب");
        assert_eq!(book.pages[0].paragraphs[1].heading, None);
    }

    #[test]
    #[cfg(feature = "package")]
    fn levels_follow_parents() {
        assert_eq!(
            levels_from_parents(&[(1, 0), (2, 1), (3, 2), (4, 0)]),
            vec![1, 2, 3, 1]
        );
    }

    #[test]
    fn page_labels() {
        let mut page = page(1, &[]);
        page.number = Some(15);
        assert_eq!(Book::page_label(&page).as_deref(), Some("ص ١٥"));
        page.part = Some("2".into());
        assert_eq!(Book::page_label(&page).as_deref(), Some("ج ٢ ص ١٥"));
    }

    #[test]
    fn anchoring_stops_before_it_takes_hours() {
        // Twenty thousand headings for one page of twenty thousand lines.
        let lines: Vec<String> = (0..20_000).map(|i| format!("سطر رقم {i}")).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let mut book = Book {
            pages: vec![page(1, &lines)],
            headings: (0..20_000)
                .map(|i| Heading {
                    id: i,
                    page: 1,
                    level: 1,
                    text: format!("عنوان {i}"),
                })
                .collect(),
            ..Default::default()
        };
        let start = std::time::Instant::now();
        book.anchor_headings();
        assert!(start.elapsed() < std::time::Duration::from_secs(30));
        let placed = book.pages[0].paragraphs.len() - 20_000;
        assert!(placed > 0 && placed < 20_000, "{placed}");
    }
}
