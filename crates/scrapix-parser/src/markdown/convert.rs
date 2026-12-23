//! html2md with its output and recursion bounded.
//!
//! html2md's own table handler renders every cell twice, gives a table the
//! rows of the tables nested in it and pads each cell to its column's width:
//! 200 bytes of nested tables became gigabytes of Markdown. The handlers
//! here render each node once. A table without nested tables gives the same
//! Markdown as before, up to a size where its padding would dominate.
//!
//! A table that contains another table is page layout: Markdown has no
//! nested tables, so its cells are rendered as blocks and the tables inside
//! them stay tables.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use html2md::containers::ContainerHandler;
use html2md::{
    parse_html_custom, walk, Handle, NodeData, StructuredPrinter, TagHandler, TagHandlerFactory,
};

use crate::dom::MAX_DOM_DEPTH;
use crate::nesting::bound_nesting;

/// Tables that contain another table, by node address. Filled once per page,
/// from the root, before any table is reached.
type LayoutTables = Rc<RefCell<HashSet<usize>>>;

/// `html2md::parse_html`, safe on any page. The `<` and `>` of the page's own
/// text are stand-ins in the result, for [`restore_angle_brackets`].
pub(super) fn parse_html(html: &str) -> String {
    let layout_tables = LayoutTables::default();
    let mut handlers: HashMap<String, Box<dyn TagHandlerFactory>> = HashMap::new();
    let layout = layout_tables.clone();
    handlers.insert(
        "html".to_string(),
        Box::new(move || RootHandler(layout.clone())),
    );
    handlers.insert(
        "table".to_string(),
        Box::new(move || TableHandler {
            layout_tables: layout_tables.clone(),
            is_layout: false,
        }),
    );
    // Only reached inside a layout table: a data table renders its own cells.
    for cell in ["td", "th"] {
        handlers.insert(cell.to_string(), Box::new(ContainerHandler::default));
    }
    for quote in ["blockquote", "q", "cite"] {
        handlers.insert(quote.to_string(), Box::new(QuoteHandler::default));
    }
    handlers.insert("li".to_string(), Box::new(ListItemHandler::default));
    parse_html_custom(&bound_nesting(html), &handlers)
}

// Stand-ins for the `<` and `>` of the page's own text and attributes, so
// that the Markdown still tells them apart from the tags html2md writes.
// They are noncharacters: Unicode reserves them for internal use.

/// A `<` or a `>` in the text.
const LT: char = '\u{FDD0}';
const GT: char = '\u{FDD1}';
/// The `\` that escapes the next one outside code.
const ESCAPE: char = '\u{FDD2}';
/// A `<` or a `>` in a link's target.
const URL_LT: char = '\u{FDD3}';
const URL_GT: char = '\u{FDD4}';

fn is_stand_in(c: char) -> bool {
    (LT..=URL_GT).contains(&c)
}

/// Put the page's own `<` and `>` back in the Markdown [`parse_html`] gave,
/// once the tags left in it are gone.
pub(super) fn restore_angle_brackets(markdown: Cow<'_, str>) -> Cow<'_, str> {
    if !markdown.contains(is_stand_in) {
        return markdown;
    }
    let mut restored = String::with_capacity(markdown.len());
    for c in markdown.chars() {
        match c {
            LT => restored.push('<'),
            GT => restored.push('>'),
            ESCAPE => restored.push('\\'),
            URL_LT => restored.push_str("%3C"),
            URL_GT => restored.push_str("%3E"),
            _ => restored.push(c),
        }
    }
    Cow::Owned(restored)
}

/// Replace the `<` and `>` of the page's text and attributes with their
/// stand-ins, escaped as html2md does: not in code.
fn hide_angle_brackets(root: &Handle) {
    #[derive(Clone, Copy, Default)]
    struct Around {
        pre: bool,
        code: bool,
        /// html2md writes the element as HTML, its text escaped (`&lt;`).
        serialized: bool,
        /// The text is markup the parser did not read.
        markup: bool,
    }

    let mut stack = vec![(root.clone(), Around::default())];
    while let Some((node, mut around)) = stack.pop() {
        match &node.data {
            NodeData::Text { contents } => {
                let mut contents = contents.borrow_mut();
                let (lt, gt) = if around.markup || (around.serialized && !around.pre) {
                    ("<", ">")
                } else if around.pre || around.code {
                    ("\u{FDD0}", "\u{FDD1}")
                } else {
                    ("\u{FDD2}\u{FDD0}", "\u{FDD2}\u{FDD1}")
                };
                if let Some(text) = replace_angle_brackets(&contents, lt, gt) {
                    *contents = text.into();
                }
            }
            NodeData::Element { name, attrs, .. } => {
                // Written as HTML, their attributes escaped.
                let tag = &*name.local;
                let serialized = !around.pre
                    && (around.serialized
                        || matches!(tag, "sub" | "sup" | "iframe")
                        || (tag == "img"
                            && ["height", "width", "align"]
                                .iter()
                                .any(|a| attribute(&node, a).is_some())));
                let mut attrs = attrs.borrow_mut();
                for attr in attrs.iter_mut().filter(|_| !serialized) {
                    let value = match &*attr.name.local {
                        // html2md percent-decodes it. A `>` alone closes no tag.
                        "href" => {
                            let mut value = attr.value.to_string();
                            for (encoded, c) in
                                [("%3C", "<"), ("%3c", "<"), ("%3E", ">"), ("%3e", ">")]
                            {
                                value = value.replace(encoded, c);
                            }
                            let opens = value.contains('<');
                            replace_angle_brackets(&value, "\u{FDD3}", "\u{FDD4}").filter(|_| opens)
                        }
                        "src" if !attr.value.contains('<') => None,
                        "src" => replace_angle_brackets(&attr.value, "%3C", "%3E"),
                        _ => {
                            let (lt, gt) = ("\u{FDD2}\u{FDD0}", "\u{FDD2}\u{FDD1}");
                            replace_angle_brackets(&attr.value, lt, gt)
                        }
                    };
                    if let Some(value) = value {
                        attr.value = value.into();
                    }
                }
                match tag {
                    "pre" => around.pre = true,
                    "code" => around.code = true,
                    "sub" | "sup" => around.serialized = true,
                    "iframe" | "noembed" | "noframes" | "noscript" | "script" | "style" => {
                        around.markup = true
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        stack.extend(node.children.borrow().iter().map(|c| (c.clone(), around)));
    }
}

/// `text` with its `<` and `>` replaced, `None` when it has none. A
/// stand-in that was already in the page is not one: it is dropped.
fn replace_angle_brackets(text: &str, lt: &str, gt: &str) -> Option<String> {
    if !text.contains(|c| matches!(c, '<' | '>') || is_stand_in(c)) {
        return None;
    }
    let mut replaced = String::with_capacity(text.len() + 16);
    for c in text.chars() {
        match c {
            '<' => replaced.push_str(lt),
            '>' => replaced.push_str(gt),
            c if is_stand_in(c) => replaced.push('\u{FFFD}'),
            c => replaced.push(c),
        }
    }
    Some(replaced)
}

/// How many quotes or lists around a line still prefix it. Each level adds
/// its prefix to every line inside, so without a limit a page of nested
/// quotes multiplies its own size.
const MAX_LINE_PREFIXES: usize = 16;

fn enclosing(printer: &StructuredPrinter, tags: &[&str]) -> usize {
    let chain = printer.parent_chain.iter();
    chain.filter(|tag| tags.contains(&tag.as_str())).count()
}

/// Quotes, prefixed in one pass. html2md's handler inserts each `> ` in
/// place, moving the rest of the text every time.
#[derive(Default)]
struct QuoteHandler {
    start: usize,
    prefixed: bool,
}

impl TagHandler for QuoteHandler {
    fn handle(&mut self, _tag: &Handle, printer: &mut StructuredPrinter) {
        self.start = printer.data.len();
        self.prefixed = enclosing(printer, &["blockquote", "q", "cite"]) < MAX_LINE_PREFIXES;
        printer.insert_newline();
    }

    fn after_handle(&mut self, printer: &mut StructuredPrinter) {
        if self.prefixed {
            let quoted = printer.data.split_off(self.start);
            printer.data.push_str(&quoted.replace('\n', "\n> "));
        }
        printer.insert_newline();
        printer.insert_newline();
    }
}

/// List items, indented in one pass (see [`QuoteHandler`]). An item outside
/// any list is plain text; html2md indented the whole page for it.
#[derive(Default)]
struct ListItemHandler {
    start: usize,
    /// Spaces before the item's lines after the first; `None` outside lists.
    indent: Option<usize>,
}

impl TagHandler for ListItemHandler {
    fn handle(&mut self, _tag: &Handle, printer: &mut StructuredPrinter) {
        const LISTS: [&str; 3] = ["ul", "ol", "menu"];
        let chain = printer.parent_chain.iter().rev();
        let Some(list) = chain
            .map(String::as_str)
            .find(|tag| LISTS.contains(tag))
            .map(str::to_string)
        else {
            return;
        };
        let nested = enclosing(printer, &LISTS) > MAX_LINE_PREFIXES;
        if !printer.data.ends_with('\n') {
            printer.insert_newline();
        }
        let indent = if list == "ol" {
            let before = printer.siblings.get(&printer.parent_chain.len());
            let order = before.map_or(0, Vec::len) + 1;
            printer.append_str(&format!("{order}. "));
            3
        } else {
            printer.append_str("* ");
            if list == "ul" {
                2
            } else {
                4
            }
        };
        self.indent = Some(if nested { 0 } else { indent });
        self.start = printer.data.len();
    }

    fn after_handle(&mut self, printer: &mut StructuredPrinter) {
        let Some(indent) = self.indent else {
            return;
        };
        let item = printer.data.split_off(self.start);
        let item = item.trim_start_matches(['\n', ' ']);
        let newline = format!("\n{}", " ".repeat(indent));
        printer.data.push_str(&item.replace('\n', &newline));
    }
}

/// Prepares the DOM html2md just parsed, before it walks it.
struct RootHandler(LayoutTables);

impl TagHandler for RootHandler {
    fn handle(&mut self, tag: &Handle, _printer: &mut StructuredPrinter) {
        bound_depth(tag);
        hide_angle_brackets(tag);
        *self.0.borrow_mut() = find_layout_tables(tag);
    }

    fn after_handle(&mut self, _printer: &mut StructuredPrinter) {}
}

struct TableHandler {
    layout_tables: LayoutTables,
    is_layout: bool,
}

impl TagHandler for TableHandler {
    fn handle(&mut self, tag: &Handle, printer: &mut StructuredPrinter) {
        self.is_layout = self.layout_tables.borrow().contains(&address(tag));
        if !self.is_layout {
            render_table(tag, printer);
        }
    }

    fn after_handle(&mut self, _printer: &mut StructuredPrinter) {}

    fn skip_descendants(&self) -> bool {
        !self.is_layout
    }
}

/// Write a table that has no table inside it.
fn render_table(table: &Handle, printer: &mut StructuredPrinter) {
    let rows: Vec<Vec<Handle>> = rows_of(table).iter().map(cells_of).collect();
    if rows.is_empty() {
        return;
    }
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let texts: Vec<Vec<String>> = rows
        .iter()
        .map(|cells| cells.iter().map(cell_text).collect())
        .collect();

    let mut widths = vec![3usize; columns];
    for row in &texts {
        for (width, text) in widths.iter_mut().zip(row) {
            *width = (*width).max(text.chars().count());
        }
    }

    // Cells are padded to their column's width and short rows are filled
    // with empty cells, as html2md does, unless that would multiply the
    // table: one very long cell or one very wide row must not be paid for by
    // every other row.
    let content: usize = texts.iter().flatten().map(|text| text.len() + 1).sum();
    let line: usize = widths.iter().map(|width| width + 1).sum();
    let pad = rows.len().saturating_mul(line) <= content.saturating_mul(8).saturating_add(4096);

    let mut markup = String::new();
    for (i, row) in texts.iter().enumerate() {
        markup.push('|');
        for (text, width) in row.iter().zip(&widths) {
            let missing = width - text.chars().count();
            // Unpadded, one space on each side stands for the padding.
            let (left, right) = match missing {
                0 => (0, 0),
                1 => (0, 1),
                _ if pad => (missing / 2, missing - missing / 2),
                _ => (1, 1),
            };
            markup.push_str(&" ".repeat(left));
            markup.push_str(text);
            markup.push_str(&" ".repeat(right));
            markup.push('|');
        }
        if pad {
            for width in &widths[row.len()..] {
                markup.push_str(&" ".repeat(*width));
                markup.push('|');
            }
        }
        markup.push('\n');

        if i == 0 {
            markup.push('|');
            for (column, width) in widths.iter().enumerate() {
                let align = rows[0]
                    .get(column)
                    .and_then(|cell| attribute(cell, "align"));
                let (left, right) = match align.as_deref() {
                    Some("left") => (":", ""),
                    Some("center") => (":", ":"),
                    Some("right") => ("", ":"),
                    _ => ("", ""),
                };
                markup.push_str(left);
                markup.push_str(&"-".repeat(width - left.len() - right.len()));
                markup.push_str(right);
                markup.push('|');
            }
            markup.push('\n');
        }
    }

    printer.insert_newline();
    printer.insert_newline();
    printer.append_str(&markup);
}

/// A cell's Markdown on one line.
fn cell_text(cell: &Handle) -> String {
    let mut printer = StructuredPrinter::default();
    walk(cell, &mut printer, &HashMap::new());

    let mut text = String::with_capacity(printer.data.len());
    let mut blank_lines = 0;
    for line in printer.data.trim_end().split('\n') {
        // A single trailing space is dropped, as is a line of spaces.
        let line = match line.strip_suffix(' ') {
            Some(rest) if !rest.ends_with(char::is_whitespace) => rest,
            _ if line.bytes().all(|b| b == b' ') => "",
            _ => line,
        };
        if line.is_empty() {
            blank_lines += 1;
            continue;
        }
        if !text.is_empty() {
            // At most one blank line between two lines.
            for _ in 0..=blank_lines.min(1) {
                text.push_str("<br/>");
            }
        }
        blank_lines = 0;
        text.push_str(line);
    }
    text
}

/// The rows of a table that has no table inside it, in document order.
fn rows_of(table: &Handle) -> Vec<Handle> {
    let mut rows = Vec::new();
    for_each_descendant(table, |node, _| {
        if is_element(node, "tr") {
            rows.push(node.clone());
        }
    });
    rows
}

fn cells_of(row: &Handle) -> Vec<Handle> {
    row.children
        .borrow()
        .iter()
        .filter(|child| is_element(child, "td") || is_element(child, "th"))
        .cloned()
        .collect()
}

/// The tables under `root` that have a table among their descendants.
fn find_layout_tables(root: &Handle) -> HashSet<usize> {
    let mut layout = HashSet::new();
    // Each node with the closest table around it.
    let mut stack: Vec<(Handle, Option<usize>)> = vec![(root.clone(), None)];
    while let Some((node, mut table)) = stack.pop() {
        if is_element(&node, "table") {
            layout.extend(table);
            table = Some(address(&node));
        }
        stack.extend(node.children.borrow().iter().map(|c| (c.clone(), table)));
    }
    layout
}

/// [`crate::dom::parse_html_document`]'s bound, on html2md's own DOM: what
/// lies deeper than [`MAX_DOM_DEPTH`] moves up, in document order.
fn bound_depth(root: &Handle) {
    let mut too_deep = Vec::new();
    // `root` is the `<html>` element, itself under the document.
    for_each_descendant(root, |node, depth| {
        if depth + 1 == MAX_DOM_DEPTH && has_elements(node) {
            too_deep.push(node.clone());
        }
    });
    for ancestor in too_deep {
        let mut flat = Vec::new();
        let mut stack: Vec<Handle> = ancestor.children.take();
        stack.reverse();
        while let Some(node) = stack.pop() {
            // An element without child elements keeps its content.
            if has_elements(&node) {
                let children = node.children.take();
                stack.extend(children.into_iter().rev());
            }
            node.parent.set(Some(Rc::downgrade(&ancestor)));
            flat.push(node);
        }
        ancestor.children.replace(flat);
    }
}

/// Visit the descendants of `root` in document order, with their depth below
/// it (1 for a child). Iterative: `root` may be nested without limit.
fn for_each_descendant(root: &Handle, mut visit: impl FnMut(&Handle, usize)) {
    let mut stack: Vec<(Handle, usize)> = vec![(root.clone(), 0)];
    while let Some((node, depth)) = stack.pop() {
        if depth > 0 {
            visit(&node, depth);
        }
        let children = node.children.borrow();
        stack.extend(children.iter().rev().map(|c| (c.clone(), depth + 1)));
    }
}

fn address(node: &Handle) -> usize {
    Rc::as_ptr(node) as usize
}

fn is_element(node: &Handle, tag: &str) -> bool {
    matches!(&node.data, NodeData::Element { name, .. } if &*name.local == tag)
}

fn has_elements(node: &Handle) -> bool {
    let children = node.children.borrow();
    children
        .iter()
        .any(|child| matches!(child.data, NodeData::Element { .. }))
}

fn attribute(node: &Handle, attribute: &str) -> Option<String> {
    let NodeData::Element { attrs, .. } = &node.data else {
        return None;
    };
    let attrs = attrs.borrow();
    attrs
        .iter()
        .find(|attr| &*attr.name.local == attribute)
        .map(|attr| attr.value.to_string())
}

#[cfg(test)]
mod tests {
    use super::super::{html_to_markdown, legacy};
    use crate::readability::extract_content;

    /// Run on the workers' blocking-thread stack size, a quarter of it.
    fn on_a_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(f)
            .unwrap()
            .join()
            .expect("must not panic or overflow")
    }

    #[test]
    fn nested_tables_stay_linear() {
        for depth in [5, 50, 2_000] {
            let html = format!("{}word", "<table><tr><td>".repeat(depth));
            let markdown = on_a_small_stack(move || html_to_markdown(&html));
            assert_eq!(markdown.matches("word").count(), 1, "depth {depth}");
            assert!(markdown.len() < 100, "depth {depth}: {}", markdown.len());
        }
    }

    #[test]
    fn a_wide_cell_or_row_does_not_multiply_the_others() {
        let wide_cell = format!(
            "<table><tr><td>{}</td></tr>{}</table>",
            "x".repeat(20_000),
            "<tr><td>y</td></tr>".repeat(2_000)
        );
        let wide_row = format!(
            "<table><tr>{}</tr>{}</table>",
            "<td>x</td>".repeat(5_000),
            "<tr><td>y</td></tr>".repeat(5_000)
        );
        for html in [wide_cell, wide_row] {
            let raw = super::parse_html(&html);
            assert!(
                raw.len() < 3 * html.len(),
                "{} from {}",
                raw.len(),
                html.len()
            );
        }
    }

    #[test]
    fn a_layout_table_keeps_its_blocks_and_inner_tables() {
        let markdown = html_to_markdown(
            "<table><tr><td><h3>Menu</h3></td><td><p>Intro</p>\
             <table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>\
             </td></tr></table>",
        );
        assert_eq!(
            markdown,
            "### Menu ###\n\nIntro\n\n| A | B |\n|---|---|\n| 1 | 2 |"
        );
    }

    /// Tables without nested tables, quotes and lists give what they gave.
    #[test]
    fn ordinary_markup_is_unchanged() {
        let pages = [
            "<table><tr><th>A</th><th>Longer header</th></tr><tr><td>1</td><td>2</td></tr></table>",
            "<table><tr><th align=left>Left</th><th align=center>Center</th>\
             <th align=right>Right</th><th align=x>No</th></tr>\
             <tr><td>a</td><td>bb</td><td>ccc</td><td>dddd</td></tr></table>",
            "<table><tr><td>a</td><td>b</td><td>c</td></tr><tr><td>only</td></tr><tr></tr></table>",
            "<table><caption>Cap</caption></table><p>after</p>",
            "<table><tr></tr></table>",
            "<table><thead><tr><th>é</th></tr></thead><tbody><tr><td>x<br>y</td></tr>\
             <tr><td><p>one</p><p>two</p>  </td></tr></tbody></table>",
            "<table><tr><td><ul><li>a</li><li>b</li></ul></td><td><pre>x\n  y </pre></td></tr></table>",
            "<table><tr><td> <a href=\"/x\">l</a> </td><td><b>b</b> - c</td><td># h</td></tr></table>",
            "<table><tr><td>\n  \n<div> a </div> \n\n\n<div>b  </div></td></tr><tr><td></td></tr></table>",
            "<ul><li><table><tr><td>in a list</td></tr></table></li></ul>",
            "<blockquote>a<br>b<blockquote><p>c</p><p>d</p></blockquote></blockquote><q>e</q>",
            "<ol><li>a<ul><li><p>b</p><pre>x\n y</pre></li><li></li></ul></li><li> c<br>d</li></ol>",
            "<menu><li>m<br>n</li></menu>",
        ];
        for page in pages {
            // The legacy cleanup lost the indentation of list items.
            let lines = |markdown: String| -> Vec<String> {
                markdown.lines().map(|l| l.trim().to_string()).collect()
            };
            assert_eq!(
                lines(html_to_markdown(page)),
                lines(legacy::html_to_markdown(page)),
                "{page}"
            );
        }
    }

    #[test]
    fn code_keeps_its_angle_brackets() {
        let cases = [
            (
                "<pre><code>let v: Vec&lt;String&gt; = f::&lt;T&gt;();</code></pre>",
                "```\nlet v: Vec<String> = f::<T>();\n```",
            ),
            (
                "<pre><code class=\"language-jsx\">return &lt;Card title=\"x\"&gt;\n  \
                 &lt;img src=\"/a.png\" alt=\"A\"/&gt;\n&lt;/Card&gt;;</code></pre>",
                "```jsx\nreturn <Card title=\"x\">\n  <img src=\"/a.png\" alt=\"A\"/>\n</Card>;\n```",
            ),
            (
                "<pre>&lt;div class=\"x\"&gt;<b>hi</b>&lt;/div&gt;</pre>",
                "```\n<div class=\"x\">hi</div>\n```",
            ),
            (
                "<pre><code>if a &lt; b {\n  x();\n}\nif c &gt; d {}</code></pre>",
                "```\nif a < b {\n  x();\n}\nif c > d {}\n```",
            ),
            (
                "<p>Call <code>parse::&lt;u8&gt;()</code> or <code>&lt;br&gt;</code>.</p>",
                "Call `parse::<u8>()` or `<br>`.",
            ),
            (
                "<table><tr><th>Type</th></tr><tr><td><code>Option&lt;T&gt;</code></td></tr></table>",
                "| Type |\n|-----------|\n|`Option<T>`|",
            ),
        ];
        for (html, expected) in cases {
            assert_eq!(html_to_markdown(html), expected, "{html}");
        }
    }

    #[test]
    fn prose_keeps_its_angle_brackets_escaped() {
        let cases = [
            ("<p>Use Vec&lt;T&gt; here.</p>", "Use Vec\\<T\\> here."),
            (
                "<p>1 &lt; 2</p><p>and 4 &gt; 3</p>",
                "1 \\< 2\n\nand 4 \\> 3",
            ),
            (
                "<h2>The &lt;head&gt; tag</h2>",
                "The \\<head\\> tag\n----------",
            ),
            (
                "<p><a href=\"/tags?q=%3Cdiv%3E\">&lt;div&gt;</a></p>",
                "[\\<div\\>](/tags?q=%3Cdiv%3E)",
            ),
            (
                "<p><img src=\"/a.png\" alt=\"a &lt;b&gt; c\"></p>",
                "![a \\<b\\> c](/a.png)",
            ),
        ];
        for (html, expected) in cases {
            assert_eq!(html_to_markdown(html), expected, "{html}");
        }
    }

    /// The tags html2md leaves in the Markdown are still removed.
    #[test]
    fn leftover_tags_are_still_removed() {
        let markdown = html_to_markdown(
            "<details open><summary>More</summary><p>H<sub>2</sub>O and x &lt; y</p></details>\
             <p>one\u{FDD0}two</p>",
        );
        for tag in ["<details", "<summary", "</", "<sub"] {
            assert!(!markdown.contains(tag), "{tag}: {markdown}");
        }
        assert!(markdown.contains("H2O and x \\< y"), "{markdown}");
        assert!(markdown.contains("one\u{FFFD}two"), "{markdown}");
    }

    #[test]
    fn deep_nesting_does_not_overflow_the_stack() {
        for tag in ["span", "div", "b", "ul><li", "blockquote", "section"] {
            let html = format!(
                "<html><body><main>{}The end of a long page.</main>",
                format!("<{tag}>").repeat(10_000)
            );
            let (markdown, content, mini) = on_a_small_stack(move || {
                (
                    html_to_markdown(&html),
                    extract_content(&html),
                    crate::html_to_minihtml(&html),
                )
            });
            for text in [markdown, content, mini] {
                assert!(text.contains("The end of a long page"), "{tag}");
            }
        }
    }
}
