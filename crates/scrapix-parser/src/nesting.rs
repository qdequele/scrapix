//! Bounding a page's nesting before it is parsed.
//!
//! html5ever looks through its stack of open elements for almost every tag,
//! so parsing costs the number of tags times their nesting, and it reopens
//! every unclosed formatting element (`<b>`, `<font>`, ...) in each new
//! block. Flattening the DOM afterwards ([`crate::dom`]) is too late for
//! both. [`bound_nesting`] follows the open elements in the source, in one
//! pass, and leaves a page within the limits below as it is. In any other:
//!
//! - an element too deep becomes a sibling: the innermost open element is
//!   closed before it, and the end tag that closed element had is removed;
//! - a formatting element too many is closed at once, and those that were
//!   reopened too often are closed.
//!
//! No text and no other start tag is lost. Each end tag written closes an
//! element that a start tag of the page opened, so the result is at most a
//! few times the page. It is read again before it is used: a page that still
//! passes a limit is reduced to its text, links and headings ([`flatten`]). So
//! is one that would have html5ever copy or compare too many formatting
//! elements ([`Limits`]).
//!
//! The scanner mirrors what matters of html5ever's tokenizer and tree
//! builder: quoted attributes, comments, raw text, foreign content, scopes,
//! implied end tags and formatting elements. The sections of a table (rows
//! and cells) are not counted: there are at most three per table.

use std::borrow::Cow;
use std::collections::HashMap;

/// Deepest nesting left in the source, twice what the DOM keeps
/// ([`crate::dom::MAX_DOM_DEPTH`]) and what browsers allow.
pub(crate) const MAX_OPEN_ELEMENTS: usize = 512;

/// Formatting elements left open at once, each of which html5ever creates
/// again in every following block.
const MAX_FORMATTING: usize = 32;

/// Attributes kept on a tag: html5ever compares each with all the others.
const MAX_ATTRIBUTES: usize = 1_000;

/// Attributes kept on the tag of a formatting element, besides the address of
/// a link: html5ever copies them each time it opens the element again, and
/// sorts them each time it compares the element with a new one.
const MAX_FORMATTING_ATTRIBUTES: usize = 32;

/// How often the end tag of a formatting element is moved into the next block
/// that is open in the element.
const MAX_ADOPTIONS: usize = 8;

/// `<frameset>` tags a page may have. html5ever nests them without end, and
/// reads what is in them by rules of its own, which the scanner does not
/// follow: a page with more loses them all.
const MAX_FRAMESETS: usize = 16;

/// `<html>` and `<body>` tags that keep their attributes: html5ever merges the attributes of all
/// of them.
const MAX_ROOT_TAGS: usize = 16;

/// `html` with its nesting bounded; borrowed when it already is.
pub(crate) fn bound_nesting(html: &str) -> Cow<'_, str> {
    bound_nesting_to(html, MAX_OPEN_ELEMENTS)
}

fn bound_nesting_to(html: &str, max_open: usize) -> Cow<'_, str> {
    let limits = Limits {
        reopened: html.len() / 16 + 20_000,
        adopted: html.len() / 4 + 20_000,
        compared: html.len() * 8 + 200_000,
    };
    match scan(html, max_open, limits) {
        Scan::Within => Cow::Borrowed(html),
        Scan::Rewritten(bounded) if matches!(scan(&bounded, max_open, limits), Scan::Within) => {
            Cow::Owned(bounded)
        }
        _ => Cow::Owned(flatten(html)),
    }
}

/// How many formatting elements html5ever may still copy and compare, each
/// counted with its attributes: 32 elements in each of a million blocks would
/// fill the memory.
#[derive(Clone, Copy)]
struct Limits {
    /// When it opens them again in a new block. Past this they are closed.
    reopened: usize,
    /// When their end tag comes before the end of a block in them. Past this
    /// the page is flattened.
    adopted: usize,
    /// When a new one has the name of others that are open. Past this the
    /// page is flattened.
    compared: usize,
}

enum Scan {
    /// The page is within the limits.
    Within,
    Rewritten(String),
    /// An end tag did not close what it was written for, or a limit was passed.
    Failed,
}

fn scan(html: &str, max_open: usize, limits: Limits) -> Scan {
    let mut scanner = Scanner {
        html,
        out: String::new(),
        copied: 0,
        max_open,
        stack: Vec::new(),
        closed_early: Vec::new(),
        closed_early_names: HashMap::new(),
        formatting: Vec::new(),
        next_id: 0,
        form_open: false,
        paragraphs: 0,
        left: limits,
        root_tags: 0,
        drop_framesets: has_many_framesets(html),
        failed: false,
    };
    scanner.run();
    if scanner.failed {
        return Scan::Failed;
    }
    if scanner.copied == 0 {
        return Scan::Within;
    }
    scanner.out.push_str(&html[scanner.copied..]);
    Scan::Rewritten(scanner.out)
}

/// Whether the page names more than [`MAX_FRAMESETS`] framesets, in its text
/// and scripts too: what is markup depends on the frameset it is in.
fn has_many_framesets(html: &str) -> bool {
    let bytes = html.as_bytes();
    let name = b"frameset";
    html.match_indices('<')
        .filter_map(|(lt, _)| bytes.get(lt + 1..lt + 1 + name.len()))
        .filter(|found| found.eq_ignore_ascii_case(name))
        .nth(MAX_FRAMESETS)
        .is_some()
}

/// The page's text with its links, headings and raw text elements, none of
/// them in another: what is left of a page that could not be bounded.
fn flatten(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    // The element that is open: its name, and where that is in the source.
    let mut open: Option<(Name, (usize, usize))> = None;
    let close = |out: &mut String, (start, end): (usize, usize)| {
        out.push_str("</");
        out.push_str(&html[start..end]);
        out.push('>');
    };
    // The `<svg>` and `<math>` the source is in.
    let mut foreign = 0usize;
    let mut pos = 0;
    while let Some((lt, markup)) = next_markup(html, pos, false) {
        out.push_str(&html[pos..lt]);
        let tag = match markup {
            Markup::Tag(tag) => tag,
            Markup::Other(end) => {
                pos = end;
                continue;
            }
            Markup::Unfinished => return out,
        };
        pos = tag.end;
        if matches!(tag.name, SVG | MATH) {
            if tag.closing {
                foreign = foreign.saturating_sub(1);
            } else if !tag.self_closing {
                foreign += 1;
            }
        }
        // `<style/>` is an empty element there. Written outside of it, it
        // would make raw text of what follows.
        let raw = is_raw_text(tag.name) && !(foreign > 0 && tag.self_closing);
        if tag.closing {
            if open.is_some_and(|(name, _)| name == tag.name) {
                close(&mut out, tag.source);
                open = None;
                continue;
            }
        } else if raw || tag.name == A || is_heading(tag.name) {
            if let Some((_, source)) = open.replace((tag.name, tag.source)) {
                close(&mut out, source);
            }
            tag.write(html, &mut out);
            if raw {
                let Some(end) = raw_text_end_of(html, &tag) else {
                    return out;
                };
                out.push_str(&html[pos..end]);
                pos = end;
            }
            continue;
        } else if matches!(tag.name, BASE | BR | IMG | LINK | META) {
            tag.write(html, &mut out);
            continue;
        }
        // Words of two blocks stay apart.
        if !is_formatting(tag.name) && tag.name != SPAN {
            out.push('\n');
        }
    }
    out.push_str(&html[pos..]);
    out
}

/// A tag name, lowercased and packed: names are compared at every tag. The
/// longest one that matters here has 14 bytes; of a longer one the rest is
/// mixed in.
type Name = u128;

const fn pack(name: &[u8]) -> Name {
    let mut packed: u128 = 0;
    let mut i = 0;
    while i < name.len() {
        let byte = name[i].to_ascii_lowercase() as u128;
        packed = if i < 16 {
            (packed << 8) | byte
        } else {
            packed.wrapping_mul(0x0100_0000_01b3) ^ byte
        };
        i += 1;
    }
    packed
}

macro_rules! tag_names {
    ($($name:ident = $text:literal),* $(,)?) => {
        $(const $name: Name = pack($text.as_bytes());)*
    };
}

tag_names! {
    A = "a", ADDRESS = "address", ANNOTATION_XML = "annotation-xml", APPLET = "applet",
    AREA = "area", ARTICLE = "article", ASIDE = "aside", B = "b", BASE = "base",
    BASEFONT = "basefont", BGSOUND = "bgsound", BIG = "big", BLOCKQUOTE = "blockquote",
    BODY = "body", BR = "br", BUTTON = "button", CAPTION = "caption", CENTER = "center",
    CODE = "code", COL = "col", COLGROUP = "colgroup", DD = "dd", DESC = "desc",
    DETAILS = "details", DIALOG = "dialog", DIR = "dir", DIV = "div", DL = "dl", DT = "dt",
    EM = "em", EMBED = "embed", FIELDSET = "fieldset", FIGCAPTION = "figcaption",
    FIGURE = "figure", FONT = "font", FOOTER = "footer", FOREIGN_OBJECT = "foreignobject",
    FORM = "form", FRAME = "frame", FRAMESET = "frameset", H1 = "h1", H2 = "h2", H3 = "h3",
    H4 = "h4", H5 = "h5", H6 = "h6", HEAD = "head", HEADER = "header", HGROUP = "hgroup",
    HR = "hr", HTML = "html", I = "i", IFRAME = "iframe", IMAGE = "image", IMG = "img",
    INPUT = "input", KEYGEN = "keygen", LI = "li", LINK = "link", LISTING = "listing",
    MAIN = "main", MALIGNMARK = "malignmark", MARQUEE = "marquee", MATH = "math",
    MENU = "menu", META = "meta", MGLYPH = "mglyph", MI = "mi", MN = "mn", MO = "mo",
    MS = "ms", MTEXT = "mtext", NAV = "nav", NOBR = "nobr", NOEMBED = "noembed",
    NOFRAMES = "noframes", NOSCRIPT = "noscript", OBJECT = "object", OL = "ol",
    OPTGROUP = "optgroup", OPTION = "option", P = "p", PARAM = "param",
    PLAINTEXT = "plaintext", PRE = "pre", RB = "rb", RP = "rp", RT = "rt", RTC = "rtc",
    RUBY = "ruby", S = "s", SCRIPT = "script", SEARCH = "search", SECTION = "section",
    SELECT = "select", SMALL = "small", SOURCE = "source", SPAN = "span", STRIKE = "strike",
    STRONG = "strong", STYLE = "style", SUB = "sub", SUMMARY = "summary", SUP = "sup",
    SVG = "svg", TABLE = "table", TBODY = "tbody", TD = "td", TEMPLATE = "template",
    TEXTAREA = "textarea", TFOOT = "tfoot", TH = "th", THEAD = "thead", TITLE = "title",
    TR = "tr", TRACK = "track", TT = "tt", U = "u", UL = "ul", VAR = "var", WBR = "wbr",
    XMP = "xmp",
}

/// Blocks that close an open `<p>` and whose end tag closes what is left
/// open inside them.
fn is_block(name: Name) -> bool {
    matches!(
        name,
        ADDRESS
            | ARTICLE
            | ASIDE
            | BLOCKQUOTE
            | CENTER
            | DETAILS
            | DIALOG
            | DIR
            | DIV
            | DL
            | FIELDSET
            | FIGCAPTION
            | FIGURE
            | FOOTER
            | HEADER
            | HGROUP
            | LISTING
            | MAIN
            | MENU
            | NAV
            | OL
            | PRE
            | SEARCH
            | SECTION
            | SUMMARY
            | UL
    )
}

fn is_heading(name: Name) -> bool {
    matches!(name, H1 | H2 | H3 | H4 | H5 | H6)
}

fn is_formatting(name: Name) -> bool {
    matches!(
        name,
        A | B | BIG | CODE | EM | FONT | I | NOBR | S | SMALL | STRIKE | STRONG | TT | U
    )
}

/// The "special" elements an end tag of an ordinary one does not cross.
fn is_special(name: Name) -> bool {
    (is_block(name) && !matches!(name, DIALOG | SEARCH))
        || is_heading(name)
        || matches!(
            name,
            APPLET
                | BUTTON
                | DD
                | DT
                | FORM
                | LI
                | MARQUEE
                | OBJECT
                | P
                | SELECT
                | TABLE
                | TEMPLATE
        )
}

/// Elements that do not stay open.
fn is_childless(name: Name) -> bool {
    matches!(
        name,
        AREA | BASE
            | BASEFONT
            | BGSOUND
            | BODY
            | BR
            | COL
            | EMBED
            | FRAME
            | HEAD
            | HR
            | HTML
            | IMAGE
            | IMG
            | INPUT
            | KEYGEN
            | LINK
            | META
            | PARAM
            | SOURCE
            | TRACK
            | WBR
    )
}

/// Elements whose content is text up to their end tag.
fn is_raw_text(name: Name) -> bool {
    matches!(
        name,
        SCRIPT | STYLE | TITLE | NOFRAMES | TEXTAREA | IFRAME | NOEMBED | NOSCRIPT | XMP
    )
}

/// Elements closed on their own when what they are in goes on.
fn is_implied_end(name: Name) -> bool {
    matches!(
        name,
        DD | DT | LI | OPTION | OPTGROUP | P | RB | RP | RT | RTC
    )
}

/// Start tags that end the foreign content (SVG, MathML) they are found in.
fn leaves_foreign_content(name: Name, tag: &str) -> bool {
    if name == FONT {
        let tag = tag.to_ascii_lowercase();
        return ["color", "face", "size"].iter().any(|a| tag.contains(a));
    }
    is_heading(name)
        || matches!(
            name,
            B | BIG
                | BLOCKQUOTE
                | BODY
                | BR
                | CENTER
                | CODE
                | DD
                | DIV
                | DL
                | DT
                | EM
                | EMBED
                | HEAD
                | HR
                | I
                | IMG
                | LI
                | LISTING
                | MENU
                | META
                | NOBR
                | OL
                | P
                | PRE
                | RUBY
                | S
                | SMALL
                | SPAN
                | STRONG
                | STRIKE
                | SUB
                | SUP
                | TABLE
                | TT
                | U
                | UL
                | VAR
        )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Html,
    Svg,
    Math,
    /// A foreign element whose content is HTML again.
    SvgPoint,
    MathPoint,
}

impl Kind {
    fn is_foreign(self) -> bool {
        matches!(self, Kind::Svg | Kind::Math)
    }
}

/// An open element.
struct Open {
    name: Name,
    kind: Kind,
    /// [`is_special`], which every end tag asks of what is open.
    special: bool,
    /// Where its name is in the source.
    source: (usize, usize),
    /// Its entry in [`Scanner::formatting`], when it is a formatting element.
    formatting: Option<usize>,
    /// It put a marker in [`Scanner::formatting`].
    marker: bool,
    /// For a table: the `td`, `th` or `caption` open in it, 0 for none.
    cell: Name,
}

impl Open {
    fn is(&self, name: Name) -> bool {
        self.kind == Kind::Html && self.name == name
    }

    /// Whether html5ever stops looking for an element to close here.
    fn is_scope(&self) -> bool {
        match self.kind {
            Kind::Html => matches!(
                self.name,
                APPLET | MARQUEE | OBJECT | SELECT | TABLE | TEMPLATE
            ),
            Kind::SvgPoint | Kind::MathPoint => true,
            Kind::Svg | Kind::Math => false,
        }
    }
}

/// An entry of the list of active formatting elements; a marker has no name.
struct Formatting {
    id: usize,
    name: Name,
    tag: (usize, usize),
    source: (usize, usize),
    open: bool,
    /// What it counts for in [`Limits`].
    cost: usize,
}

struct Tag {
    name: Name,
    closing: bool,
    /// Where the tag and its name are in the source.
    start: usize,
    end: usize,
    source: (usize, usize),
    self_closing: bool,
    attributes: Attributes,
}

#[derive(Default)]
struct Attributes {
    count: usize,
    /// Where they are cut, when there are too many.
    cut: Option<usize>,
    /// Among those cut, the first `href` of a link.
    href: Option<(usize, usize)>,
}

impl Tag {
    fn write(&self, html: &str, out: &mut String) {
        let Some(cut) = self.attributes.cut else {
            out.push_str(&html[self.start..self.end]);
            return;
        };
        out.push_str(&html[self.start..cut]);
        if let Some((start, end)) = self.attributes.href {
            // Ignored when the tag has one before.
            out.push_str(&html[start..end]);
            out.push(' ');
        }
        out.push_str(if self.self_closing { "/>" } else { ">" });
    }
}

struct Scanner<'a> {
    html: &'a str,
    /// The rewritten page, up to `copied` in the source.
    out: String,
    copied: usize,
    max_open: usize,
    stack: Vec<Open>,
    /// Elements closed before their end tag, innermost last. They were
    /// between `stack[..max_open - 1]` and what is open above it.
    closed_early: Vec<Name>,
    closed_early_names: HashMap<Name, usize>,
    formatting: Vec<Formatting>,
    next_id: usize,
    form_open: bool,
    /// How many `<p>` are open: every block looks for one.
    paragraphs: usize,
    left: Limits,
    root_tags: usize,
    drop_framesets: bool,
    failed: bool,
}

impl Scanner<'_> {
    fn run(&mut self) {
        let html = self.html;
        let mut pos = 0;
        while !self.failed {
            let foreign = self.stack.last().is_some_and(|o| o.kind.is_foreign());
            let Some((lt, markup)) = next_markup(html, pos, foreign) else {
                return;
            };
            self.text(pos, lt);
            let tag = match markup {
                Markup::Tag(tag) => tag,
                Markup::Other(end) => {
                    pos = end;
                    continue;
                }
                Markup::Unfinished => return,
            };
            pos = tag.end;
            if tag.name == FRAMESET && self.drop_framesets {
                self.drop_tag(&tag);
                continue;
            }
            let content = if tag.closing {
                self.end_tag(&tag);
                Content::Markup
            } else {
                self.start_tag(&tag)
            };
            if tag.attributes.cut.is_some() && self.copied <= tag.start {
                self.copy_to(tag.start);
                tag.write(html, &mut self.out);
                self.copied = tag.end;
            }
            match content {
                Content::Markup => {}
                Content::PlainText => return,
                Content::Raw => match raw_text_end_of(html, &tag) {
                    Some(end) => pos = end,
                    None => return,
                },
            }
        }
    }

    fn text(&mut self, start: usize, end: usize) {
        let text = &self.html[start..end];
        let ignored = match self.stack.last() {
            // Between the rows of a table.
            Some(top) if top.is(TABLE) && top.cell == 0 => {
                text.bytes().all(|b| b.is_ascii_whitespace())
            }
            Some(top) if top.kind.is_foreign() => true,
            _ => text.is_empty(),
        };
        if !ignored {
            self.reopen_formatting(start);
        }
    }

    /// Leave `tag` out of the result.
    fn drop_tag(&mut self, tag: &Tag) {
        self.copy_to(tag.start);
        self.copied = tag.end;
    }

    // ---- Start tags ------------------------------------------------------

    fn start_tag(&mut self, tag: &Tag) -> Content {
        let name = tag.name;
        let source = &self.html[tag.start..tag.end];
        // In SVG and MathML every element stays open, a `<link>` too.
        let in_foreign = self.stack.last().is_some_and(|top| top.kind.is_foreign());
        if self.stack.len() >= self.max_open && (in_foreign || !is_childless(name)) {
            // Out of SVG or MathML it would make raw text of what follows.
            if is_raw_text(name) {
                if in_foreign {
                    self.drop_tag(tag);
                    return Content::Markup;
                }
            } else {
                // First, as what the tag does depends on where it is.
                self.make_room(tag);
            }
        }
        let kind = self.stack.last().map_or(Kind::Html, |top| top.kind);
        let foreign =
            kind.is_foreign() || (kind == Kind::MathPoint && matches!(name, MGLYPH | MALIGNMARK));
        if foreign {
            if !leaves_foreign_content(name, source) {
                if !tag.self_closing {
                    let kind = match (self.stack.last().map(|top| top.kind), name) {
                        (Some(Kind::Svg), FOREIGN_OBJECT | DESC | TITLE) => Kind::SvgPoint,
                        (Some(Kind::Svg), _) => Kind::Svg,
                        (Some(Kind::Math), MI | MN | MO | MS | MTEXT) => Kind::MathPoint,
                        (Some(Kind::Math), ANNOTATION_XML)
                            if source.to_ascii_lowercase().contains("html") =>
                        {
                            Kind::MathPoint
                        }
                        _ => Kind::Math,
                    };
                    self.push(tag, kind);
                }
                return Content::Markup;
            }
            let keep = self
                .stack
                .iter()
                .rposition(|open| !open.kind.is_foreign())
                .map_or(0, |i| i + 1);
            self.truncate(keep);
        }

        match name {
            HTML | BODY => {
                self.root_tags += 1;
                // The tag itself stays: a `<body>` ends the SVG it is in.
                if self.root_tags > MAX_ROOT_TAGS && tag.source.1 + 1 < tag.end {
                    self.copy_to(tag.source.1);
                    self.out.push('>');
                    self.copied = tag.end;
                }
            }
            HEAD | FRAME | FRAMESET | COL | BASE | BASEFONT | BGSOUND | LINK | META | PARAM
            | SOURCE | TRACK => {}
            XMP => {
                self.close_paragraph();
                self.reopen_formatting(tag.start);
                return Content::Raw;
            }
            _ if is_raw_text(name) => return Content::Raw,
            PLAINTEXT => return Content::PlainText,
            AREA | BR | EMBED | IMG | IMAGE | KEYGEN | WBR => {
                self.reopen_formatting(tag.start);
            }
            INPUT => {
                self.close_in_scope(SELECT);
                self.reopen_formatting(tag.start);
            }
            HR => self.close_paragraph(),
            CAPTION | COLGROUP | TBODY | TFOOT | THEAD | TR | TD | TH => {
                if let Some(table) = self.table() {
                    self.truncate(table + 1);
                    self.close_cell();
                    if matches!(name, CAPTION | TD | TH) {
                        self.stack[table].cell = name;
                        self.push_marker();
                    }
                }
            }
            FORM => {
                let in_template = self.stack.iter().any(|open| open.is(TEMPLATE));
                if self.form_open && !in_template {
                    return Content::Markup;
                }
                self.form_open = true;
                if self.table_between_cells().is_none() {
                    self.close_paragraph();
                    self.open(tag);
                }
            }
            LI | DD | DT => {
                let closes = |open: &Open| match name {
                    LI => open.is(LI),
                    _ => open.is(DD) || open.is(DT),
                };
                for i in (0..self.stack.len()).rev() {
                    let open = &self.stack[i];
                    if closes(open) {
                        self.truncate(i);
                        break;
                    }
                    if open.is_scope() || (open.special && !matches!(open.name, ADDRESS | DIV | P))
                    {
                        break;
                    }
                }
                self.close_paragraph();
                self.open(tag);
            }
            BUTTON => {
                self.close_in_scope(BUTTON);
                self.reopen_formatting(tag.start);
                self.open(tag);
            }
            TABLE => {
                if let Some(table) = self.table_between_cells() {
                    self.truncate(table);
                }
                self.open(tag);
            }
            SELECT => {
                if !self.close_in_scope(SELECT) {
                    self.reopen_formatting(tag.start);
                    self.open(tag);
                }
            }
            OPTION | OPTGROUP => {
                if self.find_in_scope(|open| open.is(SELECT)).is_some() {
                    self.close_implied(if name == OPTION { OPTGROUP } else { 0 });
                } else if self.stack.last().is_some_and(|top| top.is(OPTION)) {
                    self.truncate(self.stack.len() - 1);
                }
                self.reopen_formatting(tag.start);
                self.open(tag);
            }
            RB | RTC | RP | RT => {
                if self.find_in_scope(|open| open.is(RUBY)).is_some() {
                    self.close_implied(if matches!(name, RP | RT) { RTC } else { 0 });
                }
                self.open(tag);
            }
            APPLET | MARQUEE | OBJECT => {
                self.reopen_formatting(tag.start);
                self.open_with_marker(tag);
            }
            TEMPLATE => self.open_with_marker(tag),
            SVG | MATH => {
                self.reopen_formatting(tag.start);
                if !tag.self_closing {
                    self.push(tag, if name == SVG { Kind::Svg } else { Kind::Math });
                }
            }
            _ if name == P || is_block(name) => {
                self.close_paragraph();
                self.open(tag);
            }
            _ if is_heading(name) => {
                self.close_paragraph();
                let nested = |top: &Open| top.kind == Kind::Html && is_heading(top.name);
                if self.stack.last().is_some_and(nested) {
                    self.truncate(self.stack.len() - 1);
                }
                self.open(tag);
            }
            _ if is_formatting(name) => self.open_formatting(tag),
            _ => {
                self.reopen_formatting(tag.start);
                self.open(tag);
            }
        }
        Content::Markup
    }

    fn open(&mut self, tag: &Tag) {
        self.push(tag, Kind::Html);
    }

    fn open_with_marker(&mut self, tag: &Tag) {
        self.open(tag);
        self.push_marker();
        if let Some(top) = self.stack.last_mut() {
            top.marker = true;
        }
    }

    fn push(&mut self, tag: &Tag, kind: Kind) {
        self.paragraphs += usize::from(tag.name == P);
        self.stack.push(Open {
            name: tag.name,
            kind,
            special: kind == Kind::Html && is_special(tag.name),
            source: tag.source,
            formatting: None,
            marker: false,
            cell: 0,
        });
    }

    /// Close the innermost elements before `tag` when it would be too deep.
    fn make_room(&mut self, tag: &Tag) {
        while self.stack.len() >= self.max_open {
            let Some(name) = self.close_innermost(tag.start) else {
                return;
            };
            self.closed_early.push(name);
            *self.closed_early_names.entry(name).or_default() += 1;
        }
    }

    /// Write the end tag of the innermost element at `at`. `None` when that
    /// closes nothing, which ends the scan.
    fn close_innermost(&mut self, at: usize) -> Option<Name> {
        let open = self.stack.len();
        let (name, source) = self.stack.last().map(|top| (top.name, top.source))?;
        self.copy_to(at);
        self.write_end_tag(source);
        self.close(name);
        self.failed |= self.stack.len() >= open;
        (!self.failed).then_some(name)
    }

    // ---- End tags --------------------------------------------------------

    fn end_tag(&mut self, tag: &Tag) {
        let name = tag.name;
        if self.closed_early_names.get(&name).is_some_and(|&n| n > 0) {
            let above = self.max_open - 1;
            let open_above = self.stack.iter().skip(above).any(|o| o.name == name);
            if !open_above {
                self.end_tag_of_closed(tag);
                return;
            }
        }

        self.close(name);
    }

    /// What the end tag of `name` closes.
    fn close(&mut self, name: Name) {
        // In foreign content: the closest element of that name, up to the
        // HTML around it.
        for i in (0..self.stack.len()).rev() {
            if self.stack[i].kind == Kind::Html {
                break;
            }
            if self.stack[i].name == name {
                self.truncate(i);
                return;
            }
        }

        match name {
            TD | TH | CAPTION | TR => {
                if let Some(table) = self.table() {
                    let cell = self.stack[table].cell;
                    if cell == name || (name == TR && matches!(cell, TD | TH)) {
                        self.truncate(table + 1);
                        self.close_cell();
                    }
                }
            }
            TABLE => {
                if let Some(table) = self.table() {
                    self.truncate(table);
                }
            }
            TEMPLATE => {
                if let Some(i) = self.stack.iter().rposition(|open| open.is(TEMPLATE)) {
                    self.truncate(i);
                }
            }
            FORM => {
                self.form_open = false;
                if let Some(i) = self.find_in_scope(|open| open.is(FORM)) {
                    self.close_implied(0);
                    // Only the form itself: what is open in it stays open.
                    if i < self.stack.len() {
                        self.stack.remove(i);
                    }
                }
            }
            P => self.close_paragraph(),
            LI => {
                let list = |open: &Open| open.is(OL) || open.is(UL);
                if let Some(i) = self.find_until(|open| open.is(LI), list) {
                    self.truncate(i);
                }
            }
            _ if is_heading(name) => {
                let heading = |open: &Open| open.kind == Kind::Html && is_heading(open.name);
                if let Some(i) = self.find_in_scope(heading) {
                    self.truncate(i);
                }
            }
            DD | DT | BUTTON | SELECT | APPLET | MARQUEE | OBJECT => {
                self.close_in_scope(name);
            }
            _ if is_block(name) => {
                self.close_in_scope(name);
            }
            _ if is_formatting(name) => self.close_formatting(name),
            _ => self.close_ordinary(name),
        }
    }

    /// The end tag of an element closed early: nothing is left to close but
    /// what was opened in it since.
    fn end_tag_of_closed(&mut self, tag: &Tag) {
        while let Some(closed) = self.closed_early.pop() {
            if let Some(count) = self.closed_early_names.get_mut(&closed) {
                *count -= 1;
            }
            if closed == tag.name {
                break;
            }
        }
        while self.stack.len() >= self.max_open {
            if self.close_innermost(tag.start).is_none() {
                return;
            }
        }
        self.drop_tag(tag);
    }

    /// Any other end tag: it does not cross a special element.
    fn close_ordinary(&mut self, name: Name) {
        for i in (0..self.stack.len()).rev() {
            let open = &self.stack[i];
            if open.is(name) {
                self.truncate(i);
                return;
            }
            if open.special {
                return;
            }
        }
    }

    // ---- The stack -------------------------------------------------------

    /// Close `stack[len..]`.
    fn truncate(&mut self, len: usize) {
        while self.stack.len() > len {
            let Some(open) = self.stack.pop() else {
                break;
            };
            self.paragraphs -= usize::from(open.name == P);
            if let Some(id) = open.formatting {
                if let Some(entry) = self.formatting.iter_mut().rfind(|e| e.id == id) {
                    entry.open = false;
                }
            }
            if open.marker || open.cell != 0 {
                self.clear_to_marker();
            }
        }
        if len + 1 < self.max_open && !self.closed_early.is_empty() {
            self.closed_early.clear();
            self.closed_early_names.clear();
        }
    }

    fn find_until(
        &self,
        wanted: impl Fn(&Open) -> bool,
        barrier: impl Fn(&Open) -> bool,
    ) -> Option<usize> {
        for (i, open) in self.stack.iter().enumerate().rev() {
            if wanted(open) {
                return Some(i);
            }
            if open.is_scope() || barrier(open) {
                return None;
            }
        }
        None
    }

    fn find_in_scope(&self, wanted: impl Fn(&Open) -> bool) -> Option<usize> {
        self.find_until(wanted, |_| false)
    }

    fn close_in_scope(&mut self, name: Name) -> bool {
        let found = self.find_in_scope(|open| open.is(name));
        if let Some(i) = found {
            self.truncate(i);
        }
        found.is_some()
    }

    fn close_paragraph(&mut self) {
        if self.paragraphs == 0 {
            return;
        }
        if let Some(i) = self.find_until(|open| open.is(P), |open| open.is(BUTTON)) {
            self.truncate(i);
        }
    }

    fn close_implied(&mut self, except: Name) {
        while self
            .stack
            .last()
            .is_some_and(|o| o.kind == Kind::Html && is_implied_end(o.name) && o.name != except)
        {
            self.truncate(self.stack.len() - 1);
        }
    }

    /// The table whose rows and cells are being read.
    fn table(&self) -> Option<usize> {
        let i = self
            .stack
            .iter()
            .rposition(|open| open.is(TABLE) || open.is(TEMPLATE))?;
        self.stack[i].is(TABLE).then_some(i)
    }

    /// The table being read, when none of its cells is open. What html5ever
    /// finds there is put before the table, but the table goes on.
    fn table_between_cells(&self) -> Option<usize> {
        self.table().filter(|&i| self.stack[i].cell == 0)
    }

    /// Close the cell of the table on top of the stack.
    fn close_cell(&mut self) {
        if let Some(table) = self.stack.last_mut() {
            if table.cell != 0 {
                table.cell = 0;
                self.clear_to_marker();
            }
        }
    }

    // ---- Formatting elements ---------------------------------------------

    fn push_marker(&mut self) {
        self.formatting.push(Formatting {
            id: usize::MAX,
            name: 0,
            tag: (0, 0),
            source: (0, 0),
            open: true,
            cost: 0,
        });
    }

    fn clear_to_marker(&mut self) {
        while self.formatting.pop().is_some_and(|entry| entry.name != 0) {}
    }

    /// The entries since the last marker.
    fn active_from(&self) -> usize {
        self.formatting
            .iter()
            .rposition(|entry| entry.name == 0)
            .map_or(0, |i| i + 1)
    }

    fn open_formatting(&mut self, tag: &Tag) {
        let name = tag.name;
        if name == A {
            let from = self.active_from();
            let link = self.formatting[from..].iter().rfind(|e| e.name == A);
            if let Some(id) = link.map(|entry| entry.id) {
                self.close_formatting(A);
                // Whatever is open in it, unless it was moved into a block.
                self.formatting.retain(|entry| entry.id != id);
                self.stack.retain(|open| open.formatting != Some(id));
            }
        }
        self.reopen_formatting(tag.start);
        if name == NOBR && self.find_in_scope(|open| open.is(NOBR)).is_some() {
            self.close_formatting(NOBR);
        }
        self.reopen_formatting(tag.start);
        // Of the same element, html5ever keeps the last three.
        let from = self.active_from();
        let cost = 1 + tag.attributes.count.min(MAX_FORMATTING_ATTRIBUTES + 1);
        let same_name = self.formatting[from..].iter().filter(|e| e.name == name);
        let compared = same_name.map(|e| e.cost + cost).sum();
        let Some(left) = self.left.compared.checked_sub(compared) else {
            self.failed = true;
            return;
        };
        self.left.compared = left;
        let mut same = (from..self.formatting.len()).filter(|&i| {
            let (start, end) = self.formatting[i].tag;
            self.html[start..end] == self.html[tag.start..tag.end]
        });
        if let (Some(first), Some(_), Some(_)) = (same.next(), same.next(), same.next()) {
            self.formatting.remove(first);
        }
        // The first link is let through, to keep its text in it. The tag of
        // the others stays, as it can end the SVG it is in.
        let first_link = name == A && !self.formatting[from..].iter().any(|e| e.name == A);
        let (start, end) = tag.source;
        let is_closed = names_tag(
            self.html.as_bytes(),
            tag.end,
            b"</",
            &self.html.as_bytes()[start..end],
        );
        if self.formatting.len() - from >= MAX_FORMATTING && !first_link && !is_closed {
            self.copy_to(tag.start);
            tag.write(self.html, &mut self.out);
            self.copied = tag.end;
            self.write_end_tag(tag.source);
            return;
        }

        self.open(tag);
        let id = self.next_id;
        self.next_id += 1;
        if let Some(top) = self.stack.last_mut() {
            top.formatting = Some(id);
        }
        self.formatting.push(Formatting {
            id,
            name,
            tag: (tag.start, tag.end),
            source: tag.source,
            open: true,
            cost,
        });
    }

    fn position_in_formatting(&self, id: usize) -> Option<usize> {
        self.formatting.iter().rposition(|entry| entry.id == id)
    }

    /// The end tag of a formatting element, or a tag that implies it.
    fn close_formatting(&mut self, name: Name) {
        // The innermost element, when it is no longer in the list.
        if let Some(top) = self.stack.last().filter(|top| top.is(name)) {
            let listed = top
                .formatting
                .and_then(|id| self.position_in_formatting(id));
            if listed.is_none() {
                self.truncate(self.stack.len() - 1);
                return;
            }
        }
        let from = self.active_from();
        let Some(entry) = self.formatting[from..].iter().rposition(|e| e.name == name) else {
            self.close_ordinary(name);
            return;
        };
        let entry = from + entry;
        let id = self.formatting[entry].id;
        let Some(i) = self.stack.iter().rposition(|o| o.formatting == Some(id)) else {
            self.formatting.remove(entry);
            return;
        };
        if self.stack[i + 1..].iter().any(Open::is_scope) {
            return;
        }
        let blocks: Vec<usize> = (i + 1..self.stack.len())
            .filter(|&j| self.stack[j].special)
            .take(MAX_ADOPTIONS)
            .collect();
        let Some(&last) = blocks.last() else {
            self.formatting.remove(entry);
            self.truncate(i);
            return;
        };
        self.adopt(entry, i, &blocks, last);
    }

    /// Close the formatting element `stack[i]`, `formatting[entry]`, while
    /// `blocks` are open in it, up to `last`. html5ever moves it into each of
    /// them in turn, with copies of it and of the formatting elements between.
    fn adopt(&mut self, entry: usize, i: usize, blocks: &[usize], last: usize) {
        let copied = self.formatting[entry..]
            .iter()
            .map(|e| e.cost)
            .sum::<usize>();
        let Some(left) = self.left.adopted.checked_sub(copied * blocks.len()) else {
            self.failed = true;
            return;
        };
        self.left.adopted = left;

        // After that many blocks it stops, and the element stays open.
        let stays_open = blocks.len() == MAX_ADOPTIONS;
        if !stays_open {
            self.truncate(last + 1);
        }
        let mut between = self.stack.drain(i..=last).collect::<Vec<_>>().into_iter();
        let mut moved = between.next();
        let above = self.stack.split_off(i);
        let mut blocks = blocks.iter().copied().peekable();
        let mut innermost_kept = None;
        for (j, open) in (i + 1..).zip(between) {
            let block = blocks.peek().copied().unwrap_or(last);
            if j == block {
                blocks.next();
                self.stack.push(open);
                continue;
            }
            // Of what is between two blocks, only the three innermost can
            // stay open, and only if they are formatting elements.
            let Some(id) = open.formatting else { continue };
            let Some(listed) = self.position_in_formatting(id) else {
                continue;
            };
            if block - j > 3 {
                self.formatting.remove(listed);
            } else {
                innermost_kept = Some(id);
                self.stack.push(open);
            }
        }

        let id = moved.as_ref().and_then(|open| open.formatting);
        let listed = id.and_then(|id| self.position_in_formatting(id));
        if let (Some(listed), Some(open)) = (listed, moved.as_mut()) {
            let mut entry = self.formatting.remove(listed);
            if stays_open {
                // A new element, as far as a next `<a>` is concerned.
                entry.id = self.next_id;
                open.formatting = Some(entry.id);
                self.next_id += 1;
                let after = innermost_kept.and_then(|id| self.position_in_formatting(id));
                self.formatting
                    .insert(after.map_or(listed, |after| after + 1), entry);
                self.stack.extend(moved);
            }
        }
        self.stack.extend(above);
    }

    /// Open again the formatting elements that were closed along with a
    /// block, as html5ever does before text and inline elements.
    fn reopen_formatting(&mut self, at: usize) {
        let closed = self
            .formatting
            .iter()
            .rposition(|entry| entry.open)
            .map_or(0, |i| i + 1);
        let cost = self.formatting[closed..].iter().map(|e| e.cost).sum();
        let Some(left) = self.left.reopened.checked_sub(cost) else {
            // The end tag of an element that is not open is all it takes for
            // html5ever to forget it.
            self.copy_to(at);
            while self.formatting.len() > closed && !self.failed {
                let (listed, open) = (self.formatting.len(), self.stack.len());
                let entry = &self.formatting[listed - 1];
                let (name, source) = (entry.name, entry.source);
                self.write_end_tag(source);
                self.close_formatting(name);
                self.failed |= self.formatting.len() + self.stack.len() >= listed + open;
            }
            return;
        };
        self.left.reopened = left;
        for entry in &mut self.formatting[closed..] {
            entry.open = true;
            self.stack.push(Open {
                name: entry.name,
                kind: Kind::Html,
                special: false,
                source: entry.source,
                formatting: Some(entry.id),
                marker: false,
                cell: 0,
            });
        }
    }

    // ---- Output ----------------------------------------------------------

    fn copy_to(&mut self, end: usize) {
        self.out.push_str(&self.html[self.copied..end]);
        self.copied = end;
    }

    fn write_end_tag(&mut self, (start, end): (usize, usize)) {
        self.out.push_str("</");
        self.out.push_str(&self.html[start..end]);
        self.out.push('>');
    }
}

/// What follows a start tag.
enum Content {
    Markup,
    /// Text up to the element's own end tag.
    Raw,
    /// Text up to the end of the page.
    PlainText,
}

/// What a `<` that is not text starts.
enum Markup {
    Tag(Tag),
    /// A comment, a doctype, ...: where it ends.
    Other(usize),
    /// The page ends in it, and the parser ignores it.
    Unfinished,
}

/// The first markup from `pos` on, and where it starts.
fn next_markup(html: &str, mut pos: usize, foreign: bool) -> Option<(usize, Markup)> {
    let bytes = html.as_bytes();
    loop {
        let lt = pos + html[pos..].find('<')?;
        let next = bytes.get(lt + 1).copied().unwrap_or(0);
        let closing = next == b'/';
        let name_start = lt + 1 + usize::from(closing);
        if !bytes.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
            if !matches!(next, b'/' | b'!' | b'?') {
                // Text.
                pos = lt + 1;
                continue;
            }
            let end = markup_end(html, lt, foreign);
            return Some((lt, end.map_or(Markup::Unfinished, Markup::Other)));
        }
        let name_end = bytes[name_start..]
            .iter()
            .position(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'))
            .map_or(bytes.len(), |i| name_start + i);
        let name = pack(&bytes[name_start..name_end]);
        let mut attributes = Attributes::default();
        let markup = match tag_end(bytes, name_end, name, &mut attributes) {
            Some((end, self_closing)) => Markup::Tag(Tag {
                name,
                closing,
                start: lt,
                end,
                source: (name_start, name_end),
                self_closing,
                attributes,
            }),
            None => Markup::Unfinished,
        };
        return Some((lt, markup));
    }
}

/// The end of the tag whose name ends at `at`, and whether it is
/// self-closing. `None` when the page ends in it. `attributes` is filled with
/// what is before that.
fn tag_end(
    bytes: &[u8],
    mut at: usize,
    name: Name,
    attributes: &mut Attributes,
) -> Option<(usize, bool)> {
    let max = match is_formatting(name) {
        true => MAX_FORMATTING_ATTRIBUTES,
        false => MAX_ATTRIBUTES,
    };
    let skip = |mut at: usize, stop: fn(u8) -> bool| {
        while at < bytes.len() && !stop(bytes[at]) {
            at += 1;
        }
        at
    };
    loop {
        // Before an attribute.
        match *bytes.get(at)? {
            b'>' => return Some((at + 1, false)),
            b'/' if bytes.get(at + 1) == Some(&b'>') => return Some((at + 2, true)),
            b'/' => at += 1,
            b if b.is_ascii_whitespace() => at += 1,
            _ => {
                let start = at;
                attributes.count += 1;
                if attributes.count > max && attributes.cut.is_none() {
                    attributes.cut = Some(start);
                }
                // Its name, where a first `=` is part of it.
                at = skip(at + 1, |b| {
                    b.is_ascii_whitespace() || matches!(b, b'/' | b'>' | b'=')
                });
                let is_href = name == A && bytes[start..at].eq_ignore_ascii_case(b"href");
                at = skip(at, |b| !b.is_ascii_whitespace());
                if bytes.get(at) != Some(&b'=') {
                    continue;
                }
                at = skip(at + 1, |b| !b.is_ascii_whitespace());
                match *bytes.get(at)? {
                    b'"' => at = skip(at + 1, |b| b == b'"') + 1,
                    b'\'' => at = skip(at + 1, |b| b == b'\'') + 1,
                    _ => at = skip(at, |b| b.is_ascii_whitespace() || b == b'>'),
                }
                if is_href && attributes.cut.is_some() && attributes.href.is_none() {
                    attributes.href = Some((start, at));
                }
            }
        }
    }
}

/// The end of a comment, doctype or CDATA section starting at `lt`.
fn markup_end(html: &str, lt: usize, in_foreign: bool) -> Option<usize> {
    let rest = &html[lt..];
    let after = |from: usize, end: &str| rest[from..].find(end).map(|i| from + i + end.len());
    let end = if rest.starts_with("<!--") {
        if rest.starts_with("<!-->") {
            5
        } else if rest.starts_with("<!--->") {
            6
        } else {
            // `-->` or `--!>`, whichever comes first.
            let mut from = 4;
            loop {
                let dashes = after(from, "--")?;
                if rest[dashes..].starts_with('>') {
                    break dashes + 1;
                }
                if rest[dashes..].starts_with("!>") {
                    break dashes + 2;
                }
                from = dashes - 1;
            }
        }
    } else if in_foreign && rest.starts_with("<![CDATA[") {
        after(9, "]]>")?
    } else {
        after(2, ">")?
    };
    Some(lt + end)
}

/// Whether the tag `prefix` + `name` starts at `at`.
fn names_tag(bytes: &[u8], at: usize, prefix: &[u8], name: &[u8]) -> bool {
    let name_start = at + prefix.len();
    let name_end = name_start + name.len();
    bytes.get(at..name_start) == Some(prefix)
        && bytes
            .get(name_start..name_end)
            .is_some_and(|found| found.eq_ignore_ascii_case(name))
        && bytes
            .get(name_end)
            .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'))
}

/// Where the end tag of the raw text element `tag` opens is.
fn raw_text_end_of(html: &str, tag: &Tag) -> Option<usize> {
    if tag.name == SCRIPT {
        return script_end(html.as_bytes(), tag.end);
    }
    raw_text_end(html, tag.end, &html[tag.source.0..tag.source.1])
}

/// Where the end tag of a raw text element is.
fn raw_text_end(html: &str, from: usize, name: &str) -> Option<usize> {
    let mut at = from;
    loop {
        at += html[at..].find("</")?;
        if names_tag(html.as_bytes(), at, b"</", name.as_bytes()) {
            return Some(at);
        }
        at += 2;
    }
}

/// Where the end tag of a script is: `</script>` does not end it inside
/// `<!-- <script> ... -->`.
fn script_end(bytes: &[u8], from: usize) -> Option<usize> {
    let mut at = from;
    let mut in_comment = false;
    let mut nested = false;
    loop {
        at += bytes[at..].iter().position(|&b| b == b'<' || b == b'-')?;
        let rest = &bytes[at..];
        if in_comment && rest.starts_with(b"-->") {
            in_comment = false;
            nested = false;
        } else if !in_comment && rest.starts_with(b"<!--") {
            // The dashes can also be those of the `-->`.
            in_comment = true;
        } else if names_tag(bytes, at, b"</", b"script") {
            if !nested {
                return Some(at);
            }
            nested = false;
        } else if in_comment && names_tag(bytes, at, b"<", b"script") {
            nested = true;
        }
        at += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scraper::Html;
    use std::collections::HashSet;

    fn depth(html: &str) -> usize {
        let mut deepest = 0;
        let mut depth = 0usize;
        for edge in Html::parse_document(html).tree.root().traverse() {
            match edge {
                ego_tree::iter::Edge::Open(node) if node.value().is_element() => {
                    depth += 1;
                    deepest = deepest.max(depth);
                }
                ego_tree::iter::Edge::Close(node) if node.value().is_element() => depth -= 1,
                _ => {}
            }
        }
        deepest
    }

    fn text(html: &str) -> String {
        Html::parse_document(html).root_element().text().collect()
    }

    /// xorshift64*, so the random pages are the same on every run.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % n as u64) as usize
        }
    }

    #[test]
    fn ordinary_pages_are_borrowed() {
        let rows = "<tr><td><span>a<td><b>b<p>c<p>d".repeat(5_000);
        let pages = [
            // Omitted end tags do not nest.
            format!("<ul>{}</ul>", "<li>item<p>one<p>two".repeat(5_000)),
            format!("<dl>{}</dl>", "<dt>term<dd><i>definition</i>".repeat(5_000)),
            format!("<table>{rows}</table>"),
            format!("<select>{}</select>", "<option>x".repeat(5_000)),
            "<p>text<br><img src=a><input>".repeat(5_000),
            "<h2>Title</h2><p><a href=/x>link</a> text</p>".repeat(5_000),
            // The end of a block closes what is left open in it.
            "<div><span><em>x</div>".repeat(5_000),
            // Not markup.
            format!("<script>{}</script>", "'<div>' + ".repeat(5_000)),
            format!("<style>{}</style><p>x", "/* <div> */".repeat(5_000)),
            format!("<!-- {} --><p>x", "<div>".repeat(5_000)),
            format!("<textarea>{}</textarea>", "<div>".repeat(5_000)),
            format!("<p title='{}'>x", "<div>".repeat(5_000)),
            format!("<svg>{}</svg>", "<path d='M0 0'/>".repeat(5_000)),
            "a < b <3 <".repeat(5_000),
            format!("{}x{}", "<div>".repeat(400), "</div>".repeat(400)),
        ];
        for page in pages {
            let bounded = bound_nesting(&page);
            assert!(matches!(bounded, Cow::Borrowed(_)), "{}", &page[..60]);
        }
    }

    #[test]
    fn a_page_too_deep_keeps_its_text_and_tags() {
        let mut html = String::from("<body>");
        for i in 0..2_000 {
            html.push_str(&format!("a{i} <div id=d{i}>"));
        }
        html.push_str("<a href='/deep?a>b'>link</a><script>if (a</div>b) {}</script>");
        for i in (0..2_000).rev() {
            html.push_str(&format!("</div> z{i}"));
        }
        html.push_str("<p id=last>last");
        let bounded = bound_nesting(&html);
        assert!(depth(&html) > 2_000);
        assert!(depth(&bounded) <= MAX_OPEN_ELEMENTS + 5);
        assert_eq!(text(&bounded), text(&html));
        let count = |html: &str| Html::parse_document(html).select(&selector("*")).count();
        assert_eq!(count(&bounded), count(&html));
        // Back at the top once everything is closed.
        let parsed = Html::parse_document(&bounded);
        assert!(parsed.select(&selector("body > #last")).next().is_some());
        let link = parsed.select(&selector("a")).next().expect("the link");
        assert_eq!(link.value().attr("href"), Some("/deep?a>b"));
        assert_eq!(link.text().collect::<String>(), "link");
    }

    fn selector(css: &str) -> scraper::Selector {
        scraper::Selector::parse(css).expect("a valid selector")
    }

    /// Whatever is repeated, the DOM html5ever builds stays bounded.
    #[test]
    fn repeated_markup_stays_bounded() {
        let units = [
            "<div>",
            "<DIV\n>",
            "<div/>",
            "<x-y>",
            "<span>",
            "<b>",
            "<ul><li>",
            "<dl><dd>",
            "<blockquote><p>",
            "<table><tr><td>",
            "<table><caption>",
            "<table><div></td></tr>",
            "<table><td><div></th></tbody>",
            "<button><p>",
            "<object>",
            "<select><div>",
            "<svg>",
            "<svg><g>",
            "<svg><link>",
            "<svg><html>",
            "<math><input>",
            "<svg><title><div>",
            "<svg><style><g>",
            "<svg><foreignObject><div>",
            "<math><mi><div>",
            "<ruby><rt><div>",
            "<rt>",
            "<option><i>",
            "<template><div>",
            "<form><div></form>",
            // End tags that close nothing.
            "<div></span>",
            "<span><div></span>",
            "<b><div></b>",
            "<a><div></a>",
            "<div><table><td></div>",
            "<div><object></div>",
            "<div><select></div>",
            "<li><div><ul></li>",
            // End tags that are not.
            "<div><!-- </div> -->",
            "<div><!--></div--> --><i>",
            "<div title='</div>'>",
            "<div><script></div></script>",
            "<div><script><!--<script></script></div>--></script>",
            "<div><style></div></style>",
            "<div><textarea></div></textarea>",
            "<div><? </div",
            // Formatting reopened after its block is closed.
            "<div><b></div>x",
            "<p><i>",
        ];
        for unit in units {
            let html = unit.repeat(3_000);
            let bounded = bound_nesting(&html);
            assert!(
                bounded.len() < 3 * html.len(),
                "{unit}: {} bytes",
                bounded.len()
            );
            let depth = depth(&bounded);
            // A table is four levels deep, and `html` and `body` are not counted.
            assert!(depth <= 4 * MAX_OPEN_ELEMENTS + 5, "{unit}: {depth} deep");
        }
    }

    #[test]
    fn unclosed_formatting_is_not_reopened_without_end() {
        let html: String = (0..1_000)
            .map(|i| format!("<p><font id=f{i}>text{i}"))
            .collect();
        let bounded = bound_nesting(&html);
        let elements = Html::parse_document(&bounded)
            .select(&selector("*"))
            .count();
        assert!(elements < 1_000 * (MAX_FORMATTING + 3), "{elements}");
        assert_eq!(text(&bounded), text(&html));
    }

    /// Formatting elements that cannot be closed, because a table, a select
    /// or an object is open above them.
    #[test]
    fn formatting_below_a_scope_does_not_hold_the_scanner() {
        let distinct = |unit: &str, n: usize| -> String {
            (0..n).map(|i| unit.replace('N', &i.to_string())).collect()
        };
        for scope in [
            "table",
            "select",
            "object",
            "marquee",
            "template",
            "svg><desc",
        ] {
            for next in ["<a href=/z>z</a>", "<b id=z>z", "<nobr>z", "<i>z</i>"] {
                let html = format!("{}<{scope}>{next}", distinct("<b id=N>", 40));
                let bounded = bound_nesting(&html);
                assert!(bounded.len() < 3 * html.len(), "{html}");
                assert_eq!(links(&bounded), links(&html), "{html}");
                assert_eq!(text(&bounded), text(&html), "{html}");
            }
            let html = distinct(&format!("<a href=/N><{scope}>"), 40);
            assert_eq!(links(&bound_nesting(&html)), links(&html), "{html}");
        }
    }

    /// Tags over a limit still end the SVG or MathML they are in: what
    /// follows would be read as its content.
    #[test]
    fn tags_over_a_limit_still_end_foreign_content() {
        let many: String = (0..40).map(|i| format!("<b id=N{i}>")).collect();
        let bodies = "<body class=a>".repeat(20);
        let rest = "<style><a href=/no></style><a href=/yes>yes</a>";
        for html in [
            format!("{many}<math><b id=x>{rest}"),
            format!("{many}<svg><g><i>{rest}"),
            format!("{bodies}<math><body class=b>{rest}"),
        ] {
            let bounded = bound_nesting(&html);
            assert!(matches!(bounded, Cow::Owned(_)), "{html}");
            assert_eq!(links(&bounded), links(&html), "{html}");
            assert_eq!(text(&bounded), text(&html), "{html}");
        }
    }

    /// 32 elements reopened in each of many blocks: a few megabytes of page
    /// would be gigabytes of DOM.
    #[test]
    fn formatting_is_not_reopened_in_every_block() {
        let open: String = (0..30).map(|i| format!("<i id=i{i}>")).collect();
        let html = format!("<p>{open}{}", "<p>x".repeat(50_000));
        let bounded = bound_nesting(&html);
        let count = |html: &str| Html::parse_document(html).tree.nodes().count();
        assert!(count(&bounded) < 200_000, "{}", count(&bounded));
        assert_eq!(text(&bounded), text(&html));
        // A page of ordinary length keeps its formatting.
        let html = format!("<p>{open}{}", "<p>x".repeat(300));
        assert!(matches!(bound_nesting(&html), Cow::Borrowed(_)));
        // A table ends the one it is in, with the elements put before that.
        let html: String = (0..10_000)
            .map(|i| format!("<table><b id=b{i}>x"))
            .collect();
        let nodes = count(&bound_nesting(&html));
        assert!(nodes < 100_000, "{nodes}");
    }

    #[test]
    fn attributes_are_capped() {
        let attributes: String = (0..5_000).map(|i| format!(" a{i}='>'")).collect();
        let html = format!("<p>x<a href=/x{attributes}>link</a><br{attributes}/>y");
        let bounded = bound_nesting(&html);
        let parsed = Html::parse_document(&bounded);
        let count = |css: &str| {
            let element = parsed.select(&selector(css)).next().expect(css);
            element.value().attrs().count()
        };
        assert_eq!(count("a"), MAX_FORMATTING_ATTRIBUTES);
        assert_eq!(count("br"), MAX_ATTRIBUTES);
        assert_eq!(links(&bounded), ["/x"]);
        assert_eq!(text(&bounded), "xlinky");
        // The address of a link is kept wherever it is.
        for href in ["href=/x", "HREF = '/x'", "href=\"/x\" href=/no"] {
            let html = format!("<a{attributes} {href} rel=y>link</a>");
            let bounded = bound_nesting(&html);
            assert_eq!(links(&bounded), ["/x"], "{href}");
            assert_eq!(text(&bounded), "link");
        }

        let bodies: String = (0..100).map(|i| format!("<body a{i}>")).collect();
        let bounded = bound_nesting(&bodies).into_owned() + "x";
        let parsed = Html::parse_document(&bounded);
        let body = parsed.select(&selector("body")).next().expect("the body");
        assert_eq!(body.value().attrs().count(), MAX_ROOT_TAGS);
    }

    /// Nodes and attributes of the DOM.
    fn size(html: &str) -> usize {
        let document = Html::parse_document(html);
        let attributes = document.tree.nodes().map(|node| {
            let element = node.value().as_element();
            1 + element.map_or(0, |el| el.attrs().count())
        });
        attributes.sum()
    }

    /// Each copy html5ever makes of a formatting element has all its
    /// attributes. Without a limit these pages are 10 to 100 times larger.
    #[test]
    fn copies_of_formatting_elements_stay_bounded() {
        let attributes: String = (0..999).map(|i| format!(" a{i}")).collect();
        let (open, close) = ("<div>".repeat(480), "</div>".repeat(480));
        let same = "<b><b><b><b></b></b></b></b>";
        let pages = [
            // Opened again in every paragraph.
            format!("<p><b{attributes}>{}", "<p>x".repeat(10_000)),
            // Moved from block to block by its end tags.
            format!("<b{attributes}>{open}{}x{close}", "</b>".repeat(60)).repeat(10),
            // Only the last three of the same elements can be opened again.
            // An end tag closes the first, and not the one around them.
            (0..100)
                .map(|i| format!("<b id=b{i}>{same}"))
                .collect::<String>()
                + &"<p>x".repeat(20_000),
            // Links left open in the eighth block below them.
            (0..100)
                .map(|i| format!("<a href=/{i}>{}{}", &open[..45], &close[..54]))
                .collect::<String>()
                + &"<p>x".repeat(20_000),
        ];
        for html in pages {
            let start: String = html.chars().take(60).collect();
            let bounded = bound_nesting(&html);
            let size = size(&bounded);
            assert!(size < 2 * html.len(), "{start}: {size} for {}", html.len());
            assert_eq!(links(&bounded), links(&html), "{start}");
            let words = |html: &str| text(html).split_whitespace().collect::<String>();
            assert_eq!(words(&bounded), words(&html), "{start}");
        }
    }

    /// html5ever sorts the attributes of two elements to compare them.
    #[test]
    fn comparing_formatting_elements_stays_bounded() {
        let attributes: String = (0..999).map(|i| format!(" a{i}")).collect();
        let html: String = (0..30)
            .map(|i| format!("<b id=b{i}{attributes}>"))
            .collect::<String>()
            + &"<b></b>".repeat(50_000)
            + "<a href=/x>link</a>";
        let bounded = bound_nesting(&html);
        assert!(!bounded.contains("<b></b>"));
        assert_eq!(links(&bounded), ["/x"]);
        assert_eq!(text(&bounded).trim(), "link");
    }

    #[test]
    fn framesets_do_not_nest_without_end() {
        for start in [
            "",
            "<frameset><title>",
            "<frameset><svg>",
            "<frameset><!-- x -->",
        ] {
            for unit in ["<frameset><html>", "<FRAMESET rows=1><b><html>"] {
                let html = format!("{start}{}", unit.repeat(5_000));
                let bounded = bound_nesting(&html);
                let depth = depth(&bounded);
                assert!(depth <= MAX_OPEN_ELEMENTS + 5, "{start}{unit}: {depth}");
            }
        }
        // An ordinary page of frames is left alone.
        let html =
            "<frameset cols='1,2'><frame src=a><frameset><frame src=b></frameset></frameset>";
        assert!(matches!(bound_nesting(html), Cow::Borrowed(_)));
    }

    /// Random markup repeated many times, after more of the same: whatever
    /// html5ever makes of it, the DOM is at most a few times the page.
    #[test]
    fn random_repeated_markup_stays_bounded() {
        let names = [
            "div", "span", "p", "b", "a", "i", "li", "dd", "table", "td", "caption", "h2",
            "button", "select", "option", "form", "object", "svg", "title", "desc", "mi", "math",
            "font", "nobr", "template", "x-y", "body", "html", "frameset", "noframes", "em",
        ];
        let formatting = ["a", "b", "i", "font", "nobr"];
        let attributes: String = (0..40).map(|i| format!(" a{i}")).collect();
        let mut rng = Rng(0x5C4A_9012_2026_1222);
        for _ in 0..150 {
            let mut html = String::new();
            for size in [10_000, 60_000] {
                let mut used: Vec<&str> = (0..1 + rng.below(4))
                    .map(|_| names[rng.below(names.len())])
                    .collect();
                used.push(formatting[rng.below(formatting.len())]);
                let unit: Vec<String> = (0..1 + rng.below(9))
                    .map(|_| {
                        let name = used[rng.below(used.len())];
                        match rng.below(8) {
                            0 => "x".to_string(),
                            1..=3 => format!("</{name}>"),
                            4..=5 => format!("<{name} id=@>"),
                            6 => format!("<{name}{attributes}>"),
                            _ => format!("<{name}>"),
                        }
                    })
                    .collect();
                let unit = unit.concat();
                while html.len() < size {
                    html.push_str(&unit.replace('@', &html.len().to_string()));
                }
            }
            let bounded = bound_nesting(&html);
            let page = &html[html.len() - 300..];
            assert!(
                bounded.len() < 3 * html.len(),
                "{} bytes: {page}",
                bounded.len()
            );
            // The limits allow a small page a little more.
            let size = size(&bounded);
            assert!(size < html.len() + 100_000, "{size}: {page}");
        }
    }

    #[test]
    fn a_flattened_page_keeps_its_text_links_and_headings() {
        let html = "<!doctype html><title>T <b></title><base href=/b/><!-- no -->\
            <div><h2>One<div>two<p>w<b>o</b>rd <a href=/1><i>first<table><td>\
            <a href=/2>second</table></h2><script>'<a href=/no>'</script>end";
        let flat = flatten(html);
        assert_eq!(links(&flat), ["/1", "/2"]);
        assert!(depth(&flat) <= 3, "{flat}");
        let words = "T <b>One two word first second end";
        let title = text(&flat).replace("'<a href=/no>'", "");
        assert_eq!(
            title.split_whitespace().collect::<String>(),
            words.replace(' ', "")
        );
        assert!(Html::parse_document(&flat)
            .select(&selector("base"))
            .next()
            .is_some());
    }

    #[test]
    fn a_flattened_page_goes_on_after_an_empty_element_of_an_svg() {
        for empty in ["<style/>", "<script href=x />", "<title/>"] {
            // With and without an end tag of that name further on.
            for later in [
                "",
                "<svg><style>a</style><script>a</script><title>a</title></svg>",
            ] {
                let html = format!("<svg><g>{empty}</g></svg><p>Alpha <a href=/1>b</a>{later}");
                let flat = flatten(&html);
                assert_eq!(links(&flat), ["/1"], "{html}");
                assert!(text(&flat).contains("Alpha"), "{html}");
            }
        }
        // Outside of an SVG it opens an element all the same.
        let flat = flatten("<svg/><svg></svg><script src=x />'<a href=/no>'</script><a href=/1>");
        assert_eq!(links(&flat), ["/1"]);
    }

    fn links(html: &str) -> Vec<String> {
        let mut links: Vec<String> = Html::parse_document(html)
            .select(&selector("a[href]"))
            .filter_map(|a| a.value().attr("href").map(str::to_string))
            .collect();
        links.sort();
        // html5ever repeats a link it reopens.
        links.dedup();
        links
    }

    /// Random tag soup against html5ever itself, with a low bound: the DOM
    /// and the output stay bounded, every link and word is kept, and a page
    /// that never comes near the bound is left alone.
    #[test]
    fn random_pages_are_followed_as_html5ever_does() {
        for seed in 1..=3 {
            fuzz(0x5C4A_9012_2026_0090 ^ (seed << 40), 4_000, 24);
        }
    }

    fn fuzz(seed: u64, pages: usize, bound: usize) {
        let names = [
            "div",
            "span",
            "p",
            "b",
            "a",
            "i",
            "li",
            "ul",
            "ol",
            "dd",
            "dl",
            "table",
            "tr",
            "td",
            "tbody",
            "caption",
            "h2",
            "h3",
            "section",
            "button",
            "select",
            "option",
            "form",
            "object",
            "svg",
            "g",
            "link",
            "title",
            "desc",
            "math",
            "mi",
            "pre",
            "code",
            "font",
            "nobr",
            "template",
            "ruby",
            "rt",
            "x-y",
            "br",
            "img",
            "script",
            "style",
            "blockquote",
            "th",
            "marquee",
            "applet",
            "foreignObject",
            "annotation-xml",
            "colgroup",
            "col",
            "optgroup",
            "input",
            "hr",
            "em",
            "strong",
            "u",
            "s",
            "small",
            "big",
            "tt",
            "strike",
            "textarea",
            "body",
            "html",
            "head",
            "thead",
            "rp",
            "rtc",
            "article",
            "noscript",
            "iframe",
            "xmp",
            "frameset",
            "frame",
            "noframes",
        ];
        let formatting = ["a", "b", "i", "font", "code", "nobr", "em"];
        let mut rng = Rng(seed);
        let (mut rewritten, mut needlessly, mut flattened) = (0, 0, 0);
        let (mut without_links, mut without_words) = (0, 0);
        for _ in 0..pages {
            // Few names per page, so that they do nest.
            let mut used: Vec<&str> = (0..2 + rng.below(6))
                .map(|_| names[rng.below(names.len())])
                .collect();
            used.push(formatting[rng.below(formatting.len())]);
            let closing = 1 + rng.below(9);
            let mut html = String::new();
            for i in 0..rng.below(300) {
                let name = used[rng.below(used.len())];
                match rng.below(12) {
                    0..=1 => html.push_str(&format!("w{i} ")),
                    n if n <= closing + 1 => html.push_str(&format!("</{name}>")),
                    _ if name == "a" => html.push_str(&format!("<a href=/{i}>")),
                    // The same element again, or one with its own attribute.
                    _ if rng.below(2) == 0 => html.push_str(&format!("<{name} id=n{i}>")),
                    _ => html.push_str(&format!("<{name}>")),
                }
            }
            let bounded = bound_nesting_to(&html, bound);
            let after = depth(&bounded);
            assert!(
                after <= 4 * (bound + MAX_FORMATTING) + 12,
                "{after} deep: {html}"
            );
            assert!(
                bounded.len() <= 4 * html.len(),
                "{} bytes: {html}",
                bounded.len()
            );
            if matches!(bounded, Cow::Borrowed(_)) {
                continue;
            }
            rewritten += 1;
            let limits = Limits {
                reopened: 1 << 20,
                adopted: 1 << 20,
                compared: 1 << 20,
            };
            if !matches!(scan(&html, bound, limits), Scan::Rewritten(ref b) if *b == *bounded) {
                flattened += 1;
            }
            // None lost. More can be kept: html5ever ignores the text in some
            // parts of a table or a template.
            let words = |html: &str| {
                let text = text(html);
                let words = text.split(|c: char| !c.is_alphanumeric());
                // Not the markup that a `<textarea>` shows.
                let words = words.filter(|word| word.starts_with('w'));
                words.map(str::to_string).collect::<HashSet<_>>()
            };
            let (before, after) = (words(&html), words(&bounded));
            let lost: Vec<_> = before.difference(&after).collect();
            if !lost.is_empty() {
                // As for the links below.
                assert!(html.contains("<template"), "{lost:?} lost: {html}");
                without_words += 1;
            }
            let after = links(&bounded);
            if links(&html).iter().any(|link| !after.contains(link)) {
                // Only where SVG had to be closed (a `<textarea>` or a
                // `<title>` that was an SVG element makes text of them), or a
                // template (html5ever ignores what is in one after a `<col>`).
                let expected = ["<svg", "<math", "<template"];
                assert!(expected.iter().any(|tag| html.contains(tag)), "{html}");
                without_links += 1;
            }
            if depth(&html) < bound / 2 && !has_many_framesets(&html) {
                needlessly += 1;
            }
        }
        eprintln!(
            "{rewritten} of {pages} rewritten, {needlessly} needlessly, {flattened} flattened, {without_links} with fewer links, {without_words} with fewer words"
        );
        assert!(
            without_words * 500 < pages,
            "{without_words} with fewer words"
        );
        assert!(
            without_links * 100 < pages,
            "{without_links} with fewer links"
        );
        assert!(rewritten > pages / 20, "{rewritten} rewritten");
        assert!(
            needlessly * 100 < pages,
            "{needlessly} rewritten needlessly"
        );
        assert!(flattened * 100 < pages, "{flattened} flattened");
    }
}
