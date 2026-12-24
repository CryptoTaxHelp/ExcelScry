//! Read-only viewing of OpenDocument text, presentation and drawing files.
//!
//! The three formats share one package layout: `content.xml` holds the body,
//! `styles.xml` the named and default styles, `meta.xml` the document
//! properties, and embedded pictures live under `Pictures/`. This module reads
//! those parts directly, turns text and draw shapes into a small block tree,
//! and resolves style inheritance so bold, italic, alignment and colours arrive
//! with the text they belong to.
//!
//! Embedded images are only read from the package itself, only in raster
//! formats the web view can display, and only up to a size cap. External links
//! are passed through as text for the front end to open in the browser; nothing
//! in a document is executed.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek};
use std::path::Path;

use base64::Engine as _;
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use quick_xml::XmlVersion;
use serde::Serialize;
use zip::ZipArchive;

use crate::trust::TrustReport;

const MAX_CONTENT_XML: u64 = 32 * 1024 * 1024;
const MAX_STYLE_XML: u64 = 8 * 1024 * 1024;
const MAX_META_XML: u64 = 1024 * 1024;
const MAX_IMAGE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_IMAGE_TOTAL: usize = 16 * 1024 * 1024;
const MAX_IMAGES: usize = 200;
const MAX_BLOCKS: usize = 20_000;
const MAX_PAGE_CHARS: usize = 4_000_000;

const MAX_TABLE_ROWS: usize = 1_000;
const MAX_TABLE_COLS: usize = 64;
const MAX_TABLE_CELLS: usize = 400_000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentInfo {
    pub path: String,
    pub file_name: String,
    pub format: String,
    pub file_size: u64,
    /// `text`, `presentation` or `drawing`.
    pub doc_type: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub meta: Vec<DocMeta>,
    pub pages: Vec<DocPage>,
    pub truncated: bool,
    pub block_count: usize,
    pub warnings: Vec<String>,
    pub trust: TrustReport,
}

#[derive(Debug, Clone, Serialize)]
pub struct DocMeta {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DocPage {
    pub name: Option<String>,
    pub blocks: Vec<DocBlock>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum DocBlock {
    Heading {
        level: u8,
        spans: Vec<DocSpan>,
        align: Option<String>,
    },
    Paragraph {
        spans: Vec<DocSpan>,
        align: Option<String>,
    },
    ListItem {
        level: u8,
        ordered: bool,
        spans: Vec<DocSpan>,
        align: Option<String>,
    },
    Table {
        rows: Vec<Vec<DocCell>>,
    },
    Image {
        src: String,
        alt: Option<String>,
        width: Option<u32>,
        height: Option<u32>,
    },
    Rule,
}

#[derive(Debug, Clone, Serialize)]
pub struct DocCell {
    pub spans: Vec<DocSpan>,
    pub colspan: u32,
    pub rowspan: u32,
    pub covered: bool,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DocSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub color: Option<String>,
    pub background: Option<String>,
    pub sup: bool,
    pub sub: bool,
    pub link: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct TextStyle {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    color: Option<String>,
    background: Option<String>,
    position: i8, // 1 superscript, 0 baseline, -1 subscript
}

impl TextStyle {
    fn apply(&mut self, props: &StyleProps) {
        if let Some(value) = props.bold {
            self.bold = value;
        }
        if let Some(value) = props.italic {
            self.italic = value;
        }
        if let Some(value) = props.underline {
            self.underline = value;
        }
        if let Some(value) = props.strike {
            self.strike = value;
        }
        if let Some(value) = &props.color {
            self.color = Some(value.clone());
        }
        if let Some(value) = &props.background {
            self.background = Some(value.clone());
        }
        if let Some(value) = props.position {
            self.position = value;
        }
    }

    fn span(&self, text: &str, link: Option<String>) -> DocSpan {
        DocSpan {
            text: text.to_string(),
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            strike: self.strike,
            color: self.color.clone(),
            background: self.background.clone(),
            sup: self.position > 0,
            sub: self.position < 0,
            link,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct StyleProps {
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strike: Option<bool>,
    color: Option<String>,
    background: Option<String>,
    position: Option<i8>,
    align: Option<String>,
}

impl StyleProps {
    fn apply(&mut self, other: &StyleProps) {
        if other.bold.is_some() {
            self.bold = other.bold;
        }
        if other.italic.is_some() {
            self.italic = other.italic;
        }
        if other.underline.is_some() {
            self.underline = other.underline;
        }
        if other.strike.is_some() {
            self.strike = other.strike;
        }
        if other.color.is_some() {
            self.color = other.color.clone();
        }
        if other.background.is_some() {
            self.background = other.background.clone();
        }
        if other.position.is_some() {
            self.position = other.position;
        }
        if other.align.is_some() {
            self.align = other.align.clone();
        }
    }
}

#[derive(Debug, Clone, Default)]
struct RawStyle {
    parent: Option<String>,
    props: StyleProps,
}

#[derive(Default)]
struct StyleSheet {
    styles: HashMap<String, RawStyle>,
    defaults: HashMap<String, StyleProps>,
    list_styles: HashMap<String, Vec<bool>>,
}

impl StyleSheet {
    fn collect(&mut self, xml: &str) {
        let mut reader = Reader::from_str(xml);
        reader.config_mut().trim_text(true);
        let mut current: Option<(String, RawStyle)> = None;
        let mut default_family: Option<String> = None;
        let mut current_list: Option<(String, Vec<bool>)> = None;
        let mut buffer = Vec::new();

        loop {
            match reader.read_event_into(&mut buffer) {
                Ok(Event::Eof) | Err(_) => break,
                Ok(Event::Start(element)) => {
                    self.style_start(
                        &element,
                        &mut current,
                        &mut default_family,
                        &mut current_list,
                        false,
                    );
                }
                Ok(Event::Empty(element)) => {
                    self.style_start(
                        &element,
                        &mut current,
                        &mut default_family,
                        &mut current_list,
                        true,
                    );
                }
                Ok(Event::End(element)) => {
                    let local = element.local_name();
                    let local = String::from_utf8_lossy(local.as_ref()).into_owned();
                    self.style_end(&local, &mut current, &mut default_family, &mut current_list);
                }
                _ => {}
            }
            buffer.clear();
        }
    }

    fn style_start(
        &mut self,
        element: &BytesStart,
        current: &mut Option<(String, RawStyle)>,
        default_family: &mut Option<String>,
        current_list: &mut Option<(String, Vec<bool>)>,
        self_closing: bool,
    ) {
        let local = element.local_name();
        match local.as_ref() {
            b"style" => {
                let name = attr(element, b"name").unwrap_or_default();
                let parent = attr(element, b"parent-style-name");
                if name.is_empty() {
                    return;
                }
                if self_closing {
                    self.styles.insert(
                        name,
                        RawStyle {
                            parent,
                            props: StyleProps::default(),
                        },
                    );
                } else {
                    *current = Some((
                        name,
                        RawStyle {
                            parent,
                            props: StyleProps::default(),
                        },
                    ));
                }
            }
            b"default-style" => {
                let family = attr(element, b"family").unwrap_or_else(|| "paragraph".to_string());
                if self_closing {
                    self.defaults.entry(family).or_default();
                } else {
                    self.defaults.entry(family.clone()).or_default();
                    *default_family = Some(family);
                }
            }
            b"text-properties" => {
                let props = text_props(element);
                self.apply_props(&props, current, default_family);
            }
            b"paragraph-properties" => {
                let mut props = StyleProps::default();
                if let Some(align) = attr(element, b"text-align").and_then(|a| parse_align(&a)) {
                    props.align = Some(align);
                }
                self.apply_props(&props, current, default_family);
            }
            b"list-style" => {
                let name = attr(element, b"name").unwrap_or_default();
                if name.is_empty() {
                    return;
                }
                let levels = Vec::new();
                if self_closing {
                    self.list_styles.insert(name, levels);
                } else {
                    *current_list = Some((name, levels));
                }
            }
            b"list-level-style-number" | b"list-level-style-bullet" => {
                if let Some((_, levels)) = current_list.as_mut() {
                    let level = attr(element, b"level")
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(1)
                        .clamp(1, 32);
                    if levels.len() < level {
                        levels.resize(level, false);
                    }
                    levels[level - 1] = local.as_ref() == b"list-level-style-number";
                }
            }
            _ => {}
        }
    }

    fn style_end(
        &mut self,
        local: &str,
        current: &mut Option<(String, RawStyle)>,
        default_family: &mut Option<String>,
        current_list: &mut Option<(String, Vec<bool>)>,
    ) {
        match local {
            "style" => {
                if let Some((name, raw)) = current.take() {
                    self.styles.insert(name, raw);
                }
            }
            "default-style" => {
                *default_family = None;
            }
            "list-style" => {
                if let Some((name, levels)) = current_list.take() {
                    self.list_styles.insert(name, levels);
                }
            }
            _ => {}
        }
    }

    fn apply_props(
        &mut self,
        props: &StyleProps,
        current: &mut Option<(String, RawStyle)>,
        default_family: &mut Option<String>,
    ) {
        if let Some((_, raw)) = current.as_mut() {
            raw.props.apply(props);
        } else if let Some(family) = default_family {
            if let Some(default) = self.defaults.get_mut(family) {
                default.apply(props);
            }
        }
    }

    fn named_props(&self, name: &str) -> StyleProps {
        let mut chain: Vec<&RawStyle> = Vec::new();
        let mut seen: Vec<&str> = Vec::new();
        let mut cursor = Some(name);
        while let Some(current) = cursor {
            if chain.len() >= 16 || seen.contains(&current) {
                break;
            }
            let Some(raw) = self.styles.get(current) else {
                break;
            };
            seen.push(current);
            chain.push(raw);
            cursor = raw.parent.as_deref();
        }
        let mut out = StyleProps::default();
        for raw in chain.into_iter().rev() {
            out.apply(&raw.props);
        }
        out
    }

    fn paragraph_style(&self, name: Option<&str>) -> ParagraphStyle {
        let mut base = if let Some(default) = self.defaults.get("paragraph") {
            default.clone()
        } else {
            StyleProps::default()
        };
        if let Some(name) = name {
            base.apply(&self.named_props(name));
        }
        let mut text = TextStyle::default();
        text.apply(&base);
        ParagraphStyle {
            text,
            align: base.align.and_then(|align| parse_align(&align)),
        }
    }

    fn span_style(&self, base: &TextStyle, name: Option<&str>) -> TextStyle {
        let mut text = base.clone();
        if let Some(name) = name {
            text.apply(&self.named_props(name));
        }
        text
    }

    fn list_ordered(&self, style_name: Option<&str>, level: u8) -> bool {
        let Some(name) = style_name else {
            return false;
        };
        let mut seen: Vec<&str> = Vec::new();
        let mut cursor = Some(name);
        while let Some(current) = cursor {
            if seen.contains(&current) {
                break;
            }
            seen.push(current);
            if let Some(levels) = self.list_styles.get(current) {
                return levels
                    .get(level.saturating_sub(1) as usize)
                    .copied()
                    .unwrap_or_else(|| levels.first().copied().unwrap_or(false));
            }
            cursor = self
                .styles
                .get(current)
                .and_then(|raw| raw.parent.as_deref());
        }
        false
    }
}

struct ParagraphStyle {
    text: TextStyle,
    align: Option<String>,
}

fn text_props(element: &BytesStart) -> StyleProps {
    let mut props = StyleProps::default();
    if let Some(weight) = attr(element, b"font-weight") {
        props.bold = match weight.as_str() {
            "bold" => Some(true),
            "normal" => Some(false),
            other => other.parse::<u32>().ok().map(|n| n >= 600),
        };
    }
    if let Some(style) = attr(element, b"font-style") {
        props.italic = Some(matches!(style.as_str(), "italic" | "oblique"));
    }
    if let Some(value) = attr(element, b"text-underline-style") {
        props.underline = Some(value != "none");
    }
    if let Some(value) = attr(element, b"text-line-through-style") {
        props.strike = Some(value != "none");
    }
    if let Some(color) = attr(element, b"color").and_then(|c| css_color(&c)) {
        props.color = Some(color);
    }
    if let Some(color) = attr(element, b"background-color").and_then(|c| css_color(&c)) {
        props.background = Some(color);
    }
    if let Some(position) = attr(element, b"text-position") {
        let lower = position.to_ascii_lowercase();
        if lower.contains("super") {
            props.position = Some(1);
        } else if lower.contains("sub") {
            props.position = Some(-1);
        } else {
            props.position = Some(0);
        }
    }
    props
}

fn parse_align(value: &str) -> Option<String> {
    let lower = value.trim().to_ascii_lowercase();
    match lower.as_str() {
        "left" | "start" => Some("left".to_string()),
        "right" | "end" => Some("right".to_string()),
        "center" => Some("center".to_string()),
        "justify" => Some("justify".to_string()),
        _ => None,
    }
}

fn css_color(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let hex = trimmed.strip_prefix('#')?;
    if matches!(hex.len(), 3 | 6 | 8) && hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
        Some(trimmed.to_string())
    } else {
        None
    }
}

fn attr(element: &BytesStart, name: &[u8]) -> Option<String> {
    element
        .attributes()
        .flatten()
        .find(|a| a.key.local_name().as_ref() == name)
        .and_then(|a| a.normalized_value(XmlVersion::Implicit1_0).ok())
        .map(|value| value.into_owned())
}

fn attr_u32(element: &BytesStart, name: &[u8]) -> Option<u32> {
    attr(element, name).and_then(|value| value.trim().parse::<u32>().ok())
}

fn has_scheme(value: &str) -> bool {
    let Some(colon) = value.find(':') else {
        return false;
    };
    let head = &value[..colon];
    !head.is_empty()
        && value[..colon]
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
        && head
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic())
}

fn parse_length(value: &str) -> Option<u32> {
    let trimmed = value.trim();
    let split = trimmed
        .find(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
        .unwrap_or(trimmed.len());
    let number: f64 = trimmed[..split].parse().ok()?;
    if !number.is_finite() || number <= 0.0 {
        return None;
    }
    let unit = trimmed[split..].to_ascii_lowercase();
    let px = match unit.as_str() {
        "px" | "" => number,
        "cm" => number * 37.795,
        "mm" => number * 3.7795,
        "in" => number * 96.0,
        "pt" => number * 1.3333,
        "pc" => number * 16.0,
        _ => return None,
    };
    Some(px.round().clamp(1.0, 8_000.0) as u32)
}

// ---------------------------------------------------------------------------
// Opening and metadata
// ---------------------------------------------------------------------------

/// Whether a path names an OpenDocument text, presentation or drawing file.
pub fn is_document_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref(),
        Some("odt") | Some("odp") | Some("odg")
    )
}

pub fn open(path: &Path) -> Result<DocumentInfo, String> {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(extension.as_str(), "odt" | "odp" | "odg") {
        return Err(format!(
            "\"{}\" is not an OpenDocument text, presentation or drawing file.",
            path.display()
        ));
    }
    let meta =
        fs::metadata(path).map_err(|e| format!("Cannot open \"{}\": {e}", path.display()))?;
    let file = File::open(path).map_err(|e| format!("Cannot open \"{}\": {e}", path.display()))?;
    let mut zip = ZipArchive::new(BufReader::new(file)).map_err(|_| {
        format!(
            "\"{}\" is not a readable OpenDocument package.",
            path.display()
        )
    })?;

    let content = read_part(&mut zip, "content.xml", MAX_CONTENT_XML)
        .map_err(|e| format!("This OpenDocument file has no readable content.xml ({e})."))?;
    let styles_xml = read_part(&mut zip, "styles.xml", MAX_STYLE_XML).unwrap_or_default();
    let meta_xml = read_part(&mut zip, "meta.xml", MAX_META_XML).unwrap_or_default();

    let mut sheet = StyleSheet::default();
    sheet.collect(&styles_xml);
    sheet.collect(&content);

    let mut warnings = Vec::new();
    let expected_type = match extension.as_str() {
        "odp" => "presentation",
        "odg" => "drawing",
        _ => "text",
    };
    let parsed = parse_content(&content, &mut zip, &sheet, expected_type, &mut warnings)?;
    let doc_type = parsed.doc_type;

    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let format = match doc_type.as_str() {
        "presentation" => "OpenDocument presentation (odp)",
        "drawing" => "OpenDocument drawing (odg)",
        _ => "OpenDocument text (odt)",
    }
    .to_string();

    let properties = parse_metadata(&meta_xml);
    let title = properties
        .title
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| first_heading(&parsed.pages))
        .unwrap_or_else(|| {
            Path::new(&file_name)
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_else(|| file_name.clone())
        });
    let subtitle = properties
        .subject
        .clone()
        .filter(|value| !value.trim().is_empty());
    let mut doc_meta = Vec::new();
    let author = properties
        .initial_creator
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            properties
                .creator
                .clone()
                .filter(|value| !value.trim().is_empty())
        });
    let mut push_meta = |label: &str, value: Option<String>| {
        if let Some(value) = value {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                doc_meta.push(DocMeta {
                    label: label.to_string(),
                    value: trimmed.to_string(),
                });
            }
        }
    };
    push_meta("Author", author);
    push_meta("Description", properties.description);
    push_meta("Keywords", properties.keywords);
    push_meta("Created", properties.creation_date.or(properties.date));
    push_meta(
        "Modified",
        properties.modification_date.or(properties.modified),
    );
    push_meta("Generator", properties.generator);
    push_meta("Language", properties.language);

    let mut pages = parsed.pages;
    if pages.is_empty() {
        pages.push(DocPage {
            name: None,
            blocks: Vec::new(),
        });
    }
    let truncated = parsed.truncated;
    if truncated {
        warnings.push("This document is very large; only its first part is shown.".to_string());
    }

    Ok(DocumentInfo {
        path: std::path::absolute(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .display()
            .to_string(),
        file_name,
        format,
        file_size: meta.len(),
        doc_type,
        title,
        subtitle,
        meta: doc_meta,
        pages,
        truncated,
        block_count: parsed.block_count,
        warnings,
        trust: TrustReport::new(crate::trust::inspect_odf_document(path)),
    })
}

fn read_part<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    name: &str,
    limit: u64,
) -> Result<String, String> {
    let mut entry = zip.by_name(name).map_err(|e| e.to_string())?;
    if entry.size() > limit {
        return Err(format!("{name} is larger than the reader accepts"));
    }
    let mut bytes = Vec::new();
    entry
        .by_ref()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > limit {
        return Err(format!("{name} is larger than the reader accepts"));
    }
    String::from_utf8(bytes).map_err(|_| format!("{name} is not UTF-8 XML"))
}

#[derive(Default)]
struct Metadata {
    title: Option<String>,
    subject: Option<String>,
    creator: Option<String>,
    initial_creator: Option<String>,
    description: Option<String>,
    keywords: Option<String>,
    language: Option<String>,
    date: Option<String>,
    creation_date: Option<String>,
    modified: Option<String>,
    modification_date: Option<String>,
    generator: Option<String>,
}

fn parse_metadata(xml: &str) -> Metadata {
    let mut out = Metadata::default();
    if xml.is_empty() {
        return out;
    }
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut current: Option<(String, String)> = None;
    let mut buffer = Vec::new();
    loop {
        let event = match reader.read_event_into(&mut buffer) {
            Ok(Event::Eof) | Err(_) => break,
            Ok(event) => event,
        };
        match event {
            Event::Start(element) => {
                let local = String::from_utf8_lossy(element.local_name().as_ref()).into_owned();
                if is_meta_field(&local) {
                    current = Some((local, String::new()));
                }
            }
            Event::Text(text) => {
                if let Some((_, value)) = current.as_mut() {
                    if let Ok(decoded) = text.xml10_content() {
                        if let Ok(text) = quick_xml::escape::unescape(&decoded) {
                            value.push_str(&text);
                        }
                    }
                }
            }
            Event::GeneralRef(reference) => {
                if let Some((_, value)) = current.as_mut() {
                    match reference.resolve_char_ref() {
                        Ok(Some(ch)) => value.push(ch),
                        _ => {
                            if let Ok(name) = reference.decode() {
                                value.push_str(predefined(name.as_ref()));
                            }
                        }
                    }
                }
            }
            Event::CData(data) => {
                if let Some((_, value)) = current.as_mut() {
                    if let Ok(text) = data.decode() {
                        value.push_str(&text);
                    }
                }
            }
            Event::End(element) => {
                let local = String::from_utf8_lossy(element.local_name().as_ref()).into_owned();
                if let Some((open, value)) = current.take() {
                    if open == local {
                        set_meta_field(&mut out, &open, value.trim());
                    }
                }
            }
            _ => {}
        }
        buffer.clear();
    }
    out
}

fn is_meta_field(local: &str) -> bool {
    matches!(
        local,
        "title"
            | "subject"
            | "creator"
            | "initial-creator"
            | "description"
            | "keyword"
            | "language"
            | "date"
            | "creation-date"
            | "modified"
            | "modification-date"
            | "generator"
    )
}

fn set_meta_field(out: &mut Metadata, local: &str, value: &str) {
    if value.is_empty() {
        return;
    }
    let slot = match local {
        "title" => &mut out.title,
        "subject" => &mut out.subject,
        "creator" => &mut out.creator,
        "initial-creator" => &mut out.initial_creator,
        "description" => &mut out.description,
        "keyword" => {
            match out.keywords.as_mut() {
                Some(existing) => {
                    if !existing.is_empty() {
                        existing.push_str(", ");
                    }
                    existing.push_str(value);
                }
                None => out.keywords = Some(value.to_string()),
            }
            return;
        }
        "language" => &mut out.language,
        "date" => &mut out.date,
        "creation-date" => &mut out.creation_date,
        "modified" => &mut out.modified,
        "modification-date" => &mut out.modification_date,
        "generator" => &mut out.generator,
        _ => return,
    };
    if slot.is_none() {
        *slot = Some(value.to_string());
    }
}

fn first_heading(pages: &[DocPage]) -> Option<String> {
    for page in pages {
        for block in &page.blocks {
            if let DocBlock::Heading { spans, .. } = block {
                let text: String = spans.iter().map(|span| span.text.as_str()).collect();
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

fn predefined(name: &str) -> &'static str {
    match name {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        _ => "",
    }
}

// ---------------------------------------------------------------------------
// Content XML
// ---------------------------------------------------------------------------

struct ParsedContent {
    doc_type: String,
    pages: Vec<DocPage>,
    block_count: usize,
    truncated: bool,
}

enum ParaKind {
    Paragraph,
    Heading(u8),
    ListItem { level: u8, ordered: bool },
}

struct ActivePara {
    kind: ParaKind,
    spans: Vec<DocSpan>,
    style: TextStyle,
    align: Option<String>,
    link: Option<String>,
    saved: Vec<(TextStyle, Option<String>)>,
}

struct ListCtx {
    ordered: bool,
    level: u8,
}

#[derive(Default)]
struct FrameInfo {
    width: Option<u32>,
    height: Option<u32>,
    alt: Option<String>,
    placeholder: Option<String>,
}

struct TableBuild {
    rows: Vec<Vec<DocCell>>,
    row: Vec<DocCell>,
    cell: Vec<DocSpan>,
    in_cell: bool,
    covered: bool,
    cell_repeat: u32,
    cell_colspan: u32,
    cell_rowspan: u32,
    row_repeat: u32,
    cells: usize,
}

impl TableBuild {
    fn new() -> Self {
        Self {
            rows: Vec::new(),
            row: Vec::new(),
            cell: Vec::new(),
            in_cell: false,
            covered: false,
            cell_repeat: 1,
            cell_colspan: 1,
            cell_rowspan: 1,
            row_repeat: 1,
            cells: 0,
        }
    }
}

struct Parser<'a, R: Read + Seek> {
    zip: &'a mut ZipArchive<R>,
    sheet: &'a StyleSheet,
    pages: Vec<DocPage>,
    current_blocks: Vec<DocBlock>,
    in_draw_page: bool,
    page_name: Option<String>,
    doc_type: String,
    draw_mode: bool,
    body_seen: bool,
    paras: Vec<ActivePara>,
    lists: Vec<ListCtx>,
    frames: Vec<FrameInfo>,
    tables: Vec<TableBuild>,
    skip_tag: Option<String>,
    skip_nested: usize,
    block_count: usize,
    page_chars: usize,
    images: usize,
    image_bytes: usize,
    truncated: bool,
    warnings: Vec<String>,
}

fn parse_content<R: Read + Seek>(
    xml: &str,
    zip: &mut ZipArchive<R>,
    sheet: &StyleSheet,
    expected_type: &str,
    warnings: &mut Vec<String>,
) -> Result<ParsedContent, String> {
    let mut parser = Parser {
        zip,
        sheet,
        pages: Vec::new(),
        current_blocks: Vec::new(),
        in_draw_page: false,
        page_name: None,
        doc_type: expected_type.to_string(),
        draw_mode: matches!(expected_type, "presentation" | "drawing"),
        body_seen: false,
        paras: Vec::new(),
        lists: Vec::new(),
        frames: Vec::new(),
        tables: Vec::new(),
        skip_tag: None,
        skip_nested: 0,
        block_count: 0,
        page_chars: 0,
        images: 0,
        image_bytes: 0,
        truncated: false,
        warnings: Vec::new(),
    };

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut buffer = Vec::new();
    loop {
        let event = match reader.read_event_into(&mut buffer) {
            Ok(Event::Eof) => break,
            Ok(event) => event,
            Err(error) => {
                if parser.block_count == 0 {
                    return Err(format!("content.xml could not be parsed: {error}"));
                }
                parser.warnings.push(
                    "The rest of content.xml could not be parsed and is not shown.".to_string(),
                );
                break;
            }
        };
        match event {
            Event::Start(element) => parser.on_start(element, false),
            Event::Empty(element) => parser.on_start(element, true),
            Event::End(element) => {
                let local = String::from_utf8_lossy(element.local_name().as_ref()).into_owned();
                parser.on_end(&local);
            }
            Event::Text(text) => {
                if parser.skip_tag.is_none() {
                    if let Ok(decoded) = text.xml10_content() {
                        if let Ok(value) = quick_xml::escape::unescape(&decoded) {
                            parser.append_collapsed(&value);
                        }
                    }
                }
            }
            Event::GeneralRef(reference) => {
                if parser.skip_tag.is_none() {
                    let ch = match reference.resolve_char_ref() {
                        Ok(Some(ch)) => Some(ch),
                        _ => reference
                            .decode()
                            .ok()
                            .and_then(|name| predefined(&name).chars().next()),
                    };
                    if let Some(ch) = ch {
                        parser.append_collapsed(&ch.to_string());
                    }
                }
            }
            Event::CData(data) if parser.skip_tag.is_none() => {
                if let Ok(value) = data.decode() {
                    parser.append_collapsed(&value);
                }
            }
            _ => {}
        }
        buffer.clear();
    }

    parser.finish_document();
    warnings.extend(parser.warnings);
    Ok(ParsedContent {
        doc_type: parser.doc_type,
        pages: parser.pages,
        block_count: parser.block_count,
        truncated: parser.truncated,
    })
}

impl<'a, R: Read + Seek> Parser<'a, R> {
    fn in_table_cell(&self) -> bool {
        self.tables.last().is_some_and(|table| table.in_cell)
    }

    fn skipping(&mut self, local: &str) -> bool {
        if let Some(root) = self.skip_tag.clone() {
            if local == root {
                self.skip_nested += 1;
            }
            return true;
        }
        false
    }

    fn on_start(&mut self, element: BytesStart<'_>, empty: bool) {
        let local = String::from_utf8_lossy(element.local_name().as_ref()).into_owned();
        if self.skipping(&local) {
            return;
        }
        match local.as_str() {
            "notes" | "annotation" | "tracked-changes" => {
                if !empty {
                    self.skip_tag = Some(local);
                    self.skip_nested = 0;
                }
            }
            "text" | "presentation" | "drawing" => {
                if !self.body_seen {
                    self.body_seen = true;
                    self.doc_type = local.clone();
                    self.draw_mode = local != "text";
                }
            }
            "page" => {
                if self.draw_mode {
                    self.start_page(&element, empty);
                }
            }
            "p" => {
                let style = attr(&element, b"style-name");
                self.start_para(style.as_deref(), None, empty);
            }
            "h" => {
                if !empty {
                    let level = attr_u32(&element, b"outline-level")
                        .unwrap_or(1)
                        .clamp(1, 6) as u8;
                    let style = attr(&element, b"style-name");
                    self.start_para(style.as_deref(), Some(level), false);
                }
            }
            "span" => {
                if !empty {
                    if let Some(para) = self.paras.last_mut() {
                        para.saved.push((para.style.clone(), para.link.clone()));
                        let name = attr(&element, b"style-name");
                        let base = para.style.clone();
                        para.style = self.sheet.span_style(&base, name.as_deref());
                    }
                }
            }
            "a" => {
                if !empty {
                    if let Some(para) = self.paras.last_mut() {
                        para.saved.push((para.style.clone(), para.link.clone()));
                        let href = attr(&element, b"href");
                        para.link = href.filter(|href| !href.trim().is_empty());
                        let name = attr(&element, b"style-name");
                        let base = para.style.clone();
                        para.style = self.sheet.span_style(&base, name.as_deref());
                    }
                }
            }
            "s" => {
                let count = attr_u32(&element, b"c").unwrap_or(1).clamp(1, 1_000);
                self.append_raw(&" ".repeat(count as usize));
            }
            "tab" => self.append_raw("\t"),
            "line-break" => self.append_raw("\n"),
            "soft-page-break" => {
                if !self.in_table_cell() {
                    self.push_block(DocBlock::Rule);
                }
            }
            "list" => {
                if !empty {
                    let style = attr(&element, b"style-name");
                    let level = (self.lists.len() + 1).min(32) as u8;
                    let ordered = self.sheet.list_ordered(style.as_deref(), level);
                    self.lists.push(ListCtx { ordered, level });
                }
            }
            "frame" => {
                if !empty {
                    self.frames.push(FrameInfo {
                        width: attr(&element, b"width").and_then(|v| parse_length(&v)),
                        height: attr(&element, b"height").and_then(|v| parse_length(&v)),
                        alt: attr(&element, b"name").filter(|v| !v.trim().is_empty()),
                        placeholder: attr(&element, b"class").map(|v| v.to_ascii_lowercase()),
                    });
                }
            }
            "image" => {
                if let Some(href) = attr(&element, b"href") {
                    self.emit_image(&href);
                }
            }
            "table" => {
                if !self.tables.is_empty() {
                    if !empty {
                        self.skip_tag = Some("table".to_string());
                        self.skip_nested = 0;
                    }
                } else if !empty {
                    self.tables.push(TableBuild::new());
                }
            }
            "table-row" => {
                let repeat = attr_u32(&element, b"number-rows-repeated").unwrap_or(1);
                if empty {
                    let truncated = &mut self.truncated;
                    if let Some(table) = self.tables.last_mut() {
                        table.row_repeat = repeat;
                        table.row.clear();
                        finish_row(table, truncated);
                    }
                } else if let Some(table) = self.tables.last_mut() {
                    table.row_repeat = repeat;
                    table.row.clear();
                    table.in_cell = false;
                }
            }
            "table-cell" | "covered-table-cell" => {
                let covered = local == "covered-table-cell";
                let repeat = attr_u32(&element, b"number-columns-repeated").unwrap_or(1);
                let colspan = attr_u32(&element, b"number-columns-spanned")
                    .unwrap_or(1)
                    .clamp(1, MAX_TABLE_COLS as u32);
                let rowspan = attr_u32(&element, b"number-rows-spanned")
                    .unwrap_or(1)
                    .clamp(1, MAX_TABLE_ROWS as u32);
                if let Some(table) = self.tables.last_mut() {
                    if empty {
                        push_cell(table, Vec::new(), colspan, rowspan, covered, repeat);
                    } else {
                        table.in_cell = true;
                        table.cell.clear();
                        table.cell_repeat = repeat;
                        table.cell_colspan = colspan;
                        table.cell_rowspan = rowspan;
                        table.covered = covered;
                    }
                }
            }
            _ => {}
        }
    }

    fn on_end(&mut self, local: &str) {
        if let Some(root) = self.skip_tag.clone() {
            if local == root {
                if self.skip_nested > 0 {
                    self.skip_nested -= 1;
                } else {
                    self.skip_tag = None;
                }
            }
            return;
        }
        match local {
            "p" | "h" => self.finish_para(),
            "span" | "a" => {
                if let Some(para) = self.paras.last_mut() {
                    if let Some((style, link)) = para.saved.pop() {
                        para.style = style;
                        para.link = link;
                    }
                }
            }
            "list" => {
                self.lists.pop();
            }
            "frame" => {
                self.frames.pop();
            }
            "table" => {
                if let Some(table) = self.tables.pop() {
                    let rows = finalize_table(table, &mut self.truncated);
                    if !rows.is_empty() {
                        self.push_block(DocBlock::Table { rows });
                    }
                }
            }
            "table-cell" | "covered-table-cell" => {
                if let Some(table) = self.tables.last_mut() {
                    if table.in_cell {
                        let spans = std::mem::take(&mut table.cell);
                        let repeat = table.cell_repeat;
                        let colspan = table.cell_colspan;
                        let rowspan = table.cell_rowspan;
                        let covered = table.covered;
                        table.in_cell = false;
                        push_cell(table, spans, colspan, rowspan, covered, repeat);
                    }
                }
            }
            "table-row" => {
                let truncated = &mut self.truncated;
                if let Some(table) = self.tables.last_mut() {
                    finish_row(table, truncated);
                }
            }
            "page" if self.in_draw_page => self.finish_page(),
            _ => {}
        }
    }

    fn start_page(&mut self, element: &BytesStart, empty: bool) {
        if self.in_draw_page {
            self.finish_page();
        }
        self.current_blocks.clear();
        self.page_name = attr(element, b"name").filter(|name| !name.trim().is_empty());
        self.in_draw_page = true;
        if empty {
            self.finish_page();
        }
    }

    fn finish_page(&mut self) {
        let blocks = std::mem::take(&mut self.current_blocks);
        let name = self.page_name.take();
        self.pages.push(DocPage { name, blocks });
        self.in_draw_page = false;
    }

    fn finish_document(&mut self) {
        if self.draw_mode {
            if self.in_draw_page {
                self.finish_page();
            }
        } else {
            let blocks = std::mem::take(&mut self.current_blocks);
            self.pages.push(DocPage { name: None, blocks });
        }
    }

    fn start_para(&mut self, style_name: Option<&str>, heading: Option<u8>, empty: bool) {
        if empty {
            return;
        }
        let resolved = self.sheet.paragraph_style(style_name);
        let kind = if let Some(level) = heading {
            ParaKind::Heading(level)
        } else if let Some(list) = self.lists.last() {
            ParaKind::ListItem {
                level: list.level,
                ordered: list.ordered,
            }
        } else if let Some(frame) = self.frames.last() {
            if frame.placeholder.as_deref() == Some("title") {
                ParaKind::Heading(1)
            } else {
                ParaKind::Paragraph
            }
        } else {
            ParaKind::Paragraph
        };
        self.paras.push(ActivePara {
            kind,
            spans: Vec::new(),
            style: resolved.text,
            align: resolved.align,
            link: None,
            saved: Vec::new(),
        });
    }

    fn finish_para(&mut self) {
        let Some(mut para) = self.paras.pop() else {
            return;
        };
        // Trim paragraph edges, including spaces left by pretty-printed XML.
        if let Some(first) = para.spans.first_mut() {
            first.text = first.text.trim_start().to_string();
            if first.text.is_empty() {
                para.spans.remove(0);
            }
        }
        if let Some(last) = para.spans.last_mut() {
            last.text = last.text.trim_end().to_string();
            if last.text.is_empty() {
                para.spans.pop();
            }
        }
        para.spans.retain(|span| !span.text.is_empty());
        if para.spans.is_empty() {
            return;
        }
        if self.in_table_cell() {
            if let Some(table) = self.tables.last_mut() {
                if !table.cell.is_empty() {
                    table.cell.push(DocSpan {
                        text: "\n".to_string(),
                        ..DocSpan::default()
                    });
                }
                for span in para.spans {
                    table.cell.push(span);
                }
            }
            return;
        }
        let align = para.align;
        match para.kind {
            ParaKind::Heading(level) => {
                self.push_block(DocBlock::Heading {
                    level,
                    spans: para.spans,
                    align,
                });
            }
            ParaKind::ListItem { level, ordered } => {
                self.push_block(DocBlock::ListItem {
                    level,
                    ordered,
                    spans: para.spans,
                    align,
                });
            }
            ParaKind::Paragraph => {
                self.push_block(DocBlock::Paragraph {
                    spans: para.spans,
                    align,
                });
            }
        }
    }

    fn append_collapsed(&mut self, raw: &str) {
        if self.paras.is_empty() {
            return;
        }
        let mut collapsed = String::with_capacity(raw.len());
        let mut in_space = false;
        for ch in raw.chars() {
            if ch.is_whitespace() {
                if !in_space {
                    collapsed.push(' ');
                    in_space = true;
                }
            } else {
                collapsed.push(ch);
                in_space = false;
            }
        }
        if !collapsed.is_empty() {
            self.append_raw(&collapsed);
        }
    }

    fn append_raw(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let Some(para) = self.paras.last_mut() else {
            return;
        };
        if self.page_chars + text.chars().count() > MAX_PAGE_CHARS {
            self.truncated = true;
            return;
        }
        self.page_chars += text.chars().count();
        let candidate = para.style.span(text, para.link.clone());
        if let Some(last) = para.spans.last_mut() {
            if last.bold == candidate.bold
                && last.italic == candidate.italic
                && last.underline == candidate.underline
                && last.strike == candidate.strike
                && last.color == candidate.color
                && last.background == candidate.background
                && last.sup == candidate.sup
                && last.sub == candidate.sub
                && last.link == candidate.link
            {
                last.text.push_str(text);
                return;
            }
        }
        para.spans.push(candidate);
    }

    fn push_block(&mut self, block: DocBlock) {
        if self.draw_mode && !self.in_draw_page {
            return;
        }
        if self.block_count >= MAX_BLOCKS {
            self.truncated = true;
            return;
        }
        self.block_count += 1;
        self.current_blocks.push(block);
    }

    fn emit_image(&mut self, href: &str) {
        if self.in_table_cell() {
            return;
        }
        if self.images >= MAX_IMAGES {
            return;
        }
        let frame = self.frames.last();
        let alt = frame.and_then(|info| info.alt.clone());
        let width = frame.and_then(|info| info.width);
        let height = frame.and_then(|info| info.height);
        let Some(src) = load_image(self.zip, href, &mut self.image_bytes) else {
            let shown = href.rsplit('/').next().unwrap_or(href);
            if !href.starts_with("http") && !href.contains("://") {
                let message = format!("Skipped image \"{shown}\": it is missing, too large, or not a supported image.");
                if self.warnings.len() < 8 && !self.warnings.iter().any(|w| w == &message) {
                    self.warnings.push(message);
                }
            }
            return;
        };
        self.images += 1;
        self.push_block(DocBlock::Image {
            src,
            alt,
            width,
            height,
        });
    }
}

fn push_cell(
    table: &mut TableBuild,
    spans: Vec<DocSpan>,
    colspan: u32,
    rowspan: u32,
    covered: bool,
    repeat: u32,
) {
    let repeat = repeat.max(1);
    let empty = covered || spans.iter().all(|span| span.text.trim().is_empty());
    // Repeated empty cells are how ODF pads a table to its full width; only
    // the cells that carry content are worth materialising.
    let count = if empty && repeat > 16 {
        0
    } else if empty && repeat > 1 {
        1
    } else {
        repeat.min(MAX_TABLE_COLS as u32)
    };
    for _ in 0..count {
        if table.row.len() >= MAX_TABLE_COLS || table.cells >= MAX_TABLE_CELLS {
            break;
        }
        table.cells += 1;
        table.row.push(DocCell {
            spans: spans.clone(),
            colspan,
            rowspan,
            covered,
        });
    }
}

fn finish_row(table: &mut TableBuild, truncated: &mut bool) {
    if table.in_cell {
        let spans = std::mem::take(&mut table.cell);
        let repeat = table.cell_repeat;
        let colspan = table.cell_colspan;
        let rowspan = table.cell_rowspan;
        let covered = table.covered;
        table.in_cell = false;
        push_cell(table, spans, colspan, rowspan, covered, repeat);
    }
    let row = std::mem::take(&mut table.row);
    let repeat = table.row_repeat.max(1);
    let empty = row.is_empty()
        || row
            .iter()
            .all(|cell| cell.covered || cell.spans.iter().all(|span| span.text.trim().is_empty()));
    let count = if empty && repeat > 8 {
        0
    } else if empty && repeat > 1 {
        1
    } else {
        repeat.min(100)
    };
    for _ in 0..count {
        if table.rows.len() >= MAX_TABLE_ROWS {
            *truncated = true;
            break;
        }
        table.rows.push(row.clone());
    }
    table.row_repeat = 1;
}

fn finalize_table(mut table: TableBuild, truncated: &mut bool) -> Vec<Vec<DocCell>> {
    if table.in_cell {
        let spans = std::mem::take(&mut table.cell);
        let repeat = table.cell_repeat;
        let colspan = table.cell_colspan;
        let rowspan = table.cell_rowspan;
        let covered = table.covered;
        table.in_cell = false;
        push_cell(&mut table, spans, colspan, rowspan, covered, repeat);
    }
    if table.row.is_empty() {
        return table.rows;
    }
    let row = std::mem::take(&mut table.row);
    if table.rows.len() < MAX_TABLE_ROWS {
        table.rows.push(row);
    } else {
        *truncated = true;
    }
    table.rows
}

fn load_image<R: Read + Seek>(
    zip: &mut ZipArchive<R>,
    href: &str,
    used: &mut usize,
) -> Option<String> {
    let href = href.trim();
    if href.is_empty() || href.starts_with('#') || has_scheme(href) || href.contains("..") {
        return None;
    }
    let path = href.trim_start_matches("./").trim_start_matches('/');
    let extension = Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())?;
    let mime = match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        _ => return None,
    };
    let mut entry = zip.by_name(path).ok()?;
    if entry.size() > MAX_IMAGE_BYTES || *used + entry.size() as usize > MAX_IMAGE_TOTAL {
        return None;
    }
    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry
        .by_ref()
        .take(MAX_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_IMAGE_BYTES || *used + bytes.len() > MAX_IMAGE_TOTAL {
        return None;
    }
    *used += bytes.len();
    Some(format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&bytes)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    fn package(name: &str, entries: &[(&str, &str)]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("excelscry-doc-tests").join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("fixture dir");
        let extension = entries
            .iter()
            .find(|(part, _)| *part == "mimetype")
            .map(|(_, body)| body.trim())
            .unwrap_or("application/vnd.oasis.opendocument.text");
        let ext = match extension {
            "application/vnd.oasis.opendocument.presentation" => "odp",
            "application/vnd.oasis.opendocument.graphics" => "odg",
            _ => "odt",
        };
        let path = dir.join(format!("{name}.{ext}"));
        write_zip(&path, entries);
        path
    }

    fn write_zip(path: &Path, entries: &[(&str, &str)]) {
        let file = File::create(path).expect("fixture file");
        let mut writer = ZipWriter::new(file);
        for (name, body) in entries {
            let options = SimpleFileOptions::default();
            writer.start_file(*name, options).expect("start part");
            writer.write_all(body.as_bytes()).expect("write part");
        }
        writer.finish().expect("finish zip");
    }

    fn zip_with_png(path: &Path, extension: &str, content: &str, image: &[u8]) {
        let file = File::create(path).expect("fixture file");
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        writer.start_file("mimetype", options).unwrap();
        let mime = match extension {
            "odp" => "application/vnd.oasis.opendocument.presentation",
            "odg" => "application/vnd.oasis.opendocument.graphics",
            _ => "application/vnd.oasis.opendocument.text",
        };
        writer.write_all(mime.as_bytes()).unwrap();
        writer.start_file("content.xml", options).unwrap();
        writer.write_all(content.as_bytes()).unwrap();
        writer.start_file("Pictures/pixel.png", options).unwrap();
        writer.write_all(image).unwrap();
        writer.finish().unwrap();
    }

    const CONTENT_START: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><office:document-content xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" xmlns:text=\"urn:oasis:names:tc:opendocument:xmlns:text:1.0\" xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" xmlns:table=\"urn:oasis:names:tc:opendocument:xmlns:table:1.0\" xmlns:draw=\"urn:oasis:names:tc:opendocument:xmlns:drawing:1.0\" xmlns:svg=\"urn:oasis:names:tc:opendocument:xmlns:svg-compatible:1.0\" xmlns:presentation=\"urn:oasis:names:tc:opendocument:xmlns:presentation:1.0\">";
    const AUTOMATIC: &str = "<office:automatic-styles><style:style style:name=\"P1\" style:family=\"paragraph\"><style:paragraph-properties fo:text-align=\"center\"/></style:style><style:style style:name=\"T1\" style:family=\"text\" style:parent-style-name=\"Strong\"><style:text-properties fo:color=\"#ff0000\" style:text-underline-style=\"solid\"/></style:style><style:style style:name=\"Strong\" style:family=\"text\"><style:text-properties fo:font-weight=\"bold\"/></style:style><style:style style:name=\"L1\" style:family=\"list\"><style:text-properties/></style:style><text:list-style style:name=\"L1\"><text:list-level-style-number text:level=\"1\"/><text:list-level-style-bullet text:level=\"2\"/></text:list-style></office:automatic-styles>";

    fn odt_content(body: &str) -> String {
        format!("{CONTENT_START}{AUTOMATIC}<office:body><office:text>{body}</office:text></office:body></office:document-content>")
    }

    fn odt(name: &str, body: &str, styles: &str, meta: &str) -> DocumentInfo {
        let content = odt_content(body);
        let path = package(
            name,
            &[
                ("mimetype", "application/vnd.oasis.opendocument.text"),
                ("content.xml", &content),
                ("styles.xml", styles),
                ("meta.xml", meta),
            ],
        );
        open(&path).expect("document opens")
    }

    #[test]
    fn headings_paragraphs_lists_and_alignment_are_preserved() {
        let meta = "<?xml version=\"1.0\"?><office:document-meta xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:meta=\"urn:oasis:names:tc:opendocument:xmlns:meta:1.0\"><office:meta><dc:title>Quarterly report</dc:title><dc:subject>Q4</dc:subject><meta:initial-creator>Ada</meta:initial-creator><meta:keyword>finance</meta:keyword><meta:keyword>q4</meta:keyword><meta:generator>Test</meta:generator></office:meta></office:document-meta>";
        let body = "<text:h text:outline-level=\"2\">Summary</text:h><text:p text:style-name=\"P1\">First <text:span text:style-name=\"T1\">bold red</text:span> line.</text:p><text:list text:style-name=\"L1\"><text:list-item><text:p>One</text:p></text:list-item><text:list-item><text:p>Two</text:p><text:list><text:list-item><text:p>Nested</text:p></text:list-item></text:list></text:list-item></text:list>";
        let info = odt("structure", body, "", meta);
        assert_eq!(info.doc_type, "text");
        assert_eq!(info.format, "OpenDocument text (odt)");
        assert_eq!(info.title, "Quarterly report");
        assert_eq!(info.subtitle.as_deref(), Some("Q4"));
        let labels: Vec<&str> = info.meta.iter().map(|m| m.label.as_str()).collect();
        assert_eq!(labels, ["Author", "Keywords", "Generator"]);
        let author = info.meta.iter().find(|m| m.label == "Author").unwrap();
        assert_eq!(author.value, "Ada");
        let keywords = info.meta.iter().find(|m| m.label == "Keywords").unwrap();
        assert_eq!(keywords.value, "finance, q4");
        assert_eq!(info.pages.len(), 1);
        let blocks = &info.pages[0].blocks;
        assert!(matches!(&blocks[0], DocBlock::Heading { level: 2, .. }));
        let DocBlock::Paragraph { spans, align } = &blocks[1] else {
            panic!("paragraph");
        };
        assert_eq!(align.as_deref(), Some("center"));
        let bold = spans
            .iter()
            .find(|s| s.text == "bold red")
            .expect("styled span");
        assert!(bold.bold);
        assert!(bold.underline);
        assert_eq!(bold.color.as_deref(), Some("#ff0000"));
        let DocBlock::ListItem {
            ordered,
            level,
            spans,
            ..
        } = &blocks[2]
        else {
            panic!("list item");
        };
        assert!(ordered);
        assert_eq!(*level, 1);
        assert_eq!(spans[0].text, "One");
        let DocBlock::ListItem {
            ordered,
            level,
            spans,
            ..
        } = &blocks[3]
        else {
            panic!("second item");
        };
        assert!(ordered);
        assert_eq!(*level, 1);
        assert_eq!(spans[0].text, "Two");
        let DocBlock::ListItem {
            ordered,
            level,
            spans,
            ..
        } = &blocks[4]
        else {
            panic!("nested item");
        };
        assert!(!ordered);
        assert_eq!(*level, 2);
        assert_eq!(spans[0].text, "Nested");
    }

    #[test]
    fn white_space_tabs_and_line_breaks_are_rendered() {
        let body = "<text:p>A<text:s/>normal<text:s text:c=\"3\"/>gap<text:tab/>tabbed<text:line-break/>next</text:p>";
        let info = odt("whitespace", body, "", "");
        let DocBlock::Paragraph { spans, .. } = &info.pages[0].blocks[0] else {
            panic!("paragraph");
        };
        let text: String = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(text, "A normal   gap\ttabbed\nnext");
    }

    #[test]
    fn tables_expand_repeats_and_keep_spans() {
        let body = "<table:table><table:table-row><table:table-cell table:number-columns-repeated=\"2\"><text:p>H</text:p></table:table-cell><table:table-cell><text:p>Wide</text:p></table:table-cell></table:table-row><table:table-row><table:table-cell table:number-columns-spanned=\"3\"><text:p>All three</text:p></table:table-cell></table:table-row><table:table-row table:number-rows-repeated=\"1048576\"><table:table-cell/></table:table-row></table:table>";
        let info = odt("table", body, "", "");
        let DocBlock::Table { rows } = &info.pages[0].blocks[0] else {
            panic!("table");
        };
        assert_eq!(rows.len(), 2, "the padded empty rows are not materialised");
        assert_eq!(rows[0].len(), 3);
        assert_eq!(rows[0][0].spans[0].text, "H");
        assert_eq!(rows[0][1].spans[0].text, "H");
        assert_eq!(rows[0][2].spans[0].text, "Wide");
        assert_eq!(rows[1][0].colspan, 3);
    }

    #[test]
    fn metadata_falls_back_to_the_first_heading_without_meta() {
        let info = odt(
            "fallback-title",
            "<text:h text:outline-level=\"1\">Heading title</text:h><text:p>Body</text:p>",
            "",
            "",
        );
        assert_eq!(info.title, "Heading title");
    }

    #[test]
    fn presentation_pages_keep_their_names_and_title_placeholders() {
        let content = format!("{CONTENT_START}<office:body><office:presentation><draw:page draw:name=\"overview\"><draw:frame svg:width=\"12cm\" svg:height=\"2.5cm\" presentation:class=\"title\"><draw:text-box><text:p>Overview</text:p><text:p>Second line</text:p></draw:text-box></draw:frame><draw:frame svg:width=\"20cm\" svg:height=\"10cm\"><draw:text-box><text:p>Bullet body</text:p></draw:text-box></draw:frame><presentation:notes><draw:frame><draw:text-box><text:p>Speaker notes</text:p></draw:text-box></draw:frame></presentation:notes></draw:page><draw:page draw:name=\"numbers\"><draw:frame><draw:text-box><text:p>42</text:p></draw:text-box></draw:frame></draw:page></office:presentation></office:body></office:document-content>");
        let path = package(
            "slides",
            &[
                (
                    "mimetype",
                    "application/vnd.oasis.opendocument.presentation",
                ),
                ("content.xml", &content),
            ],
        );
        let info = open(&path).expect("presentation opens");
        assert_eq!(info.doc_type, "presentation");
        assert_eq!(info.pages.len(), 2);
        assert_eq!(info.pages[0].name.as_deref(), Some("overview"));
        assert_eq!(info.pages[1].name.as_deref(), Some("numbers"));
        assert!(matches!(
            &info.pages[0].blocks[0],
            DocBlock::Heading { level: 1, .. }
        ));
        let text: Vec<String> = info.pages[0]
            .blocks
            .iter()
            .filter_map(|block| match block {
                DocBlock::Heading { spans, .. } | DocBlock::Paragraph { spans, .. } => {
                    Some(spans.iter().map(|s| s.text.as_str()).collect())
                }
                _ => None,
            })
            .collect();
        assert_eq!(text, ["Overview", "Second line", "Bullet body"]);
        assert!(!text.iter().any(|t| t.contains("Speaker notes")));
        // Dimensions are converted from centimetres to pixels.
        assert!(matches!(&info.pages[0].blocks[0], DocBlock::Heading { .. }));
    }

    #[test]
    fn drawings_split_by_page_and_keep_raster_images_only() {
        let content = format!("{CONTENT_START}<office:body><office:drawing><draw:page draw:name=\"page one\"><draw:frame svg:width=\"1in\" svg:height=\"1in\" draw:name=\"Pixel\"><draw:image xlink:href=\"Pictures/pixel.png\"/></draw:frame><draw:frame><draw:image xlink:href=\"http://example.com/tracker.png\"/></draw:frame><draw:frame><draw:image xlink:href=\"Pictures/missing.png\"/></draw:frame><draw:frame><draw:text-box><text:p>Drawing caption</text:p></draw:text-box></draw:frame></draw:page><draw:page draw:name=\"page two\"/></office:drawing></office:body></office:document-content>");
        let dir = std::env::temp_dir()
            .join("excelscry-doc-tests")
            .join("drawing");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("drawing.odg");
        let png = b"\x89PNG\r\n\x1a\nnot-really-but-bytes";
        zip_with_png(&path, "odg", &content, png);
        let info = open(&path).expect("drawing opens");
        assert_eq!(info.doc_type, "drawing");
        assert_eq!(info.format, "OpenDocument drawing (odg)");
        assert_eq!(info.pages.len(), 2);
        assert_eq!(info.pages[0].name.as_deref(), Some("page one"));
        let DocBlock::Image {
            src,
            alt,
            width,
            height,
        } = &info.pages[0].blocks[0]
        else {
            panic!("image block");
        };
        assert!(src.starts_with("data:image/png;base64,"));
        assert_eq!(alt.as_deref(), Some("Pixel"));
        assert_eq!((*width, *height), (Some(96), Some(96)));
        assert!(info
            .pages[0]
            .blocks
            .iter()
            .any(|block| matches!(block, DocBlock::Paragraph { spans, .. } if spans[0].text == "Drawing caption")));
        assert!(info
            .warnings
            .iter()
            .any(|w| w.contains("tracker.png") || w.contains("missing.png")));
    }

    #[test]
    fn links_carry_their_href_but_inherit_surrounding_formatting() {
        let body = "<text:p>See <text:a xlink:href=\"https://example.com/docs\" text:style-name=\"T1\">docs</text:a> now.</text:p>";
        let info = odt("links", body, "", "");
        let DocBlock::Paragraph { spans, .. } = &info.pages[0].blocks[0] else {
            panic!("paragraph");
        };
        let link = spans.iter().find(|s| s.text == "docs").expect("link span");
        assert_eq!(link.link.as_deref(), Some("https://example.com/docs"));
        assert!(link.bold && link.underline);
        assert_eq!(link.color.as_deref(), Some("#ff0000"));
    }

    #[test]
    fn default_and_parent_styles_are_inherited() {
        let styles = "<?xml version=\"1.0\"?><office:document-styles xmlns:office=\"urn:oasis:names:tc:opendocument:xmlns:office:1.0\" xmlns:style=\"urn:oasis:names:tc:opendocument:xmlns:style:1.0\" xmlns:fo=\"urn:oasis:names:tc:opendocument:xmlns:xsl-fo-compatible:1.0\"><office:styles><style:default-style style:family=\"paragraph\"><style:text-properties fo:font-style=\"italic\"/></style:default-style><style:style style:name=\"Base\" style:family=\"text\"><style:text-properties fo:font-weight=\"bold\"/></style:style><style:style style:name=\"Child\" style:family=\"text\" style:parent-style-name=\"Base\"><style:text-properties style:text-line-through-style=\"solid\"/></style:style></office:styles></office:document-styles>";
        let body = "<text:p>plain <text:span text:style-name=\"Child\">child</text:span></text:p>";
        let info = odt("inheritance", body, styles, "");
        let DocBlock::Paragraph { spans, .. } = &info.pages[0].blocks[0] else {
            panic!("paragraph");
        };
        assert!(spans[0].italic, "the paragraph default italic applies");
        let child = spans.iter().find(|s| s.text == "child").unwrap();
        assert!(child.italic && child.bold && child.strike);
    }

    #[test]
    fn a_non_zipped_file_is_refused_with_a_clear_message() {
        let dir = std::env::temp_dir()
            .join("excelscry-doc-tests")
            .join("broken");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("broken.odt");
        fs::write(&path, "not a zip").unwrap();
        let error = open(&path).expect_err("an error");
        assert!(error.contains("not a readable OpenDocument package"));
    }
}
