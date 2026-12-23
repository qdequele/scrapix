//! Custom CSS selector extraction from HTML documents
//!
//! Allows extracting specific data using CSS selectors with configurable
//! extraction modes (text, html, attribute, list).

use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use thiserror::Error;
use tracing::{debug, instrument, warn};

/// Errors that can occur during selector extraction
#[derive(Debug, Error)]
pub enum SelectorError {
    #[error("Invalid CSS selector '{selector}': {message}")]
    InvalidSelector { selector: String, message: String },

    #[error("Extraction error: {0}")]
    ExtractionError(String),
}

/// How to extract the value from matched elements
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExtractionMode {
    /// Extract text content (default)
    #[default]
    Text,
    /// Extract inner HTML
    Html,
    /// Extract outer HTML (including the element itself)
    OuterHtml,
    /// Extract a specific attribute value
    Attribute(String),
    /// Extract as a list of values (for multiple matches)
    List,
    /// Extract as list of objects with multiple fields
    ListOfObjects,
    /// Extract first match only (returns null if not found)
    First,
    /// Count matching elements
    Count,
}

/// Definition for a single selector extraction
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SelectorDefinition {
    /// CSS selector(s) to match
    #[serde(flatten)]
    pub selector: SelectorInput,

    /// How to extract the value
    #[serde(default)]
    pub mode: ExtractionMode,

    /// Attribute name (for Attribute mode)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribute: Option<String>,

    /// Default value if no match found
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Value)]
    pub default: Option<Value>,

    /// Transform the extracted value (trim, lowercase, etc.)
    #[serde(default)]
    pub transform: Vec<Transform>,

    /// For ListOfObjects mode: field definitions
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub fields: HashMap<String, FieldDefinition>,
}

/// Input selector format
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(untagged)]
pub enum SelectorInput {
    /// Single CSS selector
    Single { selector: String },
    /// Multiple CSS selectors (first match wins)
    Multiple { selectors: Vec<String> },
}

impl SelectorInput {
    pub fn selectors(&self) -> Vec<&str> {
        match self {
            SelectorInput::Single { selector } => vec![selector.as_str()],
            SelectorInput::Multiple { selectors } => selectors.iter().map(|s| s.as_str()).collect(),
        }
    }
}

/// Field definition for ListOfObjects mode
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct FieldDefinition {
    /// CSS selector relative to parent element
    pub selector: String,

    /// How to extract this field
    #[serde(default)]
    pub mode: ExtractionMode,

    /// Attribute name if mode is Attribute
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attribute: Option<String>,
}

/// Value transformations
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Transform {
    /// Trim whitespace
    Trim,
    /// Convert to lowercase
    Lowercase,
    /// Convert to uppercase
    Uppercase,
    /// Remove extra whitespace
    NormalizeWhitespace,
    /// Parse as number (returns null if fails)
    ParseNumber,
    /// Parse as boolean
    ParseBoolean,
    /// Remove HTML tags
    StripTags,
    /// Take first N characters
    Truncate(usize),
    /// Split by delimiter
    Split(String),
    /// Join array with delimiter
    Join(String),
    /// Replace substring
    Replace { from: String, to: String },
    /// Extract with regex
    Regex(String),
}

/// Result of selector extraction
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtractedSelectors {
    /// Extracted values by field name
    #[serde(flatten)]
    pub values: HashMap<String, Value>,

    /// Number of extractions performed
    pub extraction_count: usize,

    /// Fields that had no matches
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_fields: Vec<String>,
}

/// Custom selector extractor
pub struct SelectorExtractor {
    definitions: HashMap<String, SelectorDefinition>,
}

impl Default for SelectorExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl SelectorExtractor {
    /// Create a new empty extractor
    pub fn new() -> Self {
        Self {
            definitions: HashMap::new(),
        }
    }

    /// Create extractor from selector definitions
    pub fn with_definitions(definitions: HashMap<String, SelectorDefinition>) -> Self {
        Self { definitions }
    }

    /// Create extractor from simple selector map (selector string -> field name)
    pub fn from_simple(selectors: HashMap<String, String>) -> Self {
        let definitions = selectors
            .into_iter()
            .map(|(field, selector)| {
                (
                    field,
                    SelectorDefinition {
                        selector: SelectorInput::Single { selector },
                        mode: ExtractionMode::Text,
                        attribute: None,
                        default: None,
                        transform: vec![Transform::Trim],
                        fields: HashMap::new(),
                    },
                )
            })
            .collect();
        Self { definitions }
    }

    /// Add a selector definition
    pub fn add(&mut self, name: impl Into<String>, definition: SelectorDefinition) {
        self.definitions.insert(name.into(), definition);
    }

    /// Add a simple text selector
    pub fn add_text(&mut self, name: impl Into<String>, selector: impl Into<String>) {
        self.add(
            name,
            SelectorDefinition {
                selector: SelectorInput::Single {
                    selector: selector.into(),
                },
                mode: ExtractionMode::Text,
                attribute: None,
                default: None,
                transform: vec![Transform::Trim],
                fields: HashMap::new(),
            },
        );
    }

    /// Add an attribute selector
    pub fn add_attribute(
        &mut self,
        name: impl Into<String>,
        selector: impl Into<String>,
        attribute: impl Into<String>,
    ) {
        self.add(
            name,
            SelectorDefinition {
                selector: SelectorInput::Single {
                    selector: selector.into(),
                },
                mode: ExtractionMode::Attribute(attribute.into()),
                attribute: None,
                default: None,
                transform: vec![Transform::Trim],
                fields: HashMap::new(),
            },
        );
    }

    /// Add a list selector
    pub fn add_list(&mut self, name: impl Into<String>, selector: impl Into<String>) {
        self.add(
            name,
            SelectorDefinition {
                selector: SelectorInput::Single {
                    selector: selector.into(),
                },
                mode: ExtractionMode::List,
                attribute: None,
                default: None,
                transform: vec![Transform::Trim],
                fields: HashMap::new(),
            },
        );
    }

    /// Extract values from HTML
    #[instrument(skip(self, html), level = "debug")]
    pub fn extract(&self, html: &str) -> Result<ExtractedSelectors, SelectorError> {
        let document = scrapix_parser::parse_html_document(html);
        self.extract_from_dom(&document)
    }

    /// Extract values from a pre-parsed DOM, avoiding redundant parsing
    pub fn extract_from_dom(&self, document: &Html) -> Result<ExtractedSelectors, SelectorError> {
        let mut result = ExtractedSelectors::default();

        for (field_name, definition) in &self.definitions {
            match self.extract_field(document, definition) {
                Ok(value) => {
                    if value != Value::Null || definition.default.is_some() {
                        let final_value = if value == Value::Null {
                            definition.default.clone().unwrap_or(Value::Null)
                        } else {
                            value
                        };
                        result.values.insert(field_name.clone(), final_value);
                        result.extraction_count += 1;
                    } else {
                        result.missing_fields.push(field_name.clone());
                    }
                }
                Err(e) => {
                    warn!(field = %field_name, error = %e, "Failed to extract field");
                    if let Some(default) = &definition.default {
                        result.values.insert(field_name.clone(), default.clone());
                    } else {
                        result.missing_fields.push(field_name.clone());
                    }
                }
            }
        }

        debug!(
            extraction_count = result.extraction_count,
            missing_count = result.missing_fields.len(),
            "Extracted custom selectors"
        );

        Ok(result)
    }

    /// Extract a single field
    fn extract_field(
        &self,
        document: &Html,
        definition: &SelectorDefinition,
    ) -> Result<Value, SelectorError> {
        // Try each selector until one matches
        for selector_str in definition.selector.selectors() {
            let selector =
                Selector::parse(selector_str).map_err(|e| SelectorError::InvalidSelector {
                    selector: selector_str.to_string(),
                    message: format!("{:?}", e),
                })?;

            let elements: Vec<_> = document.select(&selector).collect();

            if elements.is_empty() {
                continue;
            }

            // `attribute` (outside the `{"attribute": ...}` mode) makes the
            // text modes read that attribute: `{"mode": "list", "attribute":
            // "src"}` is every image's `src`.
            let read = |el: &scraper::ElementRef| -> Value {
                match &definition.attribute {
                    Some(attr) => el
                        .value()
                        .attr(attr)
                        .map_or(Value::Null, |v| Value::String(v.to_string())),
                    None => Value::String(el.text().collect::<String>()),
                }
            };

            // Extract based on mode
            let value = match &definition.mode {
                ExtractionMode::Text => read(&elements[0]),
                ExtractionMode::Html => {
                    let html = elements[0].inner_html();
                    Value::String(html)
                }
                ExtractionMode::OuterHtml => {
                    let html = elements[0].html();
                    Value::String(html)
                }
                ExtractionMode::Attribute(attr) => {
                    if let Some(value) = elements[0].value().attr(attr) {
                        Value::String(value.to_string())
                    } else {
                        Value::Null
                    }
                }
                ExtractionMode::First => read(&elements[0]),
                ExtractionMode::List => Value::Array(elements.iter().map(read).collect()),
                ExtractionMode::ListOfObjects => {
                    let objects: Vec<Value> = elements
                        .iter()
                        .map(|el| self.extract_object(el, &definition.fields))
                        .collect();
                    Value::Array(objects)
                }
                ExtractionMode::Count => Value::Number(elements.len().into()),
            };

            // Apply transforms
            let transformed = self.apply_transforms(value, &definition.transform);
            return Ok(transformed);
        }

        Ok(Value::Null)
    }

    /// Extract an object from an element using field definitions
    fn extract_object(
        &self,
        element: &scraper::ElementRef,
        fields: &HashMap<String, FieldDefinition>,
    ) -> Value {
        let mut obj = serde_json::Map::new();

        for (field_name, field_def) in fields {
            if let Ok(selector) = Selector::parse(&field_def.selector) {
                if let Some(el) = element.select(&selector).next() {
                    let value = match &field_def.mode {
                        ExtractionMode::Text | ExtractionMode::First => {
                            Value::String(el.text().collect::<String>().trim().to_string())
                        }
                        ExtractionMode::Html => Value::String(el.inner_html()),
                        ExtractionMode::OuterHtml => Value::String(el.html()),
                        ExtractionMode::Attribute(attr) => {
                            if let Some(v) = el.value().attr(attr) {
                                Value::String(v.to_string())
                            } else {
                                Value::Null
                            }
                        }
                        _ => Value::String(el.text().collect::<String>().trim().to_string()),
                    };
                    obj.insert(field_name.clone(), value);
                }
            }
        }

        Value::Object(obj)
    }

    /// Apply transforms to a value
    fn apply_transforms(&self, mut value: Value, transforms: &[Transform]) -> Value {
        for transform in transforms {
            value = match transform {
                Transform::Trim => {
                    if let Value::String(s) = value {
                        Value::String(s.trim().to_string())
                    } else if let Value::Array(arr) = value {
                        Value::Array(
                            arr.into_iter()
                                .map(|v| {
                                    if let Value::String(s) = v {
                                        Value::String(s.trim().to_string())
                                    } else {
                                        v
                                    }
                                })
                                .collect(),
                        )
                    } else {
                        value
                    }
                }
                Transform::Lowercase => {
                    if let Value::String(s) = value {
                        Value::String(s.to_lowercase())
                    } else {
                        value
                    }
                }
                Transform::Uppercase => {
                    if let Value::String(s) = value {
                        Value::String(s.to_uppercase())
                    } else {
                        value
                    }
                }
                Transform::NormalizeWhitespace => {
                    if let Value::String(s) = value {
                        let normalized: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
                        Value::String(normalized)
                    } else {
                        value
                    }
                }
                Transform::ParseNumber => {
                    if let Value::String(s) = &value {
                        if let Ok(n) = number_in(s).parse::<f64>() {
                            if n.fract() == 0.0 {
                                Value::Number((n as i64).into())
                            } else {
                                serde_json::Number::from_f64(n)
                                    .map(Value::Number)
                                    .unwrap_or(value)
                            }
                        } else {
                            Value::Null
                        }
                    } else {
                        value
                    }
                }
                Transform::ParseBoolean => {
                    if let Value::String(s) = &value {
                        let lower = s.to_lowercase();
                        Value::Bool(
                            lower == "true" || lower == "yes" || lower == "1" || lower == "on",
                        )
                    } else {
                        value
                    }
                }
                Transform::StripTags => {
                    if let Value::String(s) = value {
                        // Simple tag stripping
                        let stripped = Html::parse_fragment(&s)
                            .root_element()
                            .text()
                            .collect::<String>();
                        Value::String(stripped)
                    } else {
                        value
                    }
                }
                Transform::Truncate(len) => {
                    if let Value::String(s) = value {
                        let truncated: String = s.chars().take(*len).collect();
                        Value::String(truncated)
                    } else {
                        value
                    }
                }
                Transform::Split(delimiter) => {
                    if let Value::String(s) = value {
                        let parts: Vec<Value> = s
                            .split(delimiter)
                            .map(|p| Value::String(p.trim().to_string()))
                            .collect();
                        Value::Array(parts)
                    } else {
                        value
                    }
                }
                Transform::Join(delimiter) => {
                    if let Value::Array(arr) = value {
                        let strings: Vec<String> = arr
                            .into_iter()
                            .filter_map(|v| {
                                if let Value::String(s) = v {
                                    Some(s)
                                } else {
                                    None
                                }
                            })
                            .collect();
                        Value::String(strings.join(delimiter))
                    } else {
                        value
                    }
                }
                Transform::Replace { from, to } => {
                    if let Value::String(s) = value {
                        Value::String(s.replace(from, to))
                    } else {
                        value
                    }
                }
                Transform::Regex(pattern) => {
                    if let Value::String(s) = &value {
                        // Limit regex pattern length to prevent ReDoS
                        if pattern.len() > 1024 {
                            warn!("Regex pattern too long ({} chars), skipping", pattern.len());
                            Value::Null
                        } else {
                            match regex::RegexBuilder::new(pattern)
                                .size_limit(1 << 20) // 1 MB compiled size limit
                                .dfa_size_limit(1 << 20)
                                .build()
                            {
                                Ok(re) => re
                                    .captures(s)
                                    .and_then(|caps| caps.get(1).or_else(|| caps.get(0)))
                                    .map_or(Value::Null, |m| Value::String(m.as_str().to_string())),
                                Err(e) => {
                                    warn!("Invalid or too complex regex pattern: {}", e);
                                    Value::Null
                                }
                            }
                        }
                    } else {
                        value
                    }
                }
            };
        }
        value
    }
}

/// The digits, sign and decimal point of the number in `text`, to parse.
///
/// A dot alone is a decimal point (`1.299` is 1.299). A comma alone is a
/// decimal mark (`12,99`) unless it splits the number in thousands (`1,299`
/// is 1299). With both, the last one is the decimal mark (`1.299,00`,
/// `1,299.00`). Only a comma or a dot between two digits counts, and commas
/// that fit neither use are dropped.
fn number_in(text: &str) -> String {
    let bytes = text.as_bytes();
    let between_digits = |mark: u8| -> Vec<usize> {
        let mark_at = |window: &[u8]| {
            window[0].is_ascii_digit() && window[1] == mark && window[2].is_ascii_digit()
        };
        let marks = bytes.windows(3).enumerate();
        marks
            .filter(|(_, w)| mark_at(w))
            .map(|(i, _)| i + 1)
            .collect()
    };
    // Whether each of `marks` is followed by exactly three digits, and the
    // first comes after one to three that do not start with a zero.
    let thousands = |marks: &[usize]| {
        let digits = |bytes: &mut dyn Iterator<Item = &u8>| {
            bytes.take(4).take_while(|b| b.is_ascii_digit()).count()
        };
        marks.first().is_some_and(|&first| {
            let before = digits(&mut bytes[..first].iter().rev());
            before <= 3 && bytes[first - before] != b'0'
        }) && marks
            .iter()
            .all(|&mark| digits(&mut bytes[mark + 1..].iter()) == 3)
    };

    let commas = between_digits(b',');
    let dots = between_digits(b'.');
    let decimal_comma = match (commas.as_slice(), dots.last()) {
        (&[comma], None) if !thousands(&commas) => Some(comma),
        (&[comma], Some(&dot)) if dot < comma && thousands(&dots) => Some(comma),
        _ => None,
    };
    let number = bytes.iter().enumerate().filter_map(|(i, &b)| match b {
        b'0'..=b'9' | b'-' => Some(char::from(b)),
        b',' if decimal_comma == Some(i) => Some('.'),
        b'.' if decimal_comma.is_none() => Some('.'),
        _ => None,
    });
    number.collect()
}

/// Every element `selectors` match in `document`, combined: each
/// selector's matches in list order, then page order, an element matched by
/// several selectors counted once. The value of an element is its trimmed
/// text, or its `content` attribute when it has no text (`<meta>`); empty
/// values are dropped. An invalid selector is skipped (logged).
///
/// `None` when nothing matched, a string for one value, an array of
/// strings for several.
pub fn combined_matches(document: &Html, selectors: &[String]) -> Option<Value> {
    let mut seen = std::collections::HashSet::new();
    let mut values = Vec::new();
    for raw in selectors {
        let selector = match Selector::parse(raw) {
            Ok(selector) => selector,
            Err(e) => {
                warn!(selector = %raw, error = ?e, "Invalid CSS selector skipped");
                continue;
            }
        };
        for element in document.select(&selector) {
            if !seen.insert(element.id()) {
                continue;
            }
            let text = element.text().collect::<String>();
            let text = text.trim();
            let value = if text.is_empty() {
                element.value().attr("content").map(str::trim).unwrap_or("")
            } else {
                text
            };
            if !value.is_empty() {
                values.push(Value::String(value.to_string()));
            }
        }
    }
    match values.len() {
        0 => None,
        1 => values.pop(),
        _ => Some(Value::Array(values)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn combined(html: &str, selectors: &[&str]) -> Option<Value> {
        let selectors: Vec<String> = selectors.iter().map(|s| s.to_string()).collect();
        combined_matches(&Html::parse_document(html), &selectors)
    }

    #[test]
    fn combined_single_selector_returns_every_match() {
        let html = r#"<ul class="breadcrumb"><li>Home</li><li> Books </li><li>Mystery</li></ul>"#;
        assert_eq!(
            combined(html, &[".breadcrumb li"]),
            Some(serde_json::json!(["Home", "Books", "Mystery"]))
        );
        assert_eq!(
            combined(html, &[".breadcrumb li:last-child"]),
            Some(serde_json::json!("Mystery"))
        );
        assert_eq!(combined(html, &[".missing"]), None);
    }

    #[test]
    fn combined_list_merges_in_list_order_once_per_element() {
        let html = r#"<body><span class="category">Shoes</span>
            <a class="tag">red</a><a class="tag category">sale</a></body>"#;
        assert_eq!(
            combined(html, &[".tag", ".category"]),
            Some(serde_json::json!(["red", "sale", "Shoes"]))
        );
    }

    #[test]
    fn combined_skips_invalid_selectors_and_reads_meta_content() {
        let html = r#"<head><meta name="author" content="Ada"></head><body><h1>T</h1></body>"#;
        assert_eq!(
            combined(html, &["h1[", "h1"]),
            Some(serde_json::json!("T")),
            "an invalid selector must not kill the field"
        );
        assert_eq!(
            combined(html, &["meta[name=author]"]),
            Some(serde_json::json!("Ada"))
        );
    }

    #[test]
    fn test_extract_text() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <h1 class="title">Hello World</h1>
                <p class="content">This is content</p>
            </body>
            </html>
        "#;

        let mut extractor = SelectorExtractor::new();
        extractor.add_text("title", "h1.title");
        extractor.add_text("content", "p.content");

        let result = extractor.extract(html).unwrap();

        assert_eq!(result.values.get("title").unwrap(), "Hello World");
        assert_eq!(result.values.get("content").unwrap(), "This is content");
    }

    #[test]
    fn test_extract_attribute() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <a href="https://example.com" class="link">Link</a>
                <img src="/image.jpg" alt="Image">
            </body>
            </html>
        "#;

        let mut extractor = SelectorExtractor::new();
        extractor.add_attribute("link_url", "a.link", "href");
        extractor.add_attribute("image_src", "img", "src");
        extractor.add_attribute("image_alt", "img", "alt");

        let result = extractor.extract(html).unwrap();

        assert_eq!(
            result.values.get("link_url").unwrap(),
            "https://example.com"
        );
        assert_eq!(result.values.get("image_src").unwrap(), "/image.jpg");
        assert_eq!(result.values.get("image_alt").unwrap(), "Image");
    }

    #[test]
    fn test_extract_list() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <ul>
                    <li>Item 1</li>
                    <li>Item 2</li>
                    <li>Item 3</li>
                </ul>
            </body>
            </html>
        "#;

        let mut extractor = SelectorExtractor::new();
        extractor.add_list("items", "li");

        let result = extractor.extract(html).unwrap();

        let items = result.values.get("items").unwrap().as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0], "Item 1");
        assert_eq!(items[1], "Item 2");
        assert_eq!(items[2], "Item 3");
    }

    #[test]
    fn test_extract_with_transforms() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <span class="price">$99.99</span>
                <span class="name">  PRODUCT NAME  </span>
            </body>
            </html>
        "#;

        let mut extractor = SelectorExtractor::new();
        extractor.add(
            "price",
            SelectorDefinition {
                selector: SelectorInput::Single {
                    selector: ".price".to_string(),
                },
                mode: ExtractionMode::Text,
                attribute: None,
                default: None,
                transform: vec![Transform::ParseNumber],
                fields: HashMap::new(),
            },
        );
        extractor.add(
            "name",
            SelectorDefinition {
                selector: SelectorInput::Single {
                    selector: ".name".to_string(),
                },
                mode: ExtractionMode::Text,
                attribute: None,
                default: None,
                transform: vec![Transform::Trim, Transform::Lowercase],
                fields: HashMap::new(),
            },
        );

        let result = extractor.extract(html).unwrap();

        assert_eq!(result.values.get("price").unwrap(), 99.99);
        assert_eq!(result.values.get("name").unwrap(), "product name");
    }

    #[test]
    fn test_extract_count() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <div class="item">1</div>
                <div class="item">2</div>
                <div class="item">3</div>
                <div class="item">4</div>
            </body>
            </html>
        "#;

        let mut extractor = SelectorExtractor::new();
        extractor.add(
            "item_count",
            SelectorDefinition {
                selector: SelectorInput::Single {
                    selector: ".item".to_string(),
                },
                mode: ExtractionMode::Count,
                attribute: None,
                default: None,
                transform: vec![],
                fields: HashMap::new(),
            },
        );

        let result = extractor.extract(html).unwrap();

        assert_eq!(result.values.get("item_count").unwrap(), 4);
    }

    #[test]
    fn test_extract_with_default() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <h1>Title</h1>
            </body>
            </html>
        "#;

        let mut extractor = SelectorExtractor::new();
        extractor.add(
            "subtitle",
            SelectorDefinition {
                selector: SelectorInput::Single {
                    selector: "h2.subtitle".to_string(),
                },
                mode: ExtractionMode::Text,
                attribute: None,
                default: Some(Value::String("No subtitle".to_string())),
                transform: vec![],
                fields: HashMap::new(),
            },
        );

        let result = extractor.extract(html).unwrap();

        assert_eq!(result.values.get("subtitle").unwrap(), "No subtitle");
    }

    /// The documented `{"mode": "list", "attribute": "src"}` (and `text`
    /// with `attribute`) read the attribute instead of the text.
    #[test]
    fn attribute_field_applies_to_text_and_list_modes() {
        let html = r#"<div class="gallery"><img src="/a.jpg"><img src="/b.jpg"></div>
                      <span data-rating="4.5">★★★★</span>"#;
        let definition: SelectorDefinition = serde_json::from_value(serde_json::json!({
            "selector": ".gallery img", "mode": "list", "attribute": "src"
        }))
        .unwrap();
        let rating: SelectorDefinition = serde_json::from_value(serde_json::json!({
            "selector": "[data-rating]", "attribute": "data-rating"
        }))
        .unwrap();
        let mut extractor = SelectorExtractor::new();
        extractor.add("images", definition);
        extractor.add("rating", rating);

        let result = extractor.extract(html).unwrap();
        assert_eq!(
            result.values["images"],
            serde_json::json!(["/a.jpg", "/b.jpg"])
        );
        assert_eq!(result.values["rating"], "4.5");
    }

    #[test]
    fn test_extract_html() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <div class="content"><strong>Bold</strong> text</div>
            </body>
            </html>
        "#;

        let mut extractor = SelectorExtractor::new();
        extractor.add(
            "content_html",
            SelectorDefinition {
                selector: SelectorInput::Single {
                    selector: ".content".to_string(),
                },
                mode: ExtractionMode::Html,
                attribute: None,
                default: None,
                transform: vec![],
                fields: HashMap::new(),
            },
        );

        let result = extractor.extract(html).unwrap();

        assert!(result
            .values
            .get("content_html")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("<strong>Bold</strong>"));
    }

    #[test]
    fn test_multiple_selectors_fallback() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <span class="alt-title">Alt Title</span>
            </body>
            </html>
        "#;

        let mut extractor = SelectorExtractor::new();
        extractor.add(
            "title",
            SelectorDefinition {
                selector: SelectorInput::Multiple {
                    selectors: vec!["h1.title".to_string(), ".alt-title".to_string()],
                },
                mode: ExtractionMode::Text,
                attribute: None,
                default: None,
                transform: vec![Transform::Trim],
                fields: HashMap::new(),
            },
        );

        let result = extractor.extract(html).unwrap();

        assert_eq!(result.values.get("title").unwrap(), "Alt Title");
    }

    #[test]
    fn test_from_simple() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <body>
                <h1>Title</h1>
                <p>Content</p>
            </body>
            </html>
        "#;

        let selectors: HashMap<String, String> = [
            ("title".to_string(), "h1".to_string()),
            ("content".to_string(), "p".to_string()),
        ]
        .into_iter()
        .collect();

        let extractor = SelectorExtractor::from_simple(selectors);
        let result = extractor.extract(html).unwrap();

        assert_eq!(result.values.get("title").unwrap(), "Title");
        assert_eq!(result.values.get("content").unwrap(), "Content");
    }

    fn transformed(text: &str, transform: Vec<Transform>) -> Value {
        SelectorExtractor::new().apply_transforms(Value::String(text.to_string()), &transform)
    }

    #[test]
    fn transforms_after_a_regex_are_applied() {
        let regex = |pattern: &str| Transform::Regex(pattern.to_string());
        assert_eq!(
            transformed(
                "Price: 19.90 USD",
                vec![regex("([0-9.]+)"), Transform::ParseNumber]
            ),
            serde_json::json!(19.9)
        );
        assert_eq!(
            transformed("Ref: ABC", vec![regex("Ref:.*"), Transform::Lowercase]),
            serde_json::json!("ref: abc")
        );
        for pattern in ["([0-9]+)", "(", &"a".repeat(2_000)] {
            assert_eq!(
                transformed("none", vec![regex(pattern), Transform::Trim]),
                Value::Null
            );
        }
    }

    #[test]
    fn numbers_are_read_with_either_decimal_mark() {
        let cases = [
            ("12,99 €", 12.99),
            ("12,9", 12.9),
            ("-12,99", -12.99),
            ("1.299,00 €", 1299.0),
            ("1.234.567,89", 1_234_567.89),
            ("1\u{a0}299,50 €", 1299.5),
            ("1'299.50", 1299.5),
            ("0,125", 0.125),
            ("2,3456", 2.3456),
            // As before: a comma before three digits separates thousands.
            ("1,299", 1299.0),
            ("$1,299.00", 1299.0),
            ("1,299,000", 1_299_000.0),
            ("12,34,567.5", 1_234_567.5),
            ("19.90", 19.9),
            ("1.299", 1.299),
            ("19.90, in stock", 19.9),
            ("12,99 €.", 12.99),
        ];
        for (text, number) in cases {
            let value = transformed(text, vec![Transform::ParseNumber]);
            assert_eq!(value.as_f64(), Some(number), "{text}");
        }
        for text in ["", "n/a", "1.2.3"] {
            assert_eq!(transformed(text, vec![Transform::ParseNumber]), Value::Null);
        }
    }
}
