//! Decoding a page's body with its own character encoding.

use encoding_rs::{Encoding, UTF_8, WINDOWS_1252};

/// How far into a page a `<meta charset>` is looked for (the HTML standard's
/// limit).
const META_SCAN_BYTES: usize = 1024;

/// A page has this many times more valid UTF-8 characters (not ASCII) than
/// broken ones to be UTF-8 whatever it declares.
const VALID_PER_BROKEN: usize = 4;

/// The text of a page's `body`: its byte order mark decides, then the
/// `Content-Type` charset, then a `<meta charset>`, then UTF-8. A page in
/// UTF-8, but for a few bytes, is read as such whatever it declares. Bytes
/// that are not valid become U+FFFD.
pub(crate) fn decode_page(content_type: &str, body: Vec<u8>) -> String {
    if let Some((encoding, _)) = Encoding::for_bom(&body) {
        return encoding.decode(&body).0.into_owned();
    }
    let encoding = header_charset(content_type)
        .or_else(|| meta_charset(&body))
        .unwrap_or(UTF_8);
    // Text in a legacy encoding is practically never valid UTF-8, while
    // servers do announce a legacy one for pages in UTF-8.
    let body = if encoding.is_ascii_compatible() {
        match String::from_utf8(body) {
            Ok(text) => return text,
            Err(e) if is_mostly_utf8(e.as_bytes()) => {
                return String::from_utf8_lossy(e.as_bytes()).into_owned()
            }
            Err(e) => e.into_bytes(),
        }
    } else {
        body
    };
    encoding.decode_without_bom_handling(&body).0.into_owned()
}

/// Whether the characters of `body` outside ASCII are UTF-8 but for a few
/// broken ones. In a legacy encoding most of them are not.
fn is_mostly_utf8(body: &[u8]) -> bool {
    let (mut valid, mut broken) = (0usize, 0usize);
    for chunk in body.utf8_chunks() {
        valid += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        broken += usize::from(!chunk.invalid().is_empty());
    }
    valid >= broken.saturating_mul(VALID_PER_BROKEN)
}

fn header_charset(content_type: &str) -> Option<&'static Encoding> {
    content_type.split(';').skip(1).find_map(|parameter| {
        let (name, value) = parameter.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("charset") {
            return None;
        }
        Encoding::for_label(value.trim().trim_matches(['"', '\'']).as_bytes())
    })
}

/// The encoding named by the first `<meta>` tag that names a known one.
fn meta_charset(body: &[u8]) -> Option<&'static Encoding> {
    let head =
        String::from_utf8_lossy(&body[..body.len().min(META_SCAN_BYTES)]).to_ascii_lowercase();
    let mut rest = head.as_str();
    while let Some(start) = rest.find('<') {
        rest = &rest[start..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            rest = &comment[comment.find("-->")?..];
            continue;
        }
        let end = rest.find('>').unwrap_or(rest.len());
        let (tag, after) = rest.split_at(end);
        if let Some(encoding) = tag.strip_prefix("<meta").and_then(charset_attribute) {
            return Some(match encoding.name() {
                // The tag was read as ASCII, so the page is not UTF-16.
                "UTF-16LE" | "UTF-16BE" => UTF_8,
                "x-user-defined" => WINDOWS_1252,
                _ => encoding,
            });
        }
        rest = after;
    }
    None
}

/// The encoding after `charset=` in a lowercase tag, as its own attribute or
/// inside `content="text/html; charset=..."`.
fn charset_attribute(tag: &str) -> Option<&'static Encoding> {
    tag.match_indices("charset").find_map(|(at, name)| {
        let value = tag[at + name.len()..].trim_start().strip_prefix('=')?;
        let value = value.trim_start().trim_start_matches(['"', '\'']);
        let end = value
            .find(|c: char| matches!(c, '"' | '\'' | ';' | '/') || c.is_whitespace())
            .unwrap_or(value.len());
        Encoding::for_label(&value.as_bytes()[..end])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LATIN1: &str = "text/html; charset=ISO-8859-1";

    /// `text` with `bad` after its first character.
    fn broken(text: &str, bad: &[u8]) -> Vec<u8> {
        let at = text.chars().next().map_or(0, char::len_utf8);
        [&text.as_bytes()[..at], bad, &text.as_bytes()[at..]].concat()
    }

    #[test]
    fn a_broken_byte_does_not_garble_a_utf8_page() {
        let french = "Été à Nîmes, déjà vu, un café crème";
        for (content_type, bad) in [
            (LATIN1, &b"\xC3"[..]),
            (LATIN1, b"\xE2\x80"),
            ("text/html; charset=windows-1252", b"\xFF"),
            ("text/html", b"\xC3"),
        ] {
            let text = decode_page(content_type, broken(french, bad));
            assert_eq!(text.replacen('\u{fffd}', "", 1), french, "{bad:x?}");
        }
        let meta = format!("é<meta charset=iso-8859-1><p>{french}");
        assert!(decode_page("text/html", broken(&meta, b"\xC3")).ends_with(french));
        let korean = "안녕하세요 세계";
        let text = decode_page("text/html; charset=euc-kr", broken(korean, b"\xEC"));
        assert!(text.ends_with("녕하세요 세계"), "{text}");
    }

    #[test]
    fn pages_in_a_legacy_encoding_are_read_with_it() {
        for (label, text) in [
            ("windows-1252", "Été à Nîmes"),
            ("windows-1252", "CAFÉ® et É» puis é"),
            ("windows-1252", "é"),
            ("windows-1250", "Příliš žluťoučký kůň úpěl ďábelské ódy"),
            ("windows-1251", "Съешь ещё этих «мягких» французских булок"),
            ("koi8-r", "СЪЕШЬ ЕЩЁ этих мягких французских булок"),
            ("ibm866", "СЪЕШЬ ЕЩЁ этих мягких французских булок"),
            ("windows-1253", "Ξεσκεπάζω την ψυχοφθόρα βδελυγμία"),
            (
                "windows-1254",
                "Pijamalı hasta yağız şoföre çabucak güvendi",
            ),
            ("windows-1255", "דג סקרן שט בים מאוכזב"),
            ("windows-1256", "نص حكيم له سر قاطع وذو شأن عظيم"),
            ("windows-874", "เป็นมนุษย์สุดประเสริฐเลิศคุณค่า"),
            ("shift_jis", "いろはにほへと ちりぬるを 漢字 カタカナ"),
            ("euc-jp", "いろはにほへと ちりぬるを 漢字 カタカナ"),
            ("euc-kr", "키스의 고유조건은 입술끼리 만나야 하고"),
            ("gbk", "视野无限广，窗外有蓝天"),
            ("big5", "視野無限廣，窗外有藍天"),
        ] {
            let encoding = Encoding::for_label(label.as_bytes()).unwrap();
            let (bytes, _, lossy) = encoding.encode(text);
            assert!(!lossy, "{label}");
            let content_type = format!("text/html; charset={label}");
            assert_eq!(
                decode_page(&content_type, bytes.into_owned()),
                text,
                "{label}"
            );
        }
    }
}
