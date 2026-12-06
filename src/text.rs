//! Helpers for parsing and normalizing Shamela page text.
use crate::book::Paragraph;

/// Splits raw page text into paragraphs and footnotes.
///
/// `titles` maps Shamela 4 `toc-N` title IDs to indices in [`crate::Book::headings`].
pub fn parse_page(
    raw: &str,
    titles: &dyn Fn(u32) -> Option<usize>,
) -> (Vec<Paragraph>, Vec<String>) {
    let raw = raw.replace("\r\n", "\n").replace('\r', "\n");
    let (body, foot) = split_footnotes(&raw);
    let paragraphs = body
        .split('\n')
        .filter_map(|line| {
            let (text, title) = strip_markup(line);
            let text = tidy(&text);
            (!text.is_empty()).then(|| Paragraph {
                text,
                heading: title.and_then(titles),
            })
        })
        .collect();
    (paragraphs, foot.map(footnotes).unwrap_or_default())
}

/// Parses footnote lines, one footnote per line.
pub(crate) fn footnotes(foot: &str) -> Vec<String> {
    foot.split(['\r', '\n'])
        .map(|line| tidy(&strip_markup(line).0))
        .filter(|line| !line.is_empty())
        .collect()
}

/// Splits page text at the first underscore separator line (`_____` or longer).
pub fn split_footnotes(text: &str) -> (&str, Option<&str>) {
    let mut at = 0;
    for line in text.split_inclusive(['\r', '\n']) {
        let trimmed = line.trim();
        if trimmed.len() >= 5 && trimmed.chars().all(|c| c == '_') {
            return (&text[..at], Some(&text[at + line.len()..]));
        }
        at += line.len();
    }
    (text, None)
}

/// Strips HTML-like markup tags and decodes basic entities.
///
/// If the line contains a Shamela 4 title tag (`<span data-type="title" id=toc-N>`),
/// returns its numeric `toc-N` ID alongside the plain text.
pub fn strip_markup(line: &str) -> (String, Option<u32>) {
    let mut out = String::with_capacity(line.len());
    let mut title = None;
    let mut rest = line;
    while let Some(open) = rest.find('<') {
        let after = &rest[open + 1..];
        if !after.starts_with(|c: char| c.is_ascii_alphabetic() || c == '/' || c == '!') {
            out.push_str(&rest[..=open]);
            rest = after;
            continue;
        }
        // With no `>` left in the line, nothing after this is a tag either;
        // searching again from every later `<` would take quadratic time.
        let Some(close) = after.find('>') else {
            break;
        };
        out.push_str(&rest[..open]);
        let tag = &after[..close];
        if title.is_none()
            && (tag.contains("data-type=\"title\"") || tag.contains("data-type='title'"))
        {
            title = tag
                .split("toc-")
                .nth(1)
                .and_then(|id| id.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|id| id.parse().ok());
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    if out.contains('&') {
        out = out
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&nbsp;", "\u{a0}")
            .replace("&amp;", "&");
    }
    (out, title)
}

/// Cleans heading text and expands the basmala ligature (`U+FDFD`).
pub fn heading(text: &str) -> String {
    tidy(
        &strip_markup(text)
            .0
            .replace('\u{fdfd}', "بسم الله الرحمن الرحيم"),
    )
}

/// Trims leading/trailing whitespace and collapses internal runs to a single space.
fn tidy(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Normalizes Arabic text for matching: strips diacritics, tatweel, whitespace,
/// and punctuation, and folds alef, yeh, and teh marbuta variants.
pub fn match_key(text: &str) -> String {
    text.chars()
        .filter(|c| !is_diacritic(*c) && *c != '\u{640}' && c.is_alphanumeric())
        .map(|c| match c {
            'أ' | 'إ' | 'آ' | 'ٱ' => 'ا',
            'ى' => 'ي',
            'ة' => 'ه',
            c => c,
        })
        .collect()
}

/// Returns `true` if `c` is an Arabic diacritic or Quranic annotation mark.
pub fn is_diacritic(c: char) -> bool {
    matches!(c, '\u{610}'..='\u{61a}' | '\u{64b}'..='\u{65f}' | '\u{670}' | '\u{6d6}'..='\u{6ed}')
}

/// Converts ASCII digits to Arabic-Indic digits.
pub fn arabic_digits(text: &str) -> String {
    text.chars()
        .map(|c| match c.to_digit(10) {
            Some(d) if c.is_ascii_digit() => char::from_u32(0x660 + d).unwrap_or(c),
            _ => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_split_into_text_titles_and_footnotes() {
        let raw = "<span data-type=\"title\" id=toc-7>باب</span>\r\rقال (١)\r_________\r(١) حاشية";
        let (paragraphs, footnotes) = parse_page(raw, &|id| (id == 7).then_some(0));
        assert_eq!(paragraphs.len(), 2);
        assert_eq!(paragraphs[0].text, "باب");
        assert_eq!(paragraphs[0].heading, Some(0));
        assert_eq!(paragraphs[1].heading, None);
        assert_eq!(footnotes, vec!["(١) حاشية"]);
    }

    #[test]
    fn only_tags_are_markup() {
        assert_eq!(
            strip_markup("قال <<اقتباس>> و 3 < 5 > 2").0,
            "قال <<اقتباس>> و 3 < 5 > 2"
        );
        assert_eq!(strip_markup("<b>نص</b><!-- x -->").0, "نص");
        assert_eq!(
            strip_markup("a <b c <d").0,
            "a <b c <d",
            "unclosed tags are text"
        );
        assert_eq!(
            split_footnotes("نص\r_________\rحاشية"),
            ("نص\r", Some("حاشية"))
        );
    }

    #[test]
    fn match_keys_ignore_spelling_variants() {
        assert_eq!(match_key("الإِمَامُ  أحمد."), match_key("الامام احمد"));
        assert_eq!(match_key("مكـــة"), "مكه");
        assert_eq!(heading(" \u{fdfd} "), "بسم الله الرحمن الرحيم");
    }

    #[test]
    fn digits() {
        assert_eq!(arabic_digits("ج 12"), "ج ١٢");
    }

    #[test]
    fn unclosed_tags_take_linear_time() {
        let line = "<a".repeat(300_000);
        let start = std::time::Instant::now();
        assert_eq!(strip_markup(&line).0, line);
        assert!(start.elapsed() < std::time::Duration::from_secs(5));
    }
}
