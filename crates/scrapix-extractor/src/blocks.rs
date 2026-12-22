//! Block splitting by headings for HTML documents
//!
//! Splits HTML content into semantic blocks based on heading hierarchy (H1-H6).
//! Useful for creating multiple searchable documents from a single page.

use std::collections::HashSet;
use std::sync::OnceLock;

use scraper::{ElementRef, Html, Node, Selector};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tracing::{debug, instrument};

/// Errors that can occur during block extraction
#[derive(Debug, Error)]
pub enum BlockError {
    #[error("Invalid selector: {0}")]
    InvalidSelector(String),

    #[error("Extraction error: {0}")]
    ExtractionError(String),
}

/// Configuration for block splitting
#[derive(Debug, Clone)]
pub struct BlockConfig {
    /// Minimum heading level to split on (1-6, default: 2)
    pub min_level: u8,

    /// Maximum heading level to split on (1-6, default: 6)
    pub max_level: u8,

    /// CSS selector for the content container (default: article, main, .content, body)
    pub content_selector: Option<String>,

    /// Minimum content length for a block (default: 50)
    pub min_content_length: usize,

    /// Include parent heading hierarchy in blocks
    pub include_hierarchy: bool,

    /// Extract anchor/id from headings
    pub extract_anchors: bool,

    /// Maximum blocks to extract (0 = unlimited)
    pub max_blocks: usize,
}

impl Default for BlockConfig {
    fn default() -> Self {
        Self {
            min_level: 2,
            max_level: 6,
            content_selector: None,
            min_content_length: 50,
            include_hierarchy: true,
            extract_anchors: true,
            max_blocks: 0,
        }
    }
}

/// A single content block extracted from the document
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ContentBlock {
    /// Block index (0-based)
    pub index: u32,

    /// Block content (text)
    pub content: String,

    /// Block content as Markdown (if available)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,

    /// Heading hierarchy (h1 -> h6)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub h1: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub h2: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub h3: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub h4: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub h5: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub h6: Option<String>,

    /// Anchor/fragment ID for this block
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,

    /// Heading text that starts this block
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heading: Option<String>,

    /// Heading level (1-6)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heading_level: Option<u8>,
}

impl ContentBlock {
    /// Create a new empty block
    pub fn new(index: u32) -> Self {
        Self {
            index,
            content: String::new(),
            markdown: None,
            h1: None,
            h2: None,
            h3: None,
            h4: None,
            h5: None,
            h6: None,
            anchor: None,
            heading: None,
            heading_level: None,
        }
    }

    /// Set the heading for a specific level
    pub fn set_heading(&mut self, level: u8, text: String) {
        match level {
            1 => self.h1 = Some(text),
            2 => self.h2 = Some(text),
            3 => self.h3 = Some(text),
            4 => self.h4 = Some(text),
            5 => self.h5 = Some(text),
            6 => self.h6 = Some(text),
            _ => {}
        }
    }

    /// Copy heading hierarchy from another block
    pub fn copy_hierarchy_from(&mut self, other: &ContentBlock, up_to_level: u8) {
        if up_to_level >= 1 {
            self.h1 = other.h1.clone();
        }
        if up_to_level >= 2 {
            self.h2 = other.h2.clone();
        }
        if up_to_level >= 3 {
            self.h3 = other.h3.clone();
        }
        if up_to_level >= 4 {
            self.h4 = other.h4.clone();
        }
        if up_to_level >= 5 {
            self.h5 = other.h5.clone();
        }
        if up_to_level >= 6 {
            self.h6 = other.h6.clone();
        }
    }

    /// Clear headings below a certain level
    pub fn clear_below_level(&mut self, level: u8) {
        if level < 2 {
            self.h2 = None;
        }
        if level < 3 {
            self.h3 = None;
        }
        if level < 4 {
            self.h4 = None;
        }
        if level < 5 {
            self.h5 = None;
        }
        if level < 6 {
            self.h6 = None;
        }
    }

    /// Check if block has meaningful content
    pub fn has_content(&self, min_length: usize) -> bool {
        self.content.trim().len() >= min_length
    }
}

/// Result of block extraction
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtractedBlocks {
    /// Extracted content blocks
    pub blocks: Vec<ContentBlock>,

    /// Total number of blocks
    pub count: usize,

    /// Whether blocks were truncated due to max_blocks
    pub truncated: bool,
}

/// Longest heading kept, in characters: headings are copied to every block
/// below them. The text of a longer one is also in the content of its block.
const MAX_HEADING_CHARS: usize = 1_000;

/// Bytes of parent headings copied to a page's blocks. The blocks over it
/// only have their own heading: a page of a few megabytes could otherwise
/// take gigabytes.
const MAX_HIERARCHY_BYTES: usize = 32 * 1024 * 1024;

/// The blocks of a page being collected, within the limits of the
/// configuration.
#[derive(Default)]
struct Collected {
    blocks: Vec<ContentBlock>,
    hierarchy_bytes: usize,
}

impl Collected {
    /// Add `block`, unless it is too short or there are enough.
    fn add(&mut self, mut block: ContentBlock, config: &BlockConfig) {
        let full = config.max_blocks > 0 && self.blocks.len() >= config.max_blocks;
        if full || !block.has_content(config.min_content_length) {
            return;
        }
        let own = block.heading_level.map_or(0, usize::from);
        let ContentBlock {
            h1,
            h2,
            h3,
            h4,
            h5,
            h6,
            ..
        } = &mut block;
        let mut levels = [h1, h2, h3, h4, h5, h6];
        let bytes = levels.iter().filter_map(|h| h.as_ref());
        let bytes: usize = bytes.map(String::len).sum();
        if self.hierarchy_bytes + bytes > MAX_HIERARCHY_BYTES {
            for (i, heading) in levels.iter_mut().enumerate() {
                if i + 1 != own {
                    **heading = None;
                }
            }
        } else {
            self.hierarchy_bytes += bytes;
        }
        block.index = self.blocks.len() as u32;
        self.blocks.push(block);
    }
}

/// Block splitter for HTML documents
pub struct BlockSplitter {
    config: BlockConfig,
    content_selectors: Vec<Selector>,
}

impl Default for BlockSplitter {
    fn default() -> Self {
        Self::new(BlockConfig::default())
    }
}

impl BlockSplitter {
    /// Create a new block splitter with configuration
    pub fn new(config: BlockConfig) -> Self {
        // Build content selectors
        let content_selector_strs = if let Some(ref selector) = config.content_selector {
            vec![selector.clone()]
        } else {
            vec![
                "article".to_string(),
                "main".to_string(),
                "[role=\"main\"]".to_string(),
                ".content".to_string(),
                ".article-content".to_string(),
                ".post-content".to_string(),
                ".entry-content".to_string(),
                "#content".to_string(),
                "body".to_string(),
            ]
        };

        let content_selectors: Vec<Selector> = content_selector_strs
            .iter()
            .filter_map(|s| Selector::parse(s).ok())
            .collect();

        Self {
            config,
            content_selectors,
        }
    }

    /// Create splitter with default config
    pub fn with_defaults() -> Self {
        Self::default()
    }

    /// Create splitter that splits on H2 headings only
    pub fn split_on_h2() -> Self {
        Self::new(BlockConfig {
            min_level: 2,
            max_level: 2,
            ..Default::default()
        })
    }

    /// Create splitter that splits on all headings (H1-H6)
    pub fn split_on_all() -> Self {
        Self::new(BlockConfig {
            min_level: 1,
            max_level: 6,
            ..Default::default()
        })
    }

    /// Split HTML into content blocks
    #[instrument(skip(self, html), level = "debug")]
    pub fn split(&self, html: &str) -> Result<ExtractedBlocks, BlockError> {
        let document = scrapix_parser::parse_html_document(html);
        self.split_from_dom(&document)
    }

    /// Split a pre-parsed DOM into content blocks, avoiding redundant parsing
    pub fn split_from_dom(&self, document: &Html) -> Result<ExtractedBlocks, BlockError> {
        let mut result = ExtractedBlocks::default();

        // Find content container
        let content_root = self.find_content_root(document);

        // Pre-scan for H1 outside the content root (e.g. inside <header> which is skipped
        // during traversal). This seeds the hierarchy so all blocks inherit the page H1.
        let initial_h1 = if self.config.include_hierarchy {
            self.find_document_h1(document, content_root.as_ref())
        } else {
            None
        };

        // Extract blocks
        let root = content_root.or_else(|| document.select(body_selector()).next());
        if let Some(root) = root {
            result.blocks = self.extract_blocks_from_element(&root, initial_h1);
        }
        result.count = result.blocks.len();
        result.truncated = self.config.max_blocks > 0 && result.count >= self.config.max_blocks;

        debug!(
            block_count = result.count,
            truncated = result.truncated,
            "Split document into blocks"
        );

        Ok(result)
    }

    /// Find the main content container
    fn find_content_root<'a>(&self, document: &'a Html) -> Option<ElementRef<'a>> {
        for selector in &self.content_selectors {
            if let Some(element) = document.select(selector).next() {
                // Skip body if we have a more specific match
                if element.value().name() != "body" {
                    return Some(element);
                }
            }
        }
        // Fall back to body
        let body_selector = self.content_selectors.last()?;
        document.select(body_selector).next()
    }

    /// Find the page H1 anywhere in the document, used to seed hierarchy before traversal.
    /// H1 is often inside a `<header>` element that gets skipped during content traversal,
    /// so we scan the full document for it independently.
    fn find_document_h1(
        &self,
        document: &Html,
        content_root: Option<&ElementRef>,
    ) -> Option<String> {
        // The H1s inside the content root are found during traversal.
        let mut skipped = HashSet::new();
        if let Some(root) = content_root {
            skipped.insert(root.id());
            skipped.extend(root.select(h1_selector()).map(|h1| h1.id()));
        }
        for h1 in document.select(h1_selector()) {
            if skipped.contains(&h1.id()) {
                continue;
            }
            let (text, _) = heading_text(&h1);
            if !text.is_empty() {
                return Some(text);
            }
            // Those inside it are empty too.
            skipped.extend(h1.select(h1_selector()).map(|h1| h1.id()));
        }
        None
    }

    /// Extract blocks from a specific element
    fn extract_blocks_from_element(
        &self,
        element: &ElementRef,
        initial_h1: Option<String>,
    ) -> Vec<ContentBlock> {
        let mut found = Collected::default();
        let mut current_block = ContentBlock::new(0);
        let mut heading_hierarchy = HeadingHierarchy::new();

        // Seed hierarchy with H1 found outside the content root (e.g. in <header>)
        if let Some(h1) = initial_h1 {
            heading_hierarchy.set(1, h1.clone());
            current_block.h1 = Some(h1);
        }

        self.traverse_element(
            element,
            &mut found,
            &mut current_block,
            &mut heading_hierarchy,
        );

        // Don't forget the last block
        found.add(current_block, &self.config);
        found.blocks
    }

    /// Traverse an element and extract blocks
    fn traverse_element(
        &self,
        element: &ElementRef,
        found: &mut Collected,
        current_block: &mut ContentBlock,
        hierarchy: &mut HeadingHierarchy,
    ) {
        for child in element.children() {
            match child.value() {
                Node::Element(el) => {
                    let tag_name = el.name();

                    // Check if this is any heading (H1-H6)
                    if let Some(level) = self.get_heading_level(tag_name) {
                        let child_ref = ElementRef::wrap(child).unwrap();
                        let (heading_text, cut) = heading_text(&child_ref);

                        // Always track headings in hierarchy for context
                        if self.config.include_hierarchy {
                            hierarchy.set(level, heading_text.clone());

                            // Update current block's hierarchy if it doesn't have this level yet
                            if current_block.h1.is_none() && level == 1 {
                                current_block.h1 = Some(heading_text.clone());
                            }
                        }

                        // Only split on headings within configured range
                        if level >= self.config.min_level && level <= self.config.max_level {
                            let anchor = if self.config.extract_anchors {
                                el.attr("id").map(|s| s.to_string())
                            } else {
                                None
                            };

                            // Save the current block, and start a new one
                            let ended = std::mem::replace(current_block, ContentBlock::new(0));
                            found.add(ended, &self.config);
                            current_block.heading = Some(heading_text.clone());
                            current_block.heading_level = Some(level);
                            current_block.anchor = anchor;

                            // Copy hierarchy
                            if self.config.include_hierarchy {
                                current_block.h1 = hierarchy.h1.clone();
                                current_block.h2 = hierarchy.h2.clone();
                                current_block.h3 = hierarchy.h3.clone();
                                current_block.h4 = hierarchy.h4.clone();
                                current_block.h5 = hierarchy.h5.clone();
                                current_block.h6 = hierarchy.h6.clone();
                            }

                            // The text of a heading that was cut is content.
                            if !cut {
                                continue;
                            }
                        }
                    }

                    // Skip script, style, nav, footer, etc.
                    if self.should_skip_element(tag_name) {
                        continue;
                    }

                    // Recursively process children
                    if let Some(child_ref) = ElementRef::wrap(child) {
                        self.traverse_element(&child_ref, found, current_block, hierarchy);
                    }
                }
                Node::Text(text) => {
                    let text_content = text.trim();
                    if !text_content.is_empty() {
                        if !current_block.content.is_empty() {
                            current_block.content.push(' ');
                        }
                        current_block.content.push_str(text_content);
                    }
                }
                _ => {}
            }
        }
    }

    /// Get heading level from tag name (returns None if not a heading)
    fn get_heading_level(&self, tag_name: &str) -> Option<u8> {
        match tag_name {
            "h1" => Some(1),
            "h2" => Some(2),
            "h3" => Some(3),
            "h4" => Some(4),
            "h5" => Some(5),
            "h6" => Some(6),
            _ => None,
        }
    }

    /// Check if element should be skipped
    fn should_skip_element(&self, tag_name: &str) -> bool {
        matches!(
            tag_name,
            "script"
                | "style"
                | "nav"
                | "footer"
                | "header"
                | "aside"
                | "noscript"
                | "iframe"
                | "svg"
                | "canvas"
                | "form"
                | "button"
                | "input"
                | "select"
                | "textarea"
        )
    }
}

fn body_selector() -> &'static Selector {
    static BODY_SELECTOR: OnceLock<Selector> = OnceLock::new();
    BODY_SELECTOR.get_or_init(|| Selector::parse("body").expect("valid body selector"))
}

fn h1_selector() -> &'static Selector {
    static H1_SELECTOR: OnceLock<Selector> = OnceLock::new();
    H1_SELECTOR.get_or_init(|| Selector::parse("h1").expect("valid h1 selector"))
}

/// Helper to track heading hierarchy
struct HeadingHierarchy {
    h1: Option<String>,
    h2: Option<String>,
    h3: Option<String>,
    h4: Option<String>,
    h5: Option<String>,
    h6: Option<String>,
}

impl HeadingHierarchy {
    fn new() -> Self {
        Self {
            h1: None,
            h2: None,
            h3: None,
            h4: None,
            h5: None,
            h6: None,
        }
    }

    fn set(&mut self, level: u8, text: String) {
        match level {
            1 => {
                self.h1 = Some(text);
                self.h2 = None;
                self.h3 = None;
                self.h4 = None;
                self.h5 = None;
                self.h6 = None;
            }
            2 => {
                self.h2 = Some(text);
                self.h3 = None;
                self.h4 = None;
                self.h5 = None;
                self.h6 = None;
            }
            3 => {
                self.h3 = Some(text);
                self.h4 = None;
                self.h5 = None;
                self.h6 = None;
            }
            4 => {
                self.h4 = Some(text);
                self.h5 = None;
                self.h6 = None;
            }
            5 => {
                self.h5 = Some(text);
                self.h6 = None;
            }
            6 => {
                self.h6 = Some(text);
            }
            _ => {}
        }
    }
}

/// Heading text without invisible characters (zero-width space/joiners,
/// word joiner, BOM; docs sites put them in anchor links), with whitespace
/// runs collapsed, and whether it was cut to [`MAX_HEADING_CHARS`].
fn heading_text(heading: &ElementRef) -> (String, bool) {
    let mut text = String::new();
    let mut length = 0;
    let mut space = false;
    // A node counts as a character.
    let read = heading.descendants().flat_map(|node| {
        let text = node.value().as_text().map_or("", |text| text);
        std::iter::once('\u{200B}').chain(text.chars())
    });
    for (read, c) in read.enumerate() {
        // Headings in one another all start with the same blanks and nodes.
        if read > 100 * MAX_HEADING_CHARS {
            return (text, true);
        }
        if matches!(c, '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}') {
            continue;
        }
        if c.is_whitespace() {
            space = length > 0;
            continue;
        }
        if length + usize::from(space) >= MAX_HEADING_CHARS {
            return (text, true);
        }
        if space {
            text.push(' ');
            length += 1;
            space = false;
        }
        text.push(c);
        length += 1;
    }
    (text, false)
}

#[cfg(test)]
mod tests {
    /// One stack frame per level used to abort the process.
    #[test]
    fn deep_nesting_does_not_overflow_the_stack() {
        let html = format!(
            "<main><h2>Title</h2>{}The end of a long page, which must still be in the block once flattened.</main>",
            "<span>".repeat(10_000)
        );
        let blocks = std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || BlockSplitter::with_defaults().split(&html).unwrap())
            .unwrap()
            .join()
            .expect("must not panic or overflow");
        assert!(blocks.blocks[0].content.contains("The end of a long page"));
    }

    fn prose(word: &str) -> String {
        format!("{word} opens a paragraph that is long enough to stand on its own. ").repeat(5)
    }

    fn contents(html: &str) -> Vec<String> {
        let blocks = BlockSplitter::with_defaults().split(html).unwrap().blocks;
        blocks.into_iter().map(|block| block.content).collect()
    }

    /// Which of several articles is the page is not guessed: the first one
    /// is, however short.
    #[test]
    fn the_first_article_gives_the_blocks() {
        let article = |word| format!("<article><h2>{word}</h2><p>{}</p></article>", prose(word));
        let card = "<article><h3><a href=/z>Zulu story</a></h3><p>A short summary of another page \
                    on this site.</p><a href=/z>Read more</a></article>";
        for wrapper in ["class=content-with-sidebar", "hidden id=S:0"] {
            let html = format!("<div {wrapper}>{}</div>{card}{card}", article("Alpha"));
            let contents = contents(&html);
            assert_eq!(contents.len(), 1, "{wrapper}");
            assert!(contents[0].contains("Alpha"));
        }
        let html = format!("<main>{card}{}</main>", article("Alpha"));
        let contents = contents(&html);
        assert_eq!(contents.len(), 1);
        assert!(contents[0].contains("short summary"));
    }

    /// Thousands of H1s in the article: the search for the one outside read
    /// the whole article for each of them.
    #[test]
    fn the_outer_h1_is_found_in_one_pass() {
        let html = format!(
            "<main><article>{}{}</article></main>",
            "<div>".repeat(200),
            "<h1>x</h1>".repeat(50_000),
        );
        let document = scrapix_parser::parse_html_document(&html);
        let start = std::time::Instant::now();
        BlockSplitter::with_defaults()
            .split_from_dom(&document)
            .unwrap();
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
    }

    #[test]
    fn the_outer_h1_is_the_first_with_text_outside_the_article() {
        let article = format!(
            "<article><h1>In</h1><h2>Part</h2><p>{}</p></article>",
            prose("Alpha")
        );
        let first_h1 = |html: &str| {
            let document = scrapix_parser::parse_html_document(html);
            let splitter = BlockSplitter::with_defaults();
            let root = splitter.find_content_root(&document);
            splitter.find_document_h1(&document, root.as_ref())
        };
        let html = format!("<main>{article}<h1> </h1><div><h1>Page</h1></div><h1>Last</h1></main>");
        assert_eq!(first_h1(&html).as_deref(), Some("Page"));
        assert_eq!(first_h1(&article), None);

        // Copied to every block, so bounded.
        let html = format!(
            "<h1>{}</h1><article><p>{}",
            "é".repeat(5_000),
            prose("Alpha")
        );
        let blocks = BlockSplitter::with_defaults().split(&html).unwrap().blocks;
        assert_eq!(blocks[0].h1.as_ref().unwrap().chars().count(), 1_000);
    }

    /// Headings are copied to every block below them, so a small page could
    /// take gigabytes.
    #[test]
    fn the_headings_copied_to_blocks_are_bounded() {
        let size = |blocks: &[ContentBlock]| -> usize {
            let headings = |b: &ContentBlock| {
                let levels = [&b.h1, &b.h2, &b.h3, &b.h4, &b.h5, &b.h6, &b.heading];
                levels.into_iter().flatten().map(String::len).sum::<usize>()
            };
            blocks.iter().map(headings).sum()
        };
        let long = "é".repeat(5_000);
        let text = "Some text that is long enough to make a block of its own.";
        let parents: String = (1..6).map(|i| format!("<h{i}>{long}</h{i}>")).collect();
        let html = format!(
            "<main>{parents}{}</main>",
            format!("<h6>Own</h6><p>{text}</p>").repeat(5_000)
        );
        let blocks = BlockSplitter::with_defaults().split(&html).unwrap().blocks;
        // The headings that were cut have their text in blocks of their own.
        assert_eq!(blocks.len(), 5_005);
        assert!(size(&blocks) < 40 * 1024 * 1024, "{}", size(&blocks));
        let own = |b: &ContentBlock| (b.h6.as_deref() == Some("Own"), b.content == text);
        assert!(blocks[5..].iter().all(|b| own(b) == (true, true)));
        assert_eq!(blocks[5].h2.as_ref().unwrap().chars().count(), 1_000);
        assert_eq!(blocks[5_004].h2, None);

        // Blocks that are not kept are not held either.
        let config = BlockConfig {
            max_blocks: 10,
            ..Default::default()
        };
        let found = BlockSplitter::new(config).split(&html).unwrap();
        assert_eq!((found.count, found.truncated), (10, true));
    }

    #[test]
    fn the_text_of_a_heading_that_is_cut_is_not_lost() {
        let html = format!(
            "<main><h2 id=a>{}<b>Alpha</b></h2><p>Bravo</p></main>",
            "word ".repeat(1_000)
        );
        let blocks = BlockSplitter::with_defaults().split(&html).unwrap().blocks;
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].h2.as_ref().unwrap().chars().count(), 999);
        assert_eq!(blocks[0].anchor.as_deref(), Some("a"));
        assert!(blocks[0].content.ends_with("Alpha Bravo"));
    }

    #[test]
    fn headings_drop_invisible_characters() {
        let html = "<html><body><main><h1>Guide</h1><p>Intro paragraph long enough.</p>\
            <h2 id=\"how\"><a href=\"#how\">\u{200B}</a>How\u{2060} it\u{FEFF} works</h2>\
            <p>Details paragraph long enough to keep.</p></main></body></html>";
        let result = BlockSplitter::new(BlockConfig {
            min_content_length: 0,
            ..Default::default()
        })
        .split(html)
        .unwrap();
        let block = result
            .blocks
            .iter()
            .find(|b| b.anchor.as_deref() == Some("how"))
            .expect("the h2 block");
        assert_eq!(block.heading.as_deref(), Some("How it works"));
        assert_eq!(block.h2.as_deref(), Some("How it works"));
        let clean = |text: &str| {
            let html = Html::parse_fragment(&format!("<h2>{text}</h2>"));
            heading_text(&html.root_element())
        };
        assert_eq!(clean("\u{200C}\u{200D} a  b\n"), ("a b".into(), false));
        // No space inside a word.
        assert_eq!(clean("Set\u{200B}up"), ("Setup".into(), false));
    }

    use super::*;

    #[test]
    fn test_split_basic() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <article>
                    <h1>Main Title</h1>
                    <p>Introduction paragraph with enough content to pass the minimum length check.</p>

                    <h2>Section 1</h2>
                    <p>Content for section 1 with sufficient text to be considered a valid block.</p>

                    <h2>Section 2</h2>
                    <p>Content for section 2 also with enough meaningful content here.</p>
                </article>
            </body>
            </html>
        "#;

        let splitter = BlockSplitter::with_defaults();
        let result = splitter.split(html).unwrap();

        assert_eq!(result.count, 3);
        assert_eq!(result.blocks[0].h1, Some("Main Title".to_string()));
        assert_eq!(result.blocks[1].heading, Some("Section 1".to_string()));
        assert_eq!(result.blocks[2].heading, Some("Section 2".to_string()));
    }

    #[test]
    fn test_split_with_hierarchy() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <h1>Document Title</h1>
                <p>Some intro content that is long enough to pass validation checks.</p>

                <h2>Chapter 1</h2>
                <p>Chapter content with sufficient length to be included in results.</p>

                <h3>Section 1.1</h3>
                <p>Section content that also meets the minimum length requirement.</p>

                <h2>Chapter 2</h2>
                <p>Another chapter with its own content that passes length checks.</p>
            </body>
            </html>
        "#;

        let splitter = BlockSplitter::new(BlockConfig {
            min_level: 1,
            max_level: 6,
            min_content_length: 20,
            ..Default::default()
        });
        let result = splitter.split(html).unwrap();

        // Find Section 1.1 block
        let section_block = result
            .blocks
            .iter()
            .find(|b| b.heading == Some("Section 1.1".to_string()));

        assert!(section_block.is_some());
        let section = section_block.unwrap();

        // Should have parent hierarchy
        assert_eq!(section.h1, Some("Document Title".to_string()));
        assert_eq!(section.h2, Some("Chapter 1".to_string()));
        assert_eq!(section.h3, Some("Section 1.1".to_string()));
    }

    #[test]
    fn test_split_with_anchors() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <h2 id="getting-started">Getting Started</h2>
                <p>This section explains how to get started with the framework properly.</p>

                <h2 id="installation">Installation</h2>
                <p>Here we cover the installation process in detail for all platforms.</p>
            </body>
            </html>
        "#;

        let splitter = BlockSplitter::with_defaults();
        let result = splitter.split(html).unwrap();

        assert_eq!(result.count, 2);
        assert_eq!(result.blocks[0].anchor, Some("getting-started".to_string()));
        assert_eq!(result.blocks[1].anchor, Some("installation".to_string()));
    }

    #[test]
    fn test_split_min_content_filter() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <h2>Section with Content</h2>
                <p>This section has substantial content that exceeds the minimum length requirement for blocks.</p>

                <h2>Empty Section</h2>
                <p>Short</p>

                <h2>Another Section with Content</h2>
                <p>This section also has meaningful content that should be included in the results.</p>
            </body>
            </html>
        "#;

        let splitter = BlockSplitter::new(BlockConfig {
            min_content_length: 30,
            ..Default::default()
        });
        let result = splitter.split(html).unwrap();

        // Empty section should be filtered out
        assert_eq!(result.count, 2);
    }

    #[test]
    fn test_split_max_blocks() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <h2>Section 1</h2>
                <p>Content for section one with enough text to pass validation.</p>

                <h2>Section 2</h2>
                <p>Content for section two with enough text to pass validation.</p>

                <h2>Section 3</h2>
                <p>Content for section three with enough text to pass validation.</p>

                <h2>Section 4</h2>
                <p>Content for section four with enough text to pass validation.</p>
            </body>
            </html>
        "#;

        let splitter = BlockSplitter::new(BlockConfig {
            max_blocks: 2,
            min_content_length: 10,
            ..Default::default()
        });
        let result = splitter.split(html).unwrap();

        assert_eq!(result.count, 2);
        assert!(result.truncated);
    }

    #[test]
    fn test_split_on_h2_only() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <h1>Title</h1>
                <p>Some content that should be captured for the first block here.</p>

                <h2>Section</h2>
                <p>Section content that should be in its own separate block.</p>

                <h3>Subsection</h3>
                <p>Subsection content that should be included with the section above.</p>
            </body>
            </html>
        "#;

        let splitter = BlockSplitter::split_on_h2();
        let result = splitter.split(html).unwrap();

        // Should only split on H2, so H3 content should be part of H2 block
        assert_eq!(result.count, 2);

        // Second block should contain both H2 and H3 content
        let section_block = &result.blocks[1];
        assert!(section_block.content.contains("Subsection content"));
    }

    #[test]
    fn test_skips_nav_footer() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <nav>
                    <h2>Navigation</h2>
                    <p>Nav content that should be skipped entirely from extraction.</p>
                </nav>

                <main>
                    <h2>Main Content</h2>
                    <p>This is the main content that should be extracted properly.</p>
                </main>

                <footer>
                    <h2>Footer</h2>
                    <p>Footer content that should also be skipped from extraction.</p>
                </footer>
            </body>
            </html>
        "#;

        let splitter = BlockSplitter::with_defaults();
        let result = splitter.split(html).unwrap();

        // Should only have main content
        assert_eq!(result.count, 1);
        assert_eq!(result.blocks[0].heading, Some("Main Content".to_string()));
    }

    #[test]
    fn test_no_headings_single_block() {
        // Content without headings gets collected into a single trailing block
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <article><p>Content without any headings at all, just plain text in a paragraph.</p></article>
            </body>
            </html>
        "#;

        let splitter = BlockSplitter::with_defaults();
        let result = splitter.split(html).unwrap();

        // All content goes into one block with no heading metadata
        assert_eq!(result.count, 1);
        assert!(result.blocks[0].heading.is_none());
        assert!(result.blocks[0].heading_level.is_none());
        assert!(result.blocks[0].content.contains("Content without"));
    }

    #[test]
    fn test_heading_hierarchy_gap() {
        // H1 directly to H4 — h2/h3 should be None in the block
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <h1>Title</h1>
                <p>Some intro content that should be long enough to pass the minimum check.</p>
                <h4>Deep Section</h4>
                <p>Content under the deep section heading, needs to be long enough too.</p>
            </body>
            </html>
        "#;

        let splitter = BlockSplitter::new(BlockConfig {
            min_level: 1,
            max_level: 6,
            min_content_length: 20,
            ..Default::default()
        });
        let result = splitter.split(html).unwrap();

        let deep_block = result
            .blocks
            .iter()
            .find(|b| b.heading == Some("Deep Section".to_string()));

        assert!(deep_block.is_some(), "Should find the deep section block");
        let block = deep_block.unwrap();
        assert_eq!(block.h1, Some("Title".to_string()));
        assert_eq!(block.h2, None, "H2 should be None (gap in hierarchy)");
        assert_eq!(block.h3, None, "H3 should be None (gap in hierarchy)");
        assert_eq!(block.h4, Some("Deep Section".to_string()));
    }

    #[test]
    fn test_empty_document() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
            </body>
            </html>
        "#;

        let splitter = BlockSplitter::with_defaults();
        let result = splitter.split(html).unwrap();

        assert_eq!(result.count, 0);
        assert!(!result.truncated);
    }

    #[test]
    fn test_h1_inside_header_is_propagated() {
        // Mintlify/common pattern: H1 is inside <header> which gets skipped during traversal.
        // The fix pre-scans the document so all blocks inherit the page H1.
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <header>
                    <h1 id="page-title">Java quick start</h1>
                </header>
                <main>
                    <p>This guide walks you through setting up the SDK with your Java project.</p>
                    <h2 id="prerequisites">Prerequisites</h2>
                    <p>Before you begin you will need a running Meilisearch instance.</p>
                    <h2 id="installation">Installation</h2>
                    <p>Add the following dependency to your project build file.</p>
                </main>
            </body>
            </html>
        "#;

        let splitter = BlockSplitter::with_defaults();
        let result = splitter.split(html).unwrap();

        assert_eq!(result.count, 3);

        // Block 0: intro paragraph before first H2 — should inherit H1
        assert_eq!(result.blocks[0].h1, Some("Java quick start".to_string()));
        assert_eq!(result.blocks[0].h2, None);

        // Block 1: Prerequisites — should have H1 and H2
        assert_eq!(result.blocks[1].h1, Some("Java quick start".to_string()));
        assert_eq!(result.blocks[1].h2, Some("Prerequisites".to_string()));
        assert_eq!(result.blocks[1].anchor, Some("prerequisites".to_string()));

        // Block 2: Installation — should have H1 and H2
        assert_eq!(result.blocks[2].h1, Some("Java quick start".to_string()));
        assert_eq!(result.blocks[2].h2, Some("Installation".to_string()));
        assert_eq!(result.blocks[2].anchor, Some("installation".to_string()));
    }
}
