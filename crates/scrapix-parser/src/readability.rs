//! Readability-style content extraction
//!
//! Extracts the main content from a web page by removing boilerplate
//! (navigation, ads, footers, etc.) and keeping the main article content.

use std::sync::OnceLock;

use ego_tree::iter::Edge;
use scraper::{ElementRef, Html, Selector};

// Pre-compiled selectors used in readability extraction (compiled once on first use)
static BODY_SELECTOR: OnceLock<Selector> = OnceLock::new();

fn body_selector() -> &'static Selector {
    BODY_SELECTOR.get_or_init(|| Selector::parse("body").unwrap())
}

/// Configuration for content extraction
#[derive(Debug, Clone)]
pub struct ReadabilityConfig {
    /// Minimum length of a paragraph for it to count when the content is
    /// looked for, and to be read when no container of the content is found
    pub min_paragraph_length: usize,
    /// Minimum text density (text/total characters ratio)
    pub min_text_density: f64,
    /// Tags to remove completely
    pub remove_tags: Vec<String>,
    /// Class names that indicate non-content
    pub negative_classes: Vec<String>,
    /// Class names that indicate content
    pub positive_classes: Vec<String>,
}

impl Default for ReadabilityConfig {
    fn default() -> Self {
        Self {
            min_paragraph_length: 25,
            min_text_density: 0.3,
            remove_tags: vec![
                "head".to_string(),
                "script".to_string(),
                "style".to_string(),
                "noscript".to_string(),
                "iframe".to_string(),
                "svg".to_string(),
                "nav".to_string(),
                "footer".to_string(),
                "header".to_string(),
                "aside".to_string(),
                "form".to_string(),
                "button".to_string(),
                "input".to_string(),
                "select".to_string(),
                "textarea".to_string(),
            ],
            negative_classes: vec![
                "sidebar".to_string(),
                "nav".to_string(),
                "navigation".to_string(),
                "menu".to_string(),
                "footer".to_string(),
                "header".to_string(),
                "comment".to_string(),
                "comments".to_string(),
                "ad".to_string(),
                "ads".to_string(),
                "advertisement".to_string(),
                "social".to_string(),
                "share".to_string(),
                "related".to_string(),
                "recommended".to_string(),
                "popular".to_string(),
                "trending".to_string(),
                "breadcrumb".to_string(),
                "pagination".to_string(),
                "widget".to_string(),
            ],
            positive_classes: vec![
                "article".to_string(),
                "content".to_string(),
                "main".to_string(),
                "post".to_string(),
                "entry".to_string(),
                "text".to_string(),
                "body".to_string(),
                "story".to_string(),
            ],
        }
    }
}

/// Extract main content from HTML
pub fn extract_content(html: &str) -> String {
    extract_content_with_config(html, &ReadabilityConfig::default())
}

/// Extract main content with custom configuration
pub fn extract_content_with_config(html: &str, config: &ReadabilityConfig) -> String {
    let document = crate::dom::parse_html_document(html);
    extract_content_from_dom(&document, config)
}

/// Extract main content from a pre-parsed DOM, avoiding redundant parsing
pub fn extract_content_from_dom(document: &Html, config: &ReadabilityConfig) -> String {
    // Try to find the main content container
    if let Some(content) = find_main_content(document, config) {
        return content;
    }

    // Fallback: extract all text from body, filtering out noise
    extract_body_content(document, config)
}

/// Find the main content container
fn find_main_content(document: &Html, config: &ReadabilityConfig) -> Option<String> {
    // Try semantic HTML5 elements first
    let semantic_selectors = [
        "article",
        "main",
        "[role='main']",
        "[role='article']",
        ".article",
        ".post",
        ".content",
        "#content",
        "#main",
        ".entry-content",
        ".post-content",
    ];

    // The first semantic element with some text, kept when nothing scores
    // better: a short `<main>` is still the page's content, the whole body
    // (skip links, menus) is not.
    let mut short_semantic: Option<String> = None;
    for selector_str in &semantic_selectors {
        if let Ok(selector) = Selector::parse(selector_str) {
            if let Some(element) = document.select(&selector).next() {
                let content = extract_element_content(&element, config);
                if content.blocks > 200 + PART_BREAK.len() {
                    return Some(content.join());
                }
                if short_semantic.is_none() && content.blocks > 0 {
                    short_semantic = Some(content.join());
                }
            }
        }
    }

    // Score-based approach: find the element with highest content score
    let (best_element, best_score) = best_scored(document, config);

    if best_score > 50.0 {
        if let Some(element) = best_element {
            return Some(extract_element_content(&element, config).join());
        }
    }

    short_semantic
}

/// What is inside an element that counts for its score.
#[derive(Clone, Copy, Default)]
struct Totals {
    /// What the paragraphs are worth.
    paragraphs: f64,
    links: usize,
    /// Bytes of text, scripts and styles left out.
    text: usize,
}

/// The `<div>`, `<section>` or `<article>` most likely to be the content
/// (the one created first, of equals) and its score. One pass, each element
/// adding up its children: reading the subtree of each costs the page times
/// its nesting.
fn best_scored<'a>(
    document: &'a Html,
    config: &ReadabilityConfig,
) -> (Option<ElementRef<'a>>, f64) {
    let (mut best, mut best_score) = (None::<ElementRef<'a>>, 0.0);
    // What each open node has so far.
    let mut open: Vec<Totals> = Vec::new();
    for edge in document.tree.root().traverse() {
        let node = match edge {
            Edge::Open(_) => {
                open.push(Totals::default());
                continue;
            }
            Edge::Close(node) => node,
        };
        let Some(mut totals) = open.pop() else {
            break;
        };
        if let Some(text) = node.value().as_text() {
            totals.text = text.len();
        } else if let Some(element) = ElementRef::wrap(node) {
            match element.value().name() {
                "div" | "section" | "article" => {
                    let score = score_element(&element, &totals, config);
                    let first = best.is_some_and(|best| element.id() < best.id());
                    if score > best_score || (score == best_score && first) {
                        (best, best_score) = (Some(element), score);
                    }
                }
                "p" => {
                    let words = element.text().collect::<String>();
                    totals.paragraphs += match words.split_whitespace().count() {
                        101.. => 13.0,
                        51.. => 8.0,
                        _ => 3.0,
                    };
                }
                "a" => totals.links += 1,
                "script" | "style" | "noscript" => totals.text = 0,
                _ => {}
            }
        } else {
            // The content of a `<template>` is not shown.
            totals.text = 0;
        }
        if let Some(parent) = open.last_mut() {
            parent.paragraphs += totals.paragraphs;
            parent.links += totals.links;
            parent.text += totals.text;
        }
    }
    (best, best_score)
}

/// Score an element based on content likelihood
fn score_element(element: &ElementRef, inside: &Totals, config: &ReadabilityConfig) -> f64 {
    let mut score = inside.paragraphs;

    // Get class and id attributes
    let class = element.value().attr("class").unwrap_or("");
    let id = element.value().attr("id").unwrap_or("");
    let combined = format!("{} {}", class, id);

    // Negative indicators
    for neg in &config.negative_classes {
        if names_any(&combined, std::slice::from_ref(neg)) {
            score -= 25.0;
        }
    }

    // Positive indicators
    for pos in &config.positive_classes {
        if names_any(&combined, std::slice::from_ref(pos)) {
            score += 25.0;
        }
    }

    // Penalty for too many links
    if inside.text > 0 {
        let link_density = inside.links as f64 / (inside.text as f64 / 100.0);
        if link_density > 0.5 {
            score -= link_density * 10.0;
        }
    }

    score
}

/// Extract content from an element
fn extract_element_content(element: &ElementRef, config: &ReadabilityConfig) -> Content {
    let mut content = Content::default();
    let reading = Reading {
        skip_tags: config.remove_tags.iter().map(|s| s.as_str()).collect(),
        config,
        whole_page: false,
        bare_text: true,
    };

    // The element was chosen as the page's content (`<main>`, `<article>`,
    // the best-scored block): its own classes do not veto it, only its
    // descendants' do. `<main class="… group-data-[menu=opened]/body:hidden">`
    // is the content, not a menu.
    extract_text_inner(element, &reading, &mut content);
    content.end_line(&reading);
    content
}

/// How the elements below one are read.
#[derive(Clone)]
struct Reading<'a> {
    skip_tags: Vec<&'a str>,
    config: &'a ReadabilityConfig,
    /// No container of the content was found: what is read may be around it.
    whole_page: bool,
    /// Whether text that is in no block (`<td>`, `<dd>`, bare text) is read.
    bare_text: bool,
}

const PART_BREAK: &str = "\n\n";

/// The text read so far.
#[derive(Default)]
struct Content {
    parts: Vec<String>,
    /// Bytes of the paragraphs, headings, lists and code in `parts`. Which
    /// container is the content is decided on them only.
    blocks: usize,
    /// The text since the last block, which is a part once it ends.
    line: String,
    line_has_text: bool,
    /// Where the last code of the line ends, to keep the next one apart.
    code_end: usize,
    /// Where the current cell of the line starts, and what it has.
    cell: usize,
    cell_links: usize,
    cell_has_text: bool,
    /// Links the current text is in.
    in_links: usize,
}

impl Content {
    fn push_block(&mut self, text: String) {
        self.blocks += text.len() + PART_BREAK.len();
        self.parts.push(text);
    }

    fn push_bare(&mut self, text: &str) {
        self.line.push_str(text);
        if self.in_links == 0 {
            self.cell_has_text |= text.contains(char::is_alphanumeric);
        }
    }

    /// End a table cell or a line of text. Several links and nothing else
    /// are a menu.
    fn end_cell(&mut self) {
        if !self.cell_has_text && self.cell_links > 1 {
            self.line.truncate(self.cell);
        }
        self.line_has_text |= self.cell_has_text;
        self.line.push(' ');
        self.cell = self.line.len();
        self.cell_links = 0;
        self.cell_has_text = false;
    }

    fn end_line(&mut self, reading: &Reading) {
        self.end_cell();
        // Outside the content, a link on its own leads somewhere else too.
        if self.line_has_text || !reading.whole_page {
            let text = self.line.split_whitespace().collect::<Vec<_>>().join(" ");
            if text.contains(char::is_alphanumeric) && !is_garbage_content(&text) {
                self.parts.push(text);
            }
        }
        self.line.clear();
        self.code_end = 0;
        self.cell = 0;
        self.line_has_text = false;
    }

    fn join(self) -> String {
        self.parts.join(PART_BREAK)
    }
}

/// Elements whose text belongs to the line around them.
fn is_inline(tag: &str) -> bool {
    matches!(
        tag,
        "a" | "abbr"
            | "b"
            | "bdi"
            | "bdo"
            | "big"
            | "cite"
            | "data"
            | "del"
            | "dfn"
            | "em"
            | "font"
            | "i"
            | "ins"
            | "kbd"
            | "label"
            | "mark"
            | "q"
            | "s"
            | "samp"
            | "small"
            | "span"
            | "strike"
            | "strong"
            | "sub"
            | "sup"
            | "time"
            | "tt"
            | "u"
            | "var"
            | "wbr"
    )
}

/// Whether the text in no block below the element is not the page's: what a
/// player shows when it cannot play, dialogs, cookie notices, menus.
fn is_aside(element: &ElementRef) -> bool {
    let el = element.value();
    matches!(
        el.name(),
        "audio"
            | "canvas"
            | "datalist"
            | "dialog"
            | "embed"
            | "noembed"
            | "noframes"
            | "object"
            | "template"
            | "title"
            | "video"
    ) || el.attr("role").is_some_and(|role| {
        matches!(
            role,
            "alertdialog"
                | "banner"
                | "contentinfo"
                | "dialog"
                | "menu"
                | "menubar"
                | "navigation"
                | "search"
        )
    }) || [Some(el.name()), el.attr("class"), el.attr("id")]
        .into_iter()
        .flatten()
        .flat_map(|attr| attr.split(|c: char| !c.is_ascii_alphanumeric()))
        .flat_map(camel_words)
        .any(|word| {
            let word = word.to_ascii_lowercase();
            ["cookie", "consent", "gdpr"]
                .iter()
                .any(|notice| names(&word, notice))
        })
}

/// Whether the element has text that is not in a link.
fn has_text_of_its_own(element: &ElementRef, skip_tags: &[&str]) -> bool {
    element
        .children()
        .any(|child| match ElementRef::wrap(child) {
            Some(child) => {
                let tag = child.value().name();
                tag != "a"
                    && !skip_tags.contains(&tag)
                    && !is_hidden(&child)
                    && has_text_of_its_own(&child, skip_tags)
            }
            None => child
                .value()
                .as_text()
                .is_some_and(|text| text.contains(char::is_alphanumeric)),
        })
}

/// Whether a `class` (or `id`) attribute names one of `keywords`, word by
/// word: `ad-banner`, `main-nav`, `navbar`, `sidebar-left` and `megamenu`
/// do, `address`, `shadow-md`, `downloads` and `navy` do not. A word names a
/// keyword when it is the keyword, its plural, or a compound starting with
/// it (`navbar`) or, for keywords of four letters or more, ending with it
/// (`megamenu`).
///
/// Tokens with a `:` are left out: a Tailwind variant (`md:hidden`,
/// `group-data-[menu=opened]/body:hidden`) styles the element in some state,
/// it does not say what the element is.
fn names_any(attr: &str, keywords: &[String]) -> bool {
    attr.split_whitespace()
        .filter(|token| !token.contains(':'))
        .flat_map(|token| token.split(|c: char| !c.is_ascii_alphanumeric()))
        .flat_map(camel_words)
        .any(|word| {
            let word = word.to_ascii_lowercase();
            keywords.iter().any(|keyword| names(&word, keyword))
        })
}

/// `mainNav` -> `main`, `Nav`; `sidebar` -> `sidebar`.
fn camel_words(word: &str) -> Vec<&str> {
    let bytes = word.as_bytes();
    let mut words = Vec::new();
    let mut start = 0;
    for i in 1..bytes.len() {
        if bytes[i].is_ascii_uppercase() && bytes[i - 1].is_ascii_lowercase() {
            words.push(&word[start..i]);
            start = i;
        }
    }
    if start < bytes.len() {
        words.push(&word[start..]);
    }
    words
}

fn names(word: &str, keyword: &str) -> bool {
    word == keyword
        || word.strip_suffix('s') == Some(keyword)
        || (keyword.len() >= 3 && word.len() >= keyword.len() + 3 && word.starts_with(keyword))
        || (keyword.len() >= 4 && word.len() >= keyword.len() + 3 && word.ends_with(keyword))
}

/// Whether the element's own classes name a non-content block (sidebar,
/// navigation, ads, ...).
fn is_negative(element: &ElementRef, config: &ReadabilityConfig) -> bool {
    element
        .value()
        .attr("class")
        .is_some_and(|class| names_any(class, &config.negative_classes))
}

/// The display utilities a responsive variant can show a hidden element
/// with (`hidden md:block`, Bootstrap's `d-none d-md-flex`).
const SHOWN_AS: &[&str] = &[
    "block",
    "flex",
    "grid",
    "inline",
    "inline-block",
    "inline-flex",
    "inline-grid",
    "table",
    "contents",
    "flow-root",
];

/// Whether the element is not shown: the `hidden` attribute,
/// `aria-hidden="true"`, an inline `display: none`, or a `hidden` /
/// `d-none` / `sr-only` / `visually-hidden` class that no responsive
/// variant turns back on.
fn is_hidden(element: &ElementRef) -> bool {
    let el = element.value();
    if el.attr("hidden").is_some() || el.attr("aria-hidden") == Some("true") {
        return true;
    }
    if let Some(style) = el.attr("style") {
        let style: String = style
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        if style.contains("display:none") || style.contains("visibility:hidden") {
            return true;
        }
    }
    let Some(class) = el.attr("class") else {
        return false;
    };
    let mut hidden = false;
    for token in class.split_whitespace() {
        match token {
            "hidden" | "d-none" | "sr-only" | "visually-hidden" | "screen-reader-text" => {
                hidden = true
            }
            _ => {
                // `md:block`, `d-md-block`: shown on some screens (printing
                // is not one).
                let shown = match token.rsplit_once(':') {
                    Some((variant, utility)) => {
                        !variant.contains("print") && SHOWN_AS.contains(&utility)
                    }
                    None => token.strip_prefix("d-").is_some_and(|rest| {
                        rest.split_once('-').is_some_and(|(breakpoint, display)| {
                            breakpoint != "print" && SHOWN_AS.contains(&display)
                        })
                    }),
                };
                if shown {
                    return false;
                }
            }
        }
    }
    hidden
}

/// Elements whose text is a block of its own: their text is set apart from
/// the text around them (`<dt>About</dt><dd>The hotel…</dd>` reads
/// "About The hotel…", not "AboutThe hotel…").
fn is_block(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "blockquote"
            | "br"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "figcaption"
            | "figure"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "hr"
            | "li"
            | "main"
            | "ol"
            | "p"
            | "section"
            | "table"
            | "td"
            | "th"
            | "tr"
            | "ul"
    )
}

/// Collect visible text from an element, skipping unwanted child tags.
///
/// Unlike `element.text().collect()` from the scraper crate (which grabs ALL text
/// nodes regardless of parent tags), this function respects `skip_tags` and won't
/// collect text inside `<script>`, `<style>`, etc.
fn filtered_text(element: &ElementRef, skip_tags: &[&str]) -> String {
    let mut buf = String::new();
    filtered_text_recursive(element, skip_tags, false, &mut buf);
    buf
}

/// [`filtered_text`] for prose: hidden elements left out, blocks set apart,
/// whitespace collapsed.
fn block_text(element: &ElementRef, skip_tags: &[&str]) -> String {
    let mut buf = String::new();
    filtered_text_recursive(element, skip_tags, true, &mut buf);
    buf.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn filtered_text_recursive(
    element: &ElementRef,
    skip_tags: &[&str],
    prose: bool,
    buf: &mut String,
) {
    for child in element.children() {
        if let Some(child_element) = ElementRef::wrap(child) {
            let tag = child_element.value().name();
            if skip_tags.contains(&tag) || (prose && is_hidden(&child_element)) {
                continue;
            }
            let block = prose && is_block(tag);
            if block {
                buf.push(' ');
            }
            filtered_text_recursive(&child_element, skip_tags, prose, buf);
            if block {
                buf.push(' ');
            }
        } else if let Some(text) = child.value().as_text() {
            buf.push_str(text);
        }
    }
}

/// Recursively extract text from element
fn extract_text_recursive(element: &ElementRef, reading: &Reading, content: &mut Content) {
    let tag_name = element.value().name();

    // Skip unwanted tags, hidden elements and non-content blocks
    if reading.skip_tags.contains(&tag_name)
        || is_hidden(element)
        || is_negative(element, reading.config)
    {
        return;
    }

    if reading.bare_text && is_aside(element) {
        content.end_line(reading);
        let blocks_only = Reading {
            bare_text: false,
            ..reading.clone()
        };
        return extract_text_inner(element, &blocks_only, content);
    }
    if reading.whole_page && tag_name == "main" {
        content.end_line(reading);
        let main = Reading {
            whole_page: false,
            ..reading.clone()
        };
        extract_text_inner(element, &main, content);
        return content.end_line(&main);
    }

    extract_text_inner(element, reading, content);
}

/// [`extract_text_recursive`] once the element itself is kept.
fn extract_text_inner(element: &ElementRef, reading: &Reading, content: &mut Content) {
    let tag_name = element.value().name();
    let skip_tags = reading.skip_tags.as_slice();

    // Handle block-level elements
    match tag_name {
        "p" | "div" | "section" | "article" | "blockquote" | "li" => {
            content.end_line(reading);
            let text = block_text(element, skip_tags);
            if text.len() >= reading.config.min_paragraph_length {
                content.push_block(text);
            } else if reading.bare_text
                && !reading.whole_page
                && has_text_of_its_own(element, skip_tags)
            {
                content.parts.push(text);
            }
        }
        // Plain text: no markdown markers (`#`, `- `, fences). The output
        // is the documents' `content`, documented as plain text; `markdown`
        // is built from the HTML separately.
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            content.end_line(reading);
            let text = block_text(element, skip_tags);
            if !text.is_empty() {
                content.push_block(text);
            }
        }
        "ul" | "ol" => {
            content.end_line(reading);
            for li in list_items(element) {
                if is_hidden(&li) {
                    continue;
                }
                let text = block_text(&li, skip_tags);
                if !text.is_empty() {
                    content.push_block(text);
                }
            }
        }
        "pre" | "code" => {
            let text = filtered_text(element, skip_tags);
            let text = text.trim();
            if text.is_empty() {
                return;
            }
            // Code in a line of text is part of it.
            if tag_name == "code" && reading.bare_text && !text.contains('\n') {
                content.blocks += text.len() + PART_BREAK.len();
                if content.code_end == content.line.len() {
                    content.line.push(' ');
                }
                content.push_bare(text);
                content.code_end = content.line.len();
                content.cell_has_text = true;
            } else {
                content.end_line(reading);
                content.push_block(text.to_string());
            }
        }
        _ => {
            // What the element is to the line of text around it
            let is_cell = matches!(tag_name, "td" | "th" | "dd" | "br");
            let is_line = !is_cell && !is_inline(tag_name);
            if is_cell {
                content.end_cell();
            } else if is_line {
                content.end_line(reading);
            }
            let is_link = tag_name == "a";
            if is_link {
                content.in_links += 1;
                content.cell_links += 1;
            }
            // Recurse into children
            for child in element.children() {
                if let Some(child_element) = ElementRef::wrap(child) {
                    extract_text_recursive(&child_element, reading, content);
                } else if let Some(text) = child.value().as_text() {
                    if reading.bare_text {
                        content.push_bare(text);
                    }
                }
            }
            if is_link {
                content.in_links -= 1;
            }
            // `<dt>SLA</dt><dd>99.9%</dd>` is one line.
            if is_cell || tag_name == "dt" {
                content.end_cell();
            } else if is_line {
                content.end_line(reading);
            }
        }
    }
}

/// Items in items read on their own: each is also in the text of the items
/// around it, so a list in a list, over and over, would be read that often.
const MAX_ITEM_NESTING: usize = 8;

/// The items of a list and of the lists in it, in document order.
fn list_items<'a>(list: &ElementRef<'a>) -> Vec<ElementRef<'a>> {
    let mut items = Vec::new();
    let mut stack: Vec<_> = list.children().rev().map(|child| (child, 0)).collect();
    while let Some((node, mut around)) = stack.pop() {
        if let Some(item) = ElementRef::wrap(node).filter(|el| el.value().name() == "li") {
            if around == MAX_ITEM_NESTING {
                continue;
            }
            items.push(item);
            around += 1;
        }
        stack.extend(node.children().rev().map(|child| (child, around)));
    }
    items
}

/// Recursively collect raw text from an element, skipping unwanted tags and negative classes.
/// Unlike `extract_text_recursive`, this doesn't structure the output — it just gathers
/// all visible text for the last-resort fallback.
fn collect_filtered_text(
    element: &ElementRef,
    skip_tags: &[&str],
    config: &ReadabilityConfig,
    parts: &mut Vec<String>,
) {
    let tag_name = element.value().name();

    if skip_tags.contains(&tag_name) || is_hidden(element) || is_negative(element, config) {
        return;
    }

    for child in element.children() {
        if let Some(child_element) = ElementRef::wrap(child) {
            collect_filtered_text(&child_element, skip_tags, config, parts);
        } else if let Some(text) = child.value().as_text() {
            let t = text.trim();
            if !t.is_empty() {
                parts.push(t.to_string());
            }
        }
    }
}

/// Extract content from body as fallback
fn extract_body_content(document: &Html, config: &ReadabilityConfig) -> String {
    let mut content = Content::default();

    // Try to find body
    if let Some(body) = document.select(body_selector()).next() {
        let reading = Reading {
            skip_tags: config.remove_tags.iter().map(|s| s.as_str()).collect(),
            config,
            whole_page: true,
            bare_text: true,
        };
        extract_text_recursive(&body, &reading, &mut content);
        content.end_line(&reading);
    }

    // If structured extraction found nothing, do a raw text walk on <body>
    // but still skip unwanted tags (script, footer, nav, etc.)
    if content.blocks == 0 {
        let body = match document.select(body_selector()).next() {
            Some(b) => b,
            None => return String::new(),
        };
        let skip_tags: Vec<&str> = config.remove_tags.iter().map(|s| s.as_str()).collect();
        let mut raw_parts = Vec::new();
        collect_filtered_text(&body, &skip_tags, config, &mut raw_parts);
        let cleaned = raw_parts.join(" ");
        let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if cleaned.is_empty() || is_garbage_content(&cleaned) {
            return String::new();
        }
        return cleaned;
    }

    let result = content.join();
    // Final quality check: if the extracted content looks like serialized data, discard it
    if is_garbage_content(&result) {
        return String::new();
    }
    result
}

/// Detect if extracted content is serialized framework data (not human-readable content).
///
/// This catches Next.js RSC payloads (`self.__next_f`), webpack chunks, and similar
/// JavaScript framework serialization artifacts that occasionally slip through
/// as text content.
fn is_garbage_content(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }

    // Check for Next.js RSC payload patterns
    let garbage_markers = [
        "self.__next_f",
        "__next_f.push",
        "self.__next_data",
        "$Sreact.",
        "\"$undefined\"",
        "static/chunks/",
    ];

    let marker_count = garbage_markers
        .iter()
        .filter(|marker| text.contains(*marker))
        .count();

    // If 2+ markers are found, it's almost certainly RSC garbage
    if marker_count >= 2 {
        return true;
    }

    // Heuristic: if the text has a very high ratio of escaped characters and JSON-like
    // syntax, it's likely serialized data rather than human-readable content.
    // Count backslash-escaped sequences and JSON structural characters.
    let total_chars = text.len();
    if total_chars > 500 {
        let escape_count = text.matches("\\\"").count() + text.matches("\\\\").count();
        let escape_ratio = (escape_count as f64) / (total_chars as f64);
        if escape_ratio > 0.02 {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_is_plain_text_without_markdown_markers() {
        // httpbin.org/html: an <h1> and paragraphs, no main container.
        let html = r#"<html><body><h1>Herman Melville - Moby-Dick</h1>
            <div><p>Availing himself of the mild, summer-cool weather that now reigned in these latitudes.</p></div>
            <ul><li>First item of the list</li></ul><pre><code>let x = 1;</code></pre></body></html>"#;
        let text = extract_content(html);
        assert!(text.contains("Herman Melville - Moby-Dick"), "{text}");
        assert!(!text.contains("# "), "{text}");
        assert!(!text.contains("- First"), "{text}");
        assert!(!text.contains("```"), "{text}");
        assert!(text.contains("let x = 1;"), "{text}");
    }

    #[test]
    fn test_extract_article() {
        let html = r#"
            <html>
            <body>
                <nav>Navigation menu</nav>
                <article>
                    <h1>Article Title</h1>
                    <p>This is the first paragraph of the article with enough content to be considered valid text that should be extracted by the readability algorithm.</p>
                    <p>This is the second paragraph with more interesting content about the topic at hand that we want to extract and process.</p>
                </article>
                <footer>Footer content</footer>
            </body>
            </html>
        "#;

        let content = extract_content(html);
        assert!(content.contains("Article Title"));
        assert!(content.contains("first paragraph"));
        assert!(!content.contains("Navigation"));
        assert!(!content.contains("Footer"));
    }

    #[test]
    fn test_extract_main_content() {
        let html = r#"
            <html>
            <body>
                <main>
                    <p>Main content paragraph that is long enough to be considered valid content for extraction purposes.</p>
                </main>
                <aside>Sidebar content</aside>
            </body>
            </html>
        "#;

        let content = extract_content(html);
        assert!(content.contains("Main content"));
        assert!(!content.contains("Sidebar"));
    }

    #[test]
    fn test_code_blocks() {
        let html = r#"
            <html>
            <body>
                <article>
                    <p>Here is some code:</p>
                    <pre><code>fn main() { println!("Hello"); }</code></pre>
                </article>
            </body>
            </html>
        "#;

        let content = extract_content(html);
        // The code content should be extracted (may or may not have backticks depending on extraction path)
        assert!(
            content.contains("fn main()"),
            "Expected 'fn main()' in content: {}",
            content
        );
    }

    #[test]
    fn test_garbage_detection_nextjs_rsc() {
        assert!(is_garbage_content(
            r#"self.__next_f.push([1,"0:{\"P\":null}"])"#
        ));
        assert!(is_garbage_content(
            r#"(self.__next_f=self.__next_f||[]).push([0]) self.__next_f.push([1,"$Sreact.fragment"])"#
        ));
    }

    #[test]
    fn test_garbage_detection_normal_content() {
        assert!(!is_garbage_content(
            "This is a normal paragraph about Meilisearch search engine."
        ));
        assert!(!is_garbage_content(""));
    }

    #[test]
    fn test_rsc_inside_content_container() {
        // Regression test: script tags inside a content container were leaking
        // through because element.text().collect() ignores tag boundaries.
        let html = r#"
            <html>
            <body>
                <main>
                    <p>This is actual page content that should be long enough to be extracted by readability.</p>
                    <script>(self.__next_f=self.__next_f||[]).push([0])</script>
                    <script>self.__next_f.push([1,"$Sreact.fragment\n\"some\":\"json\""])</script>
                    <p>Another paragraph with real content about how Meilisearch works with search.</p>
                </main>
            </body>
            </html>
        "#;
        let content = extract_content(html);
        assert!(
            !content.contains("__next_f"),
            "RSC payload should not appear in content: {}",
            content
        );
        assert!(content.contains("actual page content"));
        assert!(content.contains("Another paragraph"));
    }

    #[test]
    fn test_address_not_penalized_as_ad() {
        // "ad" in negative_classes matches "address" via contains() — documenting known false positive
        let html = r#"
            <html>
            <body>
                <div class="address">
                    <p>This is the company address section with plenty of content that should be extracted normally without penalization from the readability algorithm.</p>
                    <p>123 Main Street, City, State 12345. The address information is important content.</p>
                </div>
            </body>
            </html>
        "#;
        let content = extract_content(html);
        assert!(content.contains("123 Main Street"), "{content}");
    }

    #[test]
    fn classes_are_matched_word_by_word() {
        let negative = ReadabilityConfig::default().negative_classes;
        for class in [
            "ad-banner",
            "ads",
            "main-nav",
            "navbar",
            "sidebar-left",
            "site_footer",
            "megamenu",
            "breadcrumbs",
            "mainNav",
        ] {
            assert!(names_any(class, &negative), "{class}");
        }
        for class in [
            "address",
            "shadow-md",
            "rounded-lg loading",
            "downloads",
            "threads",
            "bg-navy-500",
            "md:hidden",
            "group-data-[menu=opened]/body:hidden",
            "gradient",
        ] {
            assert!(!names_any(class, &negative), "{class}");
        }
    }

    /// A Next.js + Tailwind page (nous-larochelle.fr): skip links before a
    /// `<main>` whose class hides it while the menu is open. The class used
    /// to veto the whole `<main>` ("menu"), leaving "Skip to main content".
    #[test]
    fn tailwind_main_hidden_while_the_menu_is_open_is_the_content() {
        let html = r##"
            <html><body class="group/body" data-menu="closed">
              <ul>
                <li><a class="fixed -translate-y-full focus:translate-y-0" href="#main-content">Skip to main content</a></li>
                <li><a class="fixed -translate-y-full focus:translate-y-0" href="#footer">Skip to footer</a></li>
              </ul>
              <header><nav><a href="/en">Home</a><a href="/en/inspiration">Inspiration</a></nav></header>
              <main id="main-content" class="group-data-[menu=opened]/body:hidden" role="main">
                <div class="shadow-md rounded-lg">
                  <h1>Hôtel de la Paix</h1>
                  <figure><img src="a.jpg"><figcaption><p class="text-ellipsis hidden">bjc</p></figcaption></figure>
                  <dl><dt>About</dt><dd>The 2-star Hotel de La Paix is located in La Rochelle, close to the Musée du Nouveau Monde, a short walk from the Old Port and its towers.</dd></dl>
                  <p class="hidden md:block">Public parking is available nearby, 100 meters from the hotel entrance.</p>
                </div>
              </main>
              <footer>Newsletter</footer>
            </body></html>
        "##;
        let content = extract_content(html);
        assert!(content.contains("Hôtel de la Paix"), "{content}");
        assert!(content.contains("About The 2-star Hotel"), "{content}");
        assert!(content.contains("Public parking"), "{content}");
        assert!(!content.contains("Skip to"), "{content}");
        assert!(!content.contains("bjc"), "{content}");
        assert!(!content.contains("Newsletter"), "{content}");
    }

    /// A short `<main>` beats the whole body, skip links and menus included.
    #[test]
    fn a_short_main_is_preferred_over_the_body() {
        let html = r##"
            <html><body>
              <ul><li><a href="#main">Skip to main content</a></li></ul>
              <div class="menu-panel"><a href="/a">Stay</a><a href="/b">Eat</a></div>
              <main id="main"><div><h1>Athome Spa</h1><p>33, Avenue du Docteur Daniel Planet, La Rochelle</p></div></main>
            </body></html>
        "##;
        let content = extract_content(html);
        assert!(content.contains("Athome Spa"), "{content}");
        assert!(!content.contains("Skip to"), "{content}");
    }

    #[test]
    fn hidden_elements_are_left_out() {
        let html = r#"
            <html><body><article>
              <p>The visible paragraph of the article, long enough to be kept by the extractor.</p>
              <p hidden>A paragraph with the hidden attribute, long enough to be kept otherwise.</p>
              <p aria-hidden="true">A decorative paragraph hidden from screen readers and readers.</p>
              <p style="display: none">A paragraph hidden by its inline style, long enough too.</p>
              <p class="d-none d-print-block">A paragraph shown only when the page is printed out.</p>
              <p class="d-none d-md-block">A paragraph shown from medium screens up, with Bootstrap.</p>
            </article></body></html>
        "#;
        let content = extract_content(html);
        assert!(content.contains("The visible paragraph"), "{content}");
        assert!(content.contains("from medium screens up"), "{content}");
        for hidden in [
            "hidden attribute",
            "decorative",
            "inline style",
            "printed out",
        ] {
            assert!(!content.contains(hidden), "{hidden}: {content}");
        }
    }

    #[test]
    fn test_actual_ad_div_penalized() {
        let html = r#"
            <html>
            <body>
                <article>
                    <p>This is the main article content with enough text to be properly extracted by the readability algorithm in this test case.</p>
                </article>
                <div class="ad-banner">
                    <p>Buy our product now! This amazing deal with lots of text should not appear in extracted content at all.</p>
                </div>
            </body>
            </html>
        "#;
        let content = extract_content(html);
        assert!(content.contains("main article content"));
        assert!(!content.contains("Buy our product"));
    }

    #[test]
    fn test_prefers_larger_semantic_element() {
        // Documents design issue: first semantic match with >200 chars wins,
        // even if a later element has much more content.
        let short_article = "A".repeat(201);
        let long_main = "B".repeat(5000);
        let html = format!(
            r#"
            <html>
            <body>
                <article><p>{}</p></article>
                <main><p>{}</p></main>
            </body>
            </html>
        "#,
            short_article, long_main
        );
        let content = extract_content(&html);
        // Known issue: returns article content (first match) even though main is much larger
        // This documents the first-match behavior
        assert!(
            content.contains(&"A".repeat(50)),
            "Should extract some content"
        );
    }

    #[test]
    fn test_nextjs_rsc_page_returns_empty() {
        let html = r#"
            <html>
            <body>
                <script>(self.__next_f=self.__next_f||[]).push([0])</script>
                <script>self.__next_f.push([1,"$Sreact.fragment"])</script>
            </body>
            </html>
        "#;
        let content = extract_content(html);
        // Script tags are removed, so if there's no other content, result should be empty
        assert!(
            content.is_empty() || !content.contains("__next_f"),
            "RSC payload should not appear in content: {}",
            content
        );
    }

    fn prose(word: &str) -> String {
        format!("{word} opens a paragraph that is long enough to stand on its own. ").repeat(5)
    }

    /// The words of `among` that `html`'s content has.
    fn found(html: &str, among: &[&'static str]) -> Vec<&'static str> {
        let content = extract_content(html);
        let words = among.iter().filter(|word| content.contains(*word));
        words.copied().collect()
    }

    /// Which of several articles is the page is not guessed: the first one
    /// is, and `<main>` when that one has too little text.
    #[test]
    fn the_first_article_is_the_content() {
        let article = |word| format!("<article><p>{}</p></article>", prose(word));
        let words = ["Alpha", "Bravo", "Charlie"];
        let html = format!("<main>{}{}</main>", article("Alpha"), article("Bravo"));
        assert_eq!(found(&html, &words), ["Alpha"]);

        let card = "<article><h3><a href=/c>Charlie</a></h3><p>A short summary of it.</p>\
                    <a href=/c>Read more</a></article>";
        for wrapper in ["class=content-with-sidebar", "hidden id=S:0"] {
            let html = format!(
                "<div {wrapper}>{}</div><section>{card}{card}</section>",
                article("Alpha")
            );
            assert_eq!(found(&html, &words), ["Alpha"], "{wrapper}");
        }

        let html = format!("<main><p>{}</p>{card}</main>", prose("Alpha"));
        assert_eq!(found(&html, &words), ["Alpha", "Charlie"]);
    }

    /// No semantic container: the block with the best score is the content,
    /// however deep, and the first one of equals.
    #[test]
    fn the_best_scored_block_is_the_content() {
        let words = "word ".repeat(120);
        let block = |name: &str| format!("<div id={name} class=story><p>{name} {words}</p></div>");
        let html = format!(
            "<body><p>Outside</p><div><div>{}{}</div></div>",
            block("alpha") + &block("bravo") + &block("charlie"),
            block("delta"),
        );
        // All four are worth more together than one with a good name.
        assert_eq!(
            found(&html, &["alpha", "delta", "Outside"]),
            ["alpha", "delta"]
        );
        let html = format!("<body>{}{}", block("alpha"), block("bravo"));
        let document = crate::dom::parse_html_document(&html);
        let (best, score) = best_scored(&document, &ReadabilityConfig::default());
        assert_eq!(best.and_then(|b| b.value().attr("id")), Some("alpha"));
        assert_eq!(score, 38.0);

        // The text of a template is not shown: it does not make up for links.
        let links = "<a href=/>x</a>".repeat(10);
        let html = format!("<div class=story>{links}<template>{words}</template></div>");
        let document = crate::dom::parse_html_document(&html);
        assert_eq!(best_scored(&document, &ReadabilityConfig::default()).1, 0.0);
    }

    #[test]
    fn nested_lists_are_read_a_bounded_number_of_times() {
        let list = |depth: usize| {
            let open: String = (0..depth).map(|i| format!("<ul><li>i{i}. ")).collect();
            format!("<body>{open}last")
        };
        // An item is read with the ones around it, and on its own.
        assert_eq!(
            extract_content(&list(3)),
            "i0. i1. i2. last\n\ni1. i2. last\n\ni2. last"
        );
        let content = extract_content(&list(100));
        assert_eq!(content.matches("last").count(), MAX_ITEM_NESTING);
        assert!(content.contains("i99. last"));
    }

    fn intro() -> String {
        "The plans are billed per month and can be changed at any time. ".repeat(4)
    }

    #[test]
    fn tables_definitions_and_bare_text_of_the_root_are_content() {
        let html = format!(
            "<main><h1>Pricing</h1><p>{}</p><p>Short.</p>Taxes <em>not</em> included.\
             <table><tr><th>Plan</th><th>Price</th></tr>\
             <tr><td><a href=/s>Starter</a></td><td>42 EUR</td></tr></table>\
             <dl><dt>SLA</dt><dd>99.9%</dd></dl><a href=/f>Full price list</a>\
             <my-note>Custom element</my-note><details><summary>More</summary>Yes</details></main>",
            intro()
        );
        let content = extract_content(&html);
        for text in [
            "\n\nShort.\n\nTaxes not included.\n\nPlan Price\n\nStarter 42 EUR\n\n",
            "\n\nSLA 99.9%\n\nFull price list\n\nCustom element\n\nMore\n\nYes",
        ] {
            assert!(content.contains(text), "{text:?} in {content}");
        }
    }

    #[test]
    fn a_body_without_a_container_keeps_its_tables() {
        let html = format!(
            "<body><a href=#c>Skip to content</a><p>{}</p>\
             <table><tr><td><a href=/a>Home</a> <a href=/b>Shop</a></td>\
             <td>Opening hours</td><td>9 to 5</td></tr></table>",
            intro()
        );
        let content = extract_content(&html);
        assert!(content.ends_with("Opening hours 9 to 5"), "{content}");
        assert!(!content.contains("Skip"), "{content}");
        assert!(!content.contains("Home"), "{content}");
    }

    #[test]
    fn menus_notices_and_code_are_not_read_as_bare_text() {
        let html = format!(
            "<main><p>{}</p><nav>NAV</nav><script>SCRIPT</script><style>STYLE</style>\
             <span class=sidebar>SIDE</span><span hidden>HIDDEN</span>\
             <cookie-banner>COOKIES</cookie-banner><span id=consent>CONSENT</span>\
             <p class=cookie-notice>ACCEPT</p><dialog>DIALOG</dialog>\
             <video>FALLBACK</video><template>TEMPLATE</template>\
             <a href=/a>MENU</a> | <a href=/b>ITEMS</a><div><a href=/c>LINKS</a></div></main>",
            intro()
        );
        assert_eq!(extract_content(&html), intro().trim());
    }

    #[test]
    fn neighbouring_code_elements_stay_apart() {
        let html = format!(
            "<main><p>{}</p><code>foo</code><code>bar</code>\
             <a href=/a><code>baz</code></a><a href=/b><code>qux</code></a>\
             <hr>Run <code>make</code>, then (<code>test</code>)s</main>",
            intro()
        );
        let content = extract_content(&html);
        assert!(
            content.ends_with("\n\nfoo bar baz qux\n\nRun make, then (test)s"),
            "{content}"
        );
    }

    /// Text found beside the blocks does not make a container the content.
    #[test]
    fn bare_text_does_not_change_which_container_is_read() {
        let html = format!(
            "<body><main>Loading, please wait</main><section>{}</section>",
            intro()
        );
        let content = extract_content(&html);
        assert!(content.contains("billed per month"), "{content}");
    }

    #[test]
    fn many_inline_elements_stay_linear() {
        let start = std::time::Instant::now();
        let html = format!(
            "<main><p>{}</p>{}",
            intro(),
            "<i>a</i><a>b</a>".repeat(100_000)
        );
        assert!(extract_content(&html).contains("abab"));
        let html = format!("<main><p>{}</p>{}x", intro(), "<my-a>".repeat(20_000));
        assert!(extract_content(&html).ends_with('x'));
        assert!(start.elapsed() < std::time::Duration::from_secs(20));
    }
}
