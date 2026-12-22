//! Parsing a page into a DOM whose nesting is bounded.
//!
//! html5ever keeps whatever nesting a page has, and the code that reads the
//! DOM (readability, MiniHTML, block splitting, html2md) is recursive: one
//! stack frame or more per level. A 60 KB page of unclosed `<span>` used to
//! overflow the stack, which aborts the whole process and not only the page.
//! Every DOM that reaches a recursive reader must come from
//! [`parse_html_document`].

use std::collections::HashSet;

use scraper::Html;

/// Deepest element kept in place. Browsers stop at 512; real pages stay far
/// below 100. What a page nests deeper is not dropped: it is moved up, in
/// document order, under its ancestor at this depth.
pub const MAX_DOM_DEPTH: usize = 256;

/// Parse a page, with its nesting bounded to [`MAX_DOM_DEPTH`].
///
/// The source is bounded first ([`crate::nesting`]): parsing itself costs
/// the number of tags times their nesting.
pub fn parse_html_document(html: &str) -> Html {
    let mut document = Html::parse_document(&crate::nesting::bound_nesting(html));
    bound_depth(&mut document);
    document
}

/// Flatten what lies deeper than [`MAX_DOM_DEPTH`]. Iterative, and linear in
/// the size of the document.
fn bound_depth(document: &mut Html) {
    use ego_tree::iter::Edge;

    // Elements at the maximum depth that have elements of their own.
    let mut too_deep = Vec::new();
    let mut depth = 0usize;
    for edge in document.tree.root().traverse() {
        match edge {
            Edge::Open(node) => {
                if depth == MAX_DOM_DEPTH && node.children().any(|c| c.value().is_element()) {
                    too_deep.push(node.id());
                }
                depth += 1;
            }
            Edge::Close(_) => depth -= 1,
        }
    }

    for root in too_deep {
        let Some(root_ref) = document.tree.get(root) else {
            continue;
        };
        // Descendants in document order. The content of an element without
        // child elements stays in it: a script's text must not become text
        // of the page.
        let with_elements: HashSet<_> = root_ref
            .descendants()
            .skip(1)
            .filter(|node| node.value().is_element())
            .filter_map(|node| node.parent().map(|parent| parent.id()))
            .collect();
        let moved: Vec<_> = root_ref
            .descendants()
            .skip(1)
            .filter(|node| {
                node.value().is_element()
                    || node
                        .parent()
                        .is_some_and(|parent| with_elements.contains(&parent.id()))
            })
            .map(|node| node.id())
            .collect();
        // Appending each in turn leaves them all as children, in order.
        for id in moved {
            if let Some(mut root) = document.tree.get_mut(root) {
                root.append_id(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn depth(document: &Html) -> usize {
        document
            .tree
            .nodes()
            .filter(|n| n.value().is_element())
            .map(|n| n.ancestors().count())
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn an_ordinary_page_is_untouched() {
        let html = format!(
            "<main>{}x{}</main>",
            "<div>".repeat(100),
            "</div>".repeat(100)
        );
        assert_eq!(
            parse_html_document(&html).html(),
            Html::parse_document(&html).html()
        );
    }

    #[test]
    fn deep_nesting_is_flattened_in_document_order() {
        let mut html = String::from("<body>");
        for i in 0..2_000 {
            html.push_str(&format!("a{i} <span>"));
        }
        html.push_str("<script>hidden()</script>end");
        for i in (0..2_000).rev() {
            html.push_str(&format!("</span> z{i}"));
        }
        let bounded = parse_html_document(&html);
        assert!(depth(&bounded) <= MAX_DOM_DEPTH + 1, "{}", depth(&bounded));
        let text = |d: &Html| d.root_element().text().collect::<String>();
        assert_eq!(text(&bounded), text(&Html::parse_document(&html)));
        // The script keeps its text.
        let script = scraper::Selector::parse("script").unwrap();
        let script = bounded.select(&script).next().unwrap();
        assert_eq!(script.text().collect::<String>(), "hidden()");
    }
}
