//! Open Knowledge Format (OKF) concepts and bundles.
//!
//! An OKF bundle is a directory of Markdown files whose YAML frontmatter gives
//! each concept a `type`. Reserved `index.md` and `log.md` files describe the
//! directory and its history. Markdown is parsed here into a small node tree,
//! and YAML frontmatter into JSON values, so the front end renders both as DOM
//! nodes and never interprets markup from the file as HTML.
//!
//! Link resolution is part of reading a page: relative links are resolved from
//! the containing file, root-relative links from the bundle root, and a link
//! that lands on no page in the bundle is marked broken rather than failing
//! the open.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use serde::Serialize;
use serde_json::{Map, Number, Value};

use crate::trust::{Trust, TrustReport};

/// Larger than any hand-written concept; a concept past this is not rendered.
const MAX_PAGE_BYTES: u64 = 4 * 1024 * 1024;
/// Frontmatter is metadata, not prose, and has no reason to rival the page.
const MAX_FRONTMATTER_BYTES: usize = 256 * 1024;
/// A bundle is a body of knowledge, not a filesystem dump.
const MAX_FILES: usize = 2_000;
const MAX_DEPTH: usize = 16;
/// Bounds on what one page's Markdown can turn into.
const MAX_BLOCKS: usize = 20_000;
const MAX_TEXT_CHARS: usize = 4_000_000;
/// How much of a page is read just to describe it in the sidebar.
const SCAN_HEAD_BYTES: u64 = 512 * 1024;

/// The bundle or single concept as the reader first sees it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OkfInfo {
    pub path: String,
    pub name: String,
    pub file_name: String,
    pub format: String,
    pub file_size: u64,
    pub is_bundle: bool,
    pub title: String,
    pub description: Option<String>,
    pub okf_version: Option<String>,
    pub license: Option<String>,
    pub concepts: usize,
    pub pages: Vec<OkfPageSummary>,
    pub active: OkfPage,
    pub warnings: Vec<String>,
    pub trust: TrustReport,
}

/// One entry in the bundle's navigation.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OkfPageSummary {
    /// Bundle-relative path without `.md`.
    pub id: String,
    /// Bundle-relative path with `.md`.
    pub path: String,
    pub title: String,
    /// `concept`, `index`, `log` or `other`.
    pub kind: String,
    pub concept_type: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub missing_type: bool,
}

/// One opened Markdown page: its frontmatter, rendered body and link results.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OkfPage {
    pub id: String,
    pub path: String,
    pub title: String,
    pub kind: String,
    pub concept_type: Option<String>,
    pub frontmatter: Vec<OkfField>,
    pub has_frontmatter: bool,
    pub missing_type: bool,
    pub body: Vec<MdNode>,
    pub broken_links: Vec<String>,
    pub truncated: bool,
    pub warnings: Vec<String>,
}

/// A frontmatter key and its YAML value, normalised to JSON.
#[derive(Debug, Clone, Serialize)]
pub struct OkfField {
    pub key: String,
    pub value: Value,
}

/// What a block of Markdown is.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum MdNode {
    Paragraph {
        children: Vec<MdInline>,
    },
    Heading {
        level: u8,
        children: Vec<MdInline>,
    },
    CodeBlock {
        language: Option<String>,
        text: String,
    },
    BlockQuote {
        children: Vec<MdNode>,
    },
    List {
        ordered: bool,
        start: Option<u64>,
        items: Vec<Vec<MdNode>>,
    },
    Table {
        alignments: Vec<String>,
        head: Vec<Vec<MdInline>>,
        rows: Vec<Vec<Vec<MdInline>>>,
    },
    Rule,
    FootnoteDefinition {
        label: String,
        children: Vec<MdNode>,
    },
    HtmlBlock {
        text: String,
    },
}

/// An inline run inside a paragraph, heading, table cell or list item.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum MdInline {
    Text {
        text: String,
    },
    Code {
        text: String,
    },
    Emphasis {
        children: Vec<MdInline>,
    },
    Strong {
        children: Vec<MdInline>,
    },
    Strikethrough {
        children: Vec<MdInline>,
    },
    Link {
        destination: String,
        title: Option<String>,
        children: Vec<MdInline>,
        /// The concept ID this link opens inside the bundle, when it resolves.
        target: Option<String>,
        broken: bool,
    },
    Image {
        destination: String,
        title: Option<String>,
        alt: String,
    },
    SoftBreak,
    HardBreak,
    FootnoteRef {
        label: String,
    },
    TaskMarker {
        checked: bool,
    },
    Html {
        text: String,
    },
}

/// The open bundle, kept by the app so a page request can only name a file
/// that was found during the scan.
pub struct OpenBundle {
    root: PathBuf,
    single: Option<(PathBuf, String)>,
    known_ids: HashSet<String>,
    default_id: String,
    fallback_root: bool,
}

/// Open a single Markdown file or an OKF bundle directory.
pub fn open(path: &Path) -> Result<(OkfInfo, OpenBundle), String> {
    let meta =
        fs::metadata(path).map_err(|e| format!("Cannot open \"{}\": {e}", path.display()))?;
    if meta.is_dir() {
        open_bundle(path)
    } else if is_markdown_file(path) {
        open_single(path, &meta)
    } else {
        Err(format!(
            "\"{}\" is not a Markdown concept or an OKF bundle.",
            path.display()
        ))
    }
}

/// Read one page from the open bundle, or the one single file.
pub fn page(state: &OpenBundle, requested: Option<&str>) -> Result<OkfPage, String> {
    if let Some((path, id)) = &state.single {
        let rel = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| id.clone());
        return read_page(path, id, &rel, &state.known_ids, false);
    }

    let id = requested.unwrap_or(&state.default_id);
    if !state.known_ids.contains(id) {
        return Err(format!("\"{id}\" is not a page in this bundle."));
    }
    let path = page_path(&state.root, id)?;
    let rel = format!("{id}.md");
    read_page(&path, id, &rel, &state.known_ids, state.fallback_root)
}

/// Whether a path names a Markdown file the OKF reader can open on its own.
pub fn is_markdown_path(path: &Path) -> bool {
    is_markdown_file(path)
}

fn is_markdown_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("md") | Some("markdown")
    )
}

/// A safe concept path inside the bundle, from an ID that came from the scan.
fn page_path(root: &Path, id: &str) -> Result<PathBuf, String> {
    if id.is_empty() || id.contains('\\') || id.contains(':') {
        return Err("That page name is not part of this bundle.".to_string());
    }
    let mut path = root.to_path_buf();
    for part in id.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err("That page name is not part of this bundle.".to_string());
        }
        path.push(part);
    }
    path.set_extension("md");
    Ok(path)
}

fn absolute_display(path: &Path) -> String {
    std::path::absolute(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

fn bundle_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| absolute_display(path))
}

fn open_single(path: &Path, meta: &fs::Metadata) -> Result<(OkfInfo, OpenBundle), String> {
    let file_name = bundle_name(path);
    let id = file_name
        .strip_suffix(".markdown")
        .or_else(|| file_name.strip_suffix(".md"))
        .or_else(|| file_name.strip_suffix(".MD"))
        .or_else(|| file_name.strip_suffix(".MARKDOWN"))
        .unwrap_or(&file_name)
        .to_string();
    let mut known = HashSet::new();
    known.insert(id.clone());
    let page = read_page(path, &id, &file_name, &known, false)?;
    let is_concept = page.kind == "concept";
    let format = if is_concept {
        "OKF concept (md)".to_string()
    } else {
        "Markdown file (md)".to_string()
    };
    let warnings = page.warnings.clone();
    let summary = summary_of(&page, &id, &file_name);
    let info = OkfInfo {
        path: absolute_display(path),
        name: file_name.clone(),
        file_name,
        format,
        file_size: meta.len(),
        is_bundle: false,
        title: page.title.clone(),
        description: field_text(&page.frontmatter, "description"),
        okf_version: field_text(&page.frontmatter, "okf_version"),
        license: field_text(&page.frontmatter, "license"),
        concepts: usize::from(is_concept),
        pages: vec![summary],
        active: page,
        warnings,
        trust: trust_report(),
    };
    let state = OpenBundle {
        root: path.to_path_buf(),
        single: Some((path.to_path_buf(), id.clone())),
        known_ids: known,
        default_id: id,
        fallback_root: false,
    };
    Ok((info, state))
}

struct ScannedFile {
    id: String,
    path: String,
    title: String,
    kind: String,
    concept_type: Option<String>,
    description: Option<String>,
    tags: Vec<String>,
    missing_type: bool,
    fields: Vec<OkfField>,
    bytes: u64,
}

fn open_bundle(path: &Path) -> Result<(OkfInfo, OpenBundle), String> {
    let root = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut files = Vec::new();
    let mut warnings = Vec::new();
    let mut visited = 0usize;
    scan_dir(&root, "", 0, &mut files, &mut warnings, &mut visited);

    if files.is_empty() {
        return Err(format!(
            "\"{}\" is a folder with no Markdown files. Choose an Excel workbook, a document, or an OKF bundle folder.",
            bundle_name(path)
        ));
    }

    files.sort_by(|a, b| a.path.cmp(&b.path));
    let mut known_ids = HashSet::new();
    let mut summaries = Vec::with_capacity(files.len());
    let mut total_bytes = 0u64;
    let mut concepts = 0usize;
    for file in &files {
        known_ids.insert(file.id.clone());
        total_bytes = total_bytes.saturating_add(file.bytes);
        if file.kind == "concept" {
            concepts += 1;
        }
        summaries.push(OkfPageSummary {
            id: file.id.clone(),
            path: file.path.clone(),
            title: file.title.clone(),
            kind: file.kind.clone(),
            concept_type: file.concept_type.clone(),
            description: file.description.clone(),
            tags: file.tags.clone(),
            missing_type: file.missing_type,
        });
    }

    let root_index = files.iter().find(|file| file.id == "index");
    let title = root_index
        .and_then(|file| non_empty_string_field(&file.fields, "title"))
        .unwrap_or_else(|| bundle_name(path));
    let description =
        root_index.and_then(|file| non_empty_string_field(&file.fields, "description"));
    let okf_version = root_index.and_then(|file| field_text(&file.fields, "okf_version"));
    let license = root_index.and_then(|file| field_text(&file.fields, "license"));
    let fallback_root = okf_version
        .as_deref()
        .map(version_allows_root_fallback)
        .unwrap_or(true);

    let default_id = root_index
        .map(|file| file.id.clone())
        .or_else(|| {
            files
                .iter()
                .find(|file| file.kind == "concept")
                .map(|file| file.id.clone())
        })
        .or_else(|| files.first().map(|file| file.id.clone()))
        .expect("at least one Markdown file was scanned");

    if concepts == 0 {
        warnings.push(
            "No OKF concepts were found: a concept needs a `type` field in its frontmatter."
                .to_string(),
        );
    }

    let active = read_page(
        &page_path(&root, &default_id)?,
        &default_id,
        &format!("{default_id}.md"),
        &known_ids,
        fallback_root,
    )?;

    let info = OkfInfo {
        path: absolute_display(&root),
        name: bundle_name(path),
        file_name: bundle_name(path),
        format: "OKF bundle".to_string(),
        file_size: total_bytes,
        is_bundle: true,
        title,
        description,
        okf_version,
        license,
        concepts,
        pages: summaries,
        active,
        warnings,
        trust: trust_report(),
    };
    let state = OpenBundle {
        root,
        single: None,
        known_ids,
        default_id,
        fallback_root,
    };
    Ok((info, state))
}

fn scan_dir(
    root: &Path,
    rel_dir: &str,
    depth: usize,
    out: &mut Vec<ScannedFile>,
    warnings: &mut Vec<String>,
    visited: &mut usize,
) {
    if depth > MAX_DEPTH {
        if warnings.len() < 8 {
            warnings.push("Some folders are nested too deeply to scan.".to_string());
        }
        return;
    }
    let dir = if rel_dir.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel_dir.replace('/', std::path::MAIN_SEPARATOR_STR))
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let mut names: Vec<_> = entries.filter_map(Result::ok).collect();
    names.sort_by_key(|entry| entry.file_name());

    for entry in names {
        if *visited >= MAX_FILES {
            if warnings.len() < 8 {
                warnings.push(format!(
                    "Only the first {MAX_FILES} files in the bundle were read."
                ));
            }
            return;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let rel = if rel_dir.is_empty() {
            name.clone()
        } else {
            format!("{rel_dir}/{name}")
        };
        if file_type.is_dir() {
            if name.eq_ignore_ascii_case("node_modules") {
                continue;
            }
            scan_dir(root, &rel, depth + 1, out, warnings, visited);
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        if !name.to_ascii_lowercase().ends_with(".md") {
            continue;
        }
        *visited += 1;
        let full = root.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.len() > MAX_PAGE_BYTES {
            if warnings.len() < 8 {
                warnings.push(format!(
                    "Skipped {rel}: it is larger than {MAX_PAGE_BYTES} bytes."
                ));
            }
            continue;
        }
        let text = match read_head(&full, SCAN_HEAD_BYTES) {
            Ok(text) => text,
            Err(_) => {
                if warnings.len() < 8 {
                    warnings.push(format!("Skipped {rel}: it could not be read as UTF-8."));
                }
                continue;
            }
        };
        let id = rel[..rel.len() - 3].to_string();
        let parsed = parse_frontmatter(&text);
        let concept_type = non_empty_string_field(&parsed.fields, "type");
        let base = name.to_ascii_lowercase();
        let kind = if base == "index.md" {
            "index"
        } else if base == "log.md" {
            "log"
        } else if concept_type.is_some() {
            "concept"
        } else {
            "other"
        };
        let title = non_empty_string_field(&parsed.fields, "title").unwrap_or_else(|| {
            if kind == "index" {
                "Index".to_string()
            } else if kind == "log" {
                "Log".to_string()
            } else {
                id.rsplit('/').next().unwrap_or(&id).to_string()
            }
        });
        let description = non_empty_string_field(&parsed.fields, "description");
        let tags = tags_field(&parsed.fields);
        let missing_type = kind == "other";
        out.push(ScannedFile {
            id,
            path: rel,
            title,
            kind: kind.to_string(),
            concept_type,
            description,
            tags,
            missing_type,
            fields: parsed.fields,
            bytes: meta.len(),
        });
    }
}

/// Read the beginning of a file, enough for frontmatter and a nav summary.
fn read_head(path: &Path, limit: u64) -> Result<String, ()> {
    let file = File::open(path).map_err(|_| ())?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).map_err(|_| ())?;
    String::from_utf8(bytes).map_err(|_| ())
}

fn read_page(
    path: &Path,
    id: &str,
    rel: &str,
    known_ids: &HashSet<String>,
    fallback_root: bool,
) -> Result<OkfPage, String> {
    let meta =
        fs::metadata(path).map_err(|e| format!("Cannot open \"{}\": {e}", path.display()))?;
    if meta.len() > MAX_PAGE_BYTES {
        return Err(format!("\"{rel}\" is too large to open in ExcelScry."));
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_PAGE_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|e| format!("Cannot read \"{}\": {e}", path.display()))?;
    if bytes.len() as u64 > MAX_PAGE_BYTES {
        return Err(format!("\"{rel}\" is too large to open in ExcelScry."));
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("\"{rel}\" is not UTF-8 text, so it cannot be read as Markdown."))?;
    let normalized = normalize_newlines(text.strip_prefix('\u{feff}').unwrap_or(&text));

    let parsed = parse_frontmatter(&normalized);
    let concept_type = non_empty_string_field(&parsed.fields, "type");
    let base = rel.rsplit('/').next().unwrap_or(rel).to_ascii_lowercase();
    let kind = if base == "index.md" || base == "index.markdown" {
        "index"
    } else if base == "log.md" || base == "log.markdown" {
        "log"
    } else if concept_type.is_some() {
        "concept"
    } else {
        "other"
    };
    let missing_type = kind == "other";
    let title = non_empty_string_field(&parsed.fields, "title").unwrap_or_else(|| {
        if kind == "index" {
            "Index".to_string()
        } else if kind == "log" {
            "Log".to_string()
        } else {
            id.rsplit('/').next().unwrap_or(id).to_string()
        }
    });

    let mut warnings = parsed.warnings;
    if missing_type {
        let message = "This file has no required `type` field, so it is not an OKF concept.";
        if !warnings.iter().any(|w| w == message) {
            warnings.push(message.to_string());
        }
    }

    let (mut body, truncated) = parse_markdown(&parsed.body);
    let mut broken_links = Vec::new();
    let ctx = LinkContext {
        current_id: id,
        known_ids,
        fallback_root,
    };
    resolve_links(&mut body, &ctx, &mut broken_links);
    if truncated {
        warnings.push("This concept is very long; only its first part is shown.".to_string());
    }

    Ok(OkfPage {
        id: id.to_string(),
        path: rel.to_string(),
        title,
        kind: kind.to_string(),
        concept_type,
        frontmatter: parsed.fields,
        has_frontmatter: parsed.has_frontmatter,
        missing_type,
        body,
        broken_links,
        truncated,
        warnings,
    })
}

fn summary_of(page: &OkfPage, id: &str, rel: &str) -> OkfPageSummary {
    OkfPageSummary {
        id: id.to_string(),
        path: rel.to_string(),
        title: page.title.clone(),
        kind: page.kind.clone(),
        concept_type: page.concept_type.clone(),
        description: non_empty_string_field(&page.frontmatter, "description"),
        tags: tags_field(&page.frontmatter),
        missing_type: page.missing_type,
    }
}

fn normalize_newlines(text: &str) -> String {
    if !text.contains('\r') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

struct ParsedFrontmatter {
    fields: Vec<OkfField>,
    has_frontmatter: bool,
    body: String,
    warnings: Vec<String>,
}

fn parse_frontmatter(text: &str) -> ParsedFrontmatter {
    let lines: Vec<&str> = text.split('\n').collect();
    let no_frontmatter = || ParsedFrontmatter {
        fields: Vec::new(),
        has_frontmatter: false,
        body: text.to_string(),
        warnings: Vec::new(),
    };
    if lines.first().map(|line| line.trim_end()).unwrap_or("") != "---" {
        return no_frontmatter();
    }
    let close = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| {
            let trimmed = line.trim_end();
            trimmed == "---" || trimmed == "..."
        })
        .map(|(index, _)| index);
    let Some(close) = close else {
        let mut parsed = no_frontmatter();
        parsed.warnings.push(
            "Frontmatter is not closed with `---`; it was shown as part of the body.".to_string(),
        );
        return parsed;
    };

    let yaml_len: usize = lines[1..close].iter().map(|line| line.len() + 1).sum();
    if yaml_len > MAX_FRONTMATTER_BYTES {
        let mut parsed = no_frontmatter();
        parsed
            .warnings
            .push("Frontmatter is too large to read; the body is shown without it.".to_string());
        return parsed;
    }
    let yaml = lines[1..close].join("\n");
    let body = lines[close + 1..].join("\n");
    let mut warnings = Vec::new();
    let fields = if yaml.trim().is_empty() {
        Vec::new()
    } else {
        match serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&yaml) {
            Ok(value) => match yaml_to_json(value) {
                Value::Object(map) => map
                    .into_iter()
                    .map(|(key, value)| OkfField { key, value })
                    .collect(),
                Value::Null => Vec::new(),
                other => {
                    warnings.push(format!(
                        "Frontmatter is not a YAML mapping (found {}); it was not read as metadata.",
                        json_kind(&other)
                    ));
                    Vec::new()
                }
            },
            Err(error) => {
                let first = error.to_string();
                let first_line = first.lines().next().unwrap_or("invalid YAML");
                warnings.push(format!("Frontmatter is not valid YAML: {first_line}"));
                Vec::new()
            }
        }
    };

    ParsedFrontmatter {
        fields,
        has_frontmatter: true,
        body,
        warnings,
    }
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "nothing",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "text",
        Value::Array(_) => "a list",
        Value::Object(_) => "a mapping",
    }
}

fn yaml_to_json(value: serde_yaml_ng::Value) -> Value {
    use serde_yaml_ng::Value as Yaml;
    match value {
        Yaml::Null => Value::Null,
        Yaml::Bool(value) => Value::Bool(value),
        Yaml::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Value::Number(Number::from(integer))
            } else if let Some(unsigned) = number.as_u64() {
                Value::Number(Number::from(unsigned))
            } else if let Some(float) = number.as_f64() {
                Number::from_f64(float)
                    .map(Value::Number)
                    .unwrap_or_else(|| Value::String(number.to_string()))
            } else {
                Value::String(number.to_string())
            }
        }
        Yaml::String(value) => Value::String(value),
        Yaml::Sequence(items) => Value::Array(items.into_iter().map(yaml_to_json).collect()),
        Yaml::Mapping(mapping) => {
            let mut out = Map::new();
            for (key, value) in mapping {
                let key = match yaml_to_json(key) {
                    Value::String(text) => text,
                    other => stringify_scalar(&other),
                };
                out.insert(key, yaml_to_json(value));
            }
            Value::Object(out)
        }
        Yaml::Tagged(tagged) => yaml_to_json(tagged.value),
    }
}

fn stringify_scalar(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

fn field_text(fields: &[OkfField], key: &str) -> Option<String> {
    let field = fields.iter().find(|field| field.key == key)?;
    match &field.value {
        Value::String(text) => Some(text.clone()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn non_empty_string_field(fields: &[OkfField], key: &str) -> Option<String> {
    field_text(fields, key).and_then(|text| {
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

fn tags_field(fields: &[OkfField]) -> Vec<String> {
    let Some(field) = fields.iter().find(|field| field.key == "tags") else {
        return Vec::new();
    };
    match &field.value {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_string()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .take(64)
            .collect(),
        Value::String(text) if !text.trim().is_empty() => text
            .split(',')
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .take(64)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn version_allows_root_fallback(version: &str) -> bool {
    let trimmed = version.trim().trim_start_matches('v');
    let mut parts = trimmed.split('.');
    let major: u32 = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor: u32 = parts
        .next()
        .and_then(|p| p.trim_matches(|c: char| !c.is_ascii_digit()).parse().ok())
        .unwrap_or(0);
    (major, minor) <= (0, 2)
}

fn trust_report() -> TrustReport {
    // Markdown has no package to execute; links in prose are shown, not
    // treated as workbook-style external data links.
    TrustReport::new(Trust {
        macros: Some(false),
        external_links: None,
        connections: Some(false),
        embedded_objects: Some(0),
        activex: Some(false),
    })
}

// ---------------------------------------------------------------------------
// Markdown
// ---------------------------------------------------------------------------

enum InlineKind {
    Paragraph,
    Heading(u8),
    Emphasis,
    Strong,
    Strikethrough,
    Link {
        destination: String,
        title: Option<String>,
    },
    Image {
        destination: String,
        title: Option<String>,
    },
}

enum BlockKind {
    Quote,
    Footnote(String),
}

enum Frame {
    Root {
        nodes: Vec<MdNode>,
    },
    Blocks {
        kind: BlockKind,
        nodes: Vec<MdNode>,
    },
    Inline {
        kind: InlineKind,
        children: Vec<MdInline>,
    },
    Code {
        language: Option<String>,
        text: String,
    },
    List {
        ordered: bool,
        start: Option<u64>,
        items: Vec<Vec<MdNode>>,
    },
    Item {
        nodes: Vec<MdNode>,
    },
    Table {
        alignments: Vec<String>,
        head: Vec<Vec<MdInline>>,
        rows: Vec<Vec<Vec<MdInline>>>,
        in_head: bool,
        row: Vec<Vec<MdInline>>,
        cell: Vec<MdInline>,
    },
}

struct Builder {
    frames: Vec<Frame>,
    blocks: usize,
    chars: usize,
    truncated: bool,
}

fn parse_markdown(text: &str) -> (Vec<MdNode>, bool) {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    let mut builder = Builder {
        frames: vec![Frame::Root { nodes: Vec::new() }],
        blocks: 0,
        chars: 0,
        truncated: false,
    };
    for event in Parser::new_ext(text, options) {
        if builder.truncated {
            break;
        }
        builder.event(event);
    }
    (builder.finish(), builder.truncated)
}

impl Builder {
    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => {
                let text = text.to_string();
                if self.in_code() {
                    self.code_text(&text);
                } else {
                    self.inline(MdInline::Text { text });
                }
            }
            Event::Code(text) => self.inline(MdInline::Code {
                text: text.to_string(),
            }),
            Event::InlineMath(text) | Event::DisplayMath(text) => {
                self.inline(MdInline::Code {
                    text: text.to_string(),
                });
            }
            Event::Html(text) => {
                let text = text.to_string();
                if self.in_inline() {
                    self.inline(MdInline::Html { text });
                } else {
                    self.node(MdNode::HtmlBlock { text });
                }
            }
            Event::InlineHtml(text) => {
                self.inline(MdInline::Html {
                    text: text.to_string(),
                });
            }
            Event::FootnoteReference(label) => {
                self.inline(MdInline::FootnoteRef {
                    label: label.to_string(),
                });
            }
            Event::SoftBreak => self.inline(MdInline::SoftBreak),
            Event::HardBreak => self.inline(MdInline::HardBreak),
            Event::Rule => self.node(MdNode::Rule),
            Event::TaskListMarker(checked) => self.inline(MdInline::TaskMarker { checked }),
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => self.frames.push(Frame::Inline {
                kind: InlineKind::Paragraph,
                children: Vec::new(),
            }),
            Tag::Heading { level, .. } => self.frames.push(Frame::Inline {
                kind: InlineKind::Heading(heading_level(level)),
                children: Vec::new(),
            }),
            Tag::BlockQuote(_) => self.frames.push(Frame::Blocks {
                kind: BlockKind::Quote,
                nodes: Vec::new(),
            }),
            Tag::CodeBlock(kind) => {
                let language = match kind {
                    CodeBlockKind::Fenced(info) => {
                        let tag = info.split_whitespace().next().unwrap_or("");
                        (!tag.is_empty()).then(|| tag.to_string())
                    }
                    CodeBlockKind::Indented => None,
                };
                self.frames.push(Frame::Code {
                    language,
                    text: String::new(),
                });
            }
            Tag::List(start) => self.frames.push(Frame::List {
                ordered: start.is_some(),
                start,
                items: Vec::new(),
            }),
            Tag::Item => self.frames.push(Frame::Item { nodes: Vec::new() }),
            Tag::FootnoteDefinition(label) => self.frames.push(Frame::Blocks {
                kind: BlockKind::Footnote(label.to_string()),
                nodes: Vec::new(),
            }),
            Tag::Table(alignments) => self.frames.push(Frame::Table {
                alignments: alignments.into_iter().map(alignment_name).collect(),
                head: Vec::new(),
                rows: Vec::new(),
                in_head: false,
                row: Vec::new(),
                cell: Vec::new(),
            }),
            Tag::TableHead => self.table_mut(|frame| {
                if let Frame::Table { in_head, .. } = frame {
                    *in_head = true;
                }
            }),
            Tag::TableRow => self.table_mut(|frame| {
                if let Frame::Table { row, .. } = frame {
                    *row = Vec::new();
                }
            }),
            Tag::TableCell => self.table_mut(|frame| {
                if let Frame::Table { cell, .. } = frame {
                    *cell = Vec::new();
                }
            }),
            Tag::Emphasis => self.frames.push(Frame::Inline {
                kind: InlineKind::Emphasis,
                children: Vec::new(),
            }),
            Tag::Strong => self.frames.push(Frame::Inline {
                kind: InlineKind::Strong,
                children: Vec::new(),
            }),
            Tag::Strikethrough => self.frames.push(Frame::Inline {
                kind: InlineKind::Strikethrough,
                children: Vec::new(),
            }),
            Tag::Link {
                dest_url, title, ..
            } => self.frames.push(Frame::Inline {
                kind: InlineKind::Link {
                    destination: dest_url.to_string(),
                    title: (!title.is_empty()).then(|| title.to_string()),
                },
                children: Vec::new(),
            }),
            Tag::Image {
                dest_url, title, ..
            } => self.frames.push(Frame::Inline {
                kind: InlineKind::Image {
                    destination: dest_url.to_string(),
                    title: (!title.is_empty()).then(|| title.to_string()),
                },
                children: Vec::new(),
            }),
            // HTML blocks are shown as text; their content arrives as Event::Html.
            Tag::HtmlBlock
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::Superscript
            | Tag::Subscript
            | Tag::MetadataBlock(_) => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.finish_inline(|children| MdNode::Paragraph { children }),
            TagEnd::Heading(_) => self.finish_heading(),
            TagEnd::BlockQuote(_) => self.finish_blocks(|kind, children| match kind {
                BlockKind::Quote => Some(MdNode::BlockQuote { children }),
                BlockKind::Footnote(label) => Some(MdNode::FootnoteDefinition { label, children }),
            }),
            TagEnd::CodeBlock => self.finish_code(),
            TagEnd::List(_) => self.finish_list(),
            TagEnd::Item => self.finish_item(),
            TagEnd::FootnoteDefinition => self.finish_blocks(|kind, children| match kind {
                BlockKind::Footnote(label) => Some(MdNode::FootnoteDefinition { label, children }),
                BlockKind::Quote => None,
            }),
            TagEnd::Table => self.finish_table(),
            TagEnd::TableHead => self.table_mut(|frame| {
                if let Frame::Table { in_head, .. } = frame {
                    *in_head = false;
                }
            }),
            TagEnd::TableRow => self.finish_table_row(),
            TagEnd::TableCell => self.finish_table_cell(),
            TagEnd::Emphasis => self.finish_inline_wrap(|children| MdInline::Emphasis { children }),
            TagEnd::Strong => self.finish_inline_wrap(|children| MdInline::Strong { children }),
            TagEnd::Strikethrough => {
                self.finish_inline_wrap(|children| MdInline::Strikethrough { children })
            }
            TagEnd::Link => self.finish_link(),
            TagEnd::Image => self.finish_image(),
            TagEnd::HtmlBlock
            | TagEnd::DefinitionList
            | TagEnd::DefinitionListTitle
            | TagEnd::DefinitionListDefinition
            | TagEnd::Superscript
            | TagEnd::Subscript
            | TagEnd::MetadataBlock(_) => {}
        }
    }

    fn in_code(&self) -> bool {
        matches!(self.frames.last(), Some(Frame::Code { .. }))
    }

    fn in_inline(&self) -> bool {
        matches!(self.frames.last(), Some(Frame::Inline { .. }))
    }

    fn code_text(&mut self, text: &str) {
        let added = text.chars().count();
        if self.chars + added > MAX_TEXT_CHARS {
            self.truncated = true;
            return;
        }
        self.chars += added;
        if let Some(Frame::Code { text: body, .. }) = self.frames.last_mut() {
            body.push_str(text);
        }
    }

    fn table_mut(&mut self, f: impl FnOnce(&mut Frame)) {
        for frame in self.frames.iter_mut().rev() {
            if matches!(frame, Frame::Table { .. }) {
                f(frame);
                return;
            }
        }
    }

    fn inline(&mut self, inline: MdInline) {
        if let Some(Frame::Inline { children, .. }) = self.frames.last_mut() {
            children.push(inline);
            return;
        }
        if let Some(Frame::Table { cell, .. }) = self.frames.last_mut() {
            cell.push(inline);
            return;
        }
        let added = inline_text_len(&inline);
        if self.chars + added > MAX_TEXT_CHARS {
            self.truncated = true;
            return;
        }
        self.chars += added;
        // A tight list or an HTML-heavy fragment can emit inline events
        // without a paragraph wrapper; they still belong to a paragraph.
        let target = match self.frames.last_mut() {
            Some(Frame::Item { nodes })
            | Some(Frame::Blocks { nodes, .. })
            | Some(Frame::Root { nodes }) => Some(nodes),
            _ => None,
        };
        if let Some(nodes) = target {
            if let Some(MdNode::Paragraph { children }) = nodes.last_mut() {
                children.push(inline);
            } else {
                nodes.push(MdNode::Paragraph {
                    children: vec![inline],
                });
            }
        }
    }

    fn node(&mut self, node: MdNode) {
        if self.blocks >= MAX_BLOCKS {
            self.truncated = true;
            return;
        }
        self.blocks += 1;
        match self.frames.last_mut() {
            Some(Frame::Root { nodes })
            | Some(Frame::Blocks { nodes, .. })
            | Some(Frame::Item { nodes }) => nodes.push(node),
            _ => {}
        }
    }

    fn finish_inline(&mut self, make: impl FnOnce(Vec<MdInline>) -> MdNode) {
        let Some(Frame::Inline { children, .. }) = self.frames.pop() else {
            return;
        };
        self.node(make(children));
    }

    fn finish_inline_wrap(&mut self, make: impl FnOnce(Vec<MdInline>) -> MdInline) {
        let Some(Frame::Inline { children, .. }) = self.frames.pop() else {
            return;
        };
        let inline = make(children);
        self.inline(inline);
    }

    fn finish_inline_kind(&mut self) -> Option<(InlineKind, Vec<MdInline>)> {
        match self.frames.pop() {
            Some(Frame::Inline { kind, children }) => Some((kind, children)),
            _ => None,
        }
    }

    fn finish_heading(&mut self) {
        let Some((kind, children)) = self.finish_inline_kind() else {
            return;
        };
        if let InlineKind::Heading(level) = kind {
            self.node(MdNode::Heading { level, children });
        }
    }

    fn finish_blocks(&mut self, make: impl FnOnce(BlockKind, Vec<MdNode>) -> Option<MdNode>) {
        let Some(Frame::Blocks { kind, nodes }) = self.frames.pop() else {
            return;
        };
        if let Some(node) = make(kind, nodes) {
            self.node(node);
        }
    }

    fn finish_code(&mut self) {
        let Some(Frame::Code { language, text }) = self.frames.pop() else {
            return;
        };
        self.node(MdNode::CodeBlock { language, text });
    }

    fn finish_item(&mut self) {
        let Some(Frame::Item { nodes }) = self.frames.pop() else {
            return;
        };
        if let Some(Frame::List { items, .. }) = self.frames.last_mut() {
            items.push(nodes);
        }
    }

    fn finish_list(&mut self) {
        let Some(Frame::List {
            ordered,
            start,
            items,
        }) = self.frames.pop()
        else {
            return;
        };
        self.node(MdNode::List {
            ordered,
            start,
            items,
        });
    }

    fn finish_table_cell(&mut self) {
        for frame in self.frames.iter_mut().rev() {
            if let Frame::Table { row, cell, .. } = frame {
                let content = std::mem::take(cell);
                row.push(content);
                return;
            }
        }
    }

    fn finish_table_row(&mut self) {
        for frame in self.frames.iter_mut().rev() {
            if let Frame::Table {
                head,
                rows,
                in_head,
                row,
                ..
            } = frame
            {
                let done = std::mem::take(row);
                if *in_head {
                    *head = done;
                } else {
                    rows.push(done);
                }
                return;
            }
        }
    }

    fn finish_table(&mut self) {
        let Some(Frame::Table {
            alignments,
            head,
            mut rows,
            ..
        }) = self.frames.pop()
        else {
            return;
        };
        let columns = head
            .len()
            .max(rows.iter().map(Vec::len).max().unwrap_or(0))
            .max(alignments.len());
        let mut head = head;
        head.resize_with(columns, Vec::new);
        for row in &mut rows {
            row.resize_with(columns, Vec::new);
        }
        self.node(MdNode::Table {
            alignments,
            head,
            rows,
        });
    }

    fn finish_link(&mut self) {
        let Some((kind, children)) = self.finish_inline_kind() else {
            return;
        };
        if let InlineKind::Link { destination, title } = kind {
            self.inline(MdInline::Link {
                destination,
                title,
                children,
                target: None,
                broken: false,
            });
        }
    }

    fn finish_image(&mut self) {
        let Some((kind, children)) = self.finish_inline_kind() else {
            return;
        };
        if let InlineKind::Image { destination, title } = kind {
            let alt = plain_inline_text(&children);
            self.inline(MdInline::Image {
                destination,
                title,
                alt,
            });
        }
    }

    fn finish(&mut self) -> Vec<MdNode> {
        match self.frames.remove(0) {
            Frame::Root { nodes } => nodes,
            _ => Vec::new(),
        }
    }
}

fn inline_text_len(inline: &MdInline) -> usize {
    match inline {
        MdInline::Text { text } | MdInline::Code { text } | MdInline::Html { text } => {
            text.chars().count()
        }
        _ => 0,
    }
}

fn heading_level(level: pulldown_cmark::HeadingLevel) -> u8 {
    use pulldown_cmark::HeadingLevel::*;
    match level {
        H1 => 1,
        H2 => 2,
        H3 => 3,
        H4 => 4,
        H5 => 5,
        H6 => 6,
    }
}

fn alignment_name(alignment: Alignment) -> String {
    match alignment {
        Alignment::None => "none",
        Alignment::Left => "left",
        Alignment::Center => "center",
        Alignment::Right => "right",
    }
    .to_string()
}

fn plain_inline_text(children: &[MdInline]) -> String {
    let mut out = String::new();
    for child in children {
        match child {
            MdInline::Text { text } | MdInline::Code { text } | MdInline::Html { text } => {
                out.push_str(text)
            }
            MdInline::Emphasis { children }
            | MdInline::Strong { children }
            | MdInline::Strikethrough { children } => out.push_str(&plain_inline_text(children)),
            MdInline::Link { children, .. } => out.push_str(&plain_inline_text(children)),
            MdInline::SoftBreak | MdInline::HardBreak => out.push(' '),
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Link resolution
// ---------------------------------------------------------------------------

struct LinkContext<'a> {
    current_id: &'a str,
    known_ids: &'a HashSet<String>,
    fallback_root: bool,
}

enum Resolved {
    External,
    Anchor,
    Page(String),
    Broken,
}

fn resolve_links(nodes: &mut [MdNode], ctx: &LinkContext<'_>, broken: &mut Vec<String>) {
    for node in nodes {
        match node {
            MdNode::Paragraph { children } | MdNode::Heading { children, .. } => {
                resolve_inlines(children, ctx, broken);
            }
            MdNode::BlockQuote { children } | MdNode::FootnoteDefinition { children, .. } => {
                resolve_links(children, ctx, broken);
            }
            MdNode::List { items, .. } => {
                for item in items {
                    resolve_links(item, ctx, broken);
                }
            }
            MdNode::Table { head, rows, .. } => {
                for cell in head {
                    resolve_inlines(cell, ctx, broken);
                }
                for row in rows {
                    for cell in row {
                        resolve_inlines(cell, ctx, broken);
                    }
                }
            }
            MdNode::CodeBlock { .. } | MdNode::Rule | MdNode::HtmlBlock { .. } => {}
        }
    }
}

fn resolve_inlines(children: &mut [MdInline], ctx: &LinkContext<'_>, broken: &mut Vec<String>) {
    for inline in children {
        match inline {
            MdInline::Link {
                destination,
                target,
                broken: is_broken,
                children,
                ..
            } => {
                resolve_inlines(children, ctx, broken);
                match resolve_destination(destination, ctx) {
                    Resolved::External | Resolved::Anchor => {}
                    Resolved::Page(id) => *target = Some(id),
                    Resolved::Broken => {
                        *is_broken = true;
                        if !broken.iter().any(|item| item == destination) {
                            broken.push(destination.clone());
                        }
                    }
                }
            }
            MdInline::Emphasis { children }
            | MdInline::Strong { children }
            | MdInline::Strikethrough { children } => resolve_inlines(children, ctx, broken),
            _ => {}
        }
    }
}

fn has_scheme(destination: &str) -> bool {
    let Some(colon) = destination.find(':') else {
        return false;
    };
    let head = &destination[..colon];
    if head.is_empty() || destination[..colon].contains(['/', '\\', '?', '#']) {
        return false;
    }
    let mut chars = head.chars();
    chars.next().is_some_and(|ch| ch.is_ascii_alphabetic())
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
}

fn resolve_destination(destination: &str, ctx: &LinkContext<'_>) -> Resolved {
    let dest = destination.trim();
    if dest.is_empty() {
        return Resolved::Anchor;
    }
    if dest.starts_with('#') {
        return Resolved::Anchor;
    }
    if has_scheme(dest) || dest.starts_with("//") {
        return Resolved::External;
    }
    let path_part = dest
        .split(['#', '?'])
        .next()
        .unwrap_or(dest)
        .replace('\\', "/");
    let path_part = percent_decode(&path_part);

    let root_relative = path_part.starts_with('/');
    let direct = if root_relative {
        normalize_relative(&path_part)
    } else {
        let base = ctx
            .current_id
            .rsplit_once('/')
            .map(|(dir, _)| dir)
            .unwrap_or("");
        let joined = if base.is_empty() {
            path_part.clone()
        } else {
            format!("{base}/{path_part}")
        };
        normalize_relative(&joined)
    };

    if let Some(id) = direct
        .as_deref()
        .and_then(|candidate| match_candidate(candidate, ctx.known_ids))
    {
        return Resolved::Page(id);
    }

    // Bundles written for OKF <= 0.2, or with no declared version, may use a
    // root-relative path without the leading slash; retry that reading before
    // calling the link broken.
    if ctx.fallback_root && !root_relative {
        if let Some(id) = normalize_relative(&path_part)
            .as_deref()
            .and_then(|candidate| match_candidate(candidate, ctx.known_ids))
        {
            return Resolved::Page(id);
        }
    }
    Resolved::Broken
}

fn normalize_relative(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn match_candidate(candidate: &str, known: &HashSet<String>) -> Option<String> {
    let trimmed = candidate.trim_start_matches('/');
    let mut base = trimmed;
    if let Some(stripped) = trimmed.strip_suffix(".md") {
        base = stripped;
    }
    if !base.is_empty() && known.contains(base) {
        return Some(base.to_string());
    }
    let index = if base.is_empty() {
        "index".to_string()
    } else {
        format!("{base}/index")
    };
    known.contains(&index).then_some(index)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            };
            if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((high << 4) | low);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("excelscry-okf-tests").join(name);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("a directory for the fixture");
        dir
    }

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        let mut file = File::create(path).expect("fixture file");
        file.write_all(text.as_bytes()).expect("write fixture");
    }

    fn concept(type_name: Option<&str>, title: &str, body: &str) -> String {
        let kind = type_name
            .map(|t| format!("type: {t}\n"))
            .unwrap_or_default();
        format!("---\n{kind}title: {title}\n---\n\n{body}")
    }

    fn bundle(name: &str) -> PathBuf {
        let root = dir(name);
        write(
            &root.join("index.md"),
            "---\nokf_version: \"0.3\"\ntitle: Test Bundle\ndescription: A test graph\n---\n\n# Test Bundle\n\nRead [Orders](tables/orders.md).\n",
        );
        write(
            &root.join("tables/orders.md"),
            &concept(
                Some("Metric"),
                "Orders",
                "# Orders\n\nThe [customers](/people/customers.md) are **important**.\n\nSee [missing](missing.md) and [up](../index.md).\n\n| Region | Units |\n| --- | ---: |\n| North | 12 |\n",
            ),
        );
        write(
            &root.join("people/customers.md"),
            &concept(
                Some("Person"),
                "Customers",
                "A [relative](../tables/orders.md#row) link.\n",
            ),
        );
        write(
            &root.join("log.md"),
            "## 2026-12-24\n\n- Created [orders](tables/orders.md).\n",
        );
        write(&root.join("notes.md"), "# A note without a type\n");
        root
    }

    #[test]
    fn a_bundle_lists_concepts_reserved_pages_and_other_markdown() {
        let root = bundle("listing");
        let (info, state) = open(&root).expect("bundle opens");
        assert!(info.is_bundle);
        assert_eq!(info.title, "Test Bundle");
        assert_eq!(info.description.as_deref(), Some("A test graph"));
        assert_eq!(info.okf_version.as_deref(), Some("0.3"));
        assert_eq!(info.concepts, 2);
        assert_eq!(info.active.id, "index");
        let kinds: Vec<(&str, &str)> = info
            .pages
            .iter()
            .map(|page| (page.id.as_str(), page.kind.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [
                ("index", "index"),
                ("log", "log"),
                ("notes", "other"),
                ("people/customers", "concept"),
                ("tables/orders", "concept"),
            ]
        );
        let note = info.pages.iter().find(|page| page.id == "notes").unwrap();
        assert!(note.missing_type);
        assert!(!info.warnings.iter().any(|w| w.contains("No OKF concepts")));
        // The reserved log is not counted as a concept even though it has none.
        let orders = page(&state, Some("tables/orders")).expect("concept page");
        assert_eq!(orders.kind, "concept");
        assert_eq!(orders.concept_type.as_deref(), Some("Metric"));
        assert!(!orders.missing_type);
        assert!(!orders.warnings.iter().any(|w| w.contains("type")));
        assert_eq!(orders.title, "Orders");
        assert_eq!(orders.broken_links, vec!["missing.md"]);
    }

    #[test]
    fn relative_absolute_and_parent_links_resolve_to_concept_ids() {
        let root = bundle("links");
        let (_info, state) = open(&root).expect("bundle opens");

        let orders = page(&state, Some("tables/orders")).expect("orders");
        let mut targets = Vec::new();
        collect_link_targets(&orders.body, &mut targets);
        assert!(targets.contains(&Some("people/customers".to_string())));
        assert!(targets.contains(&Some("index".to_string())));
        // The relative link to the customers concept has no `.md` suffix and
        // still resolves; the root-relative one resolves from the root.
        let customers = page(&state, Some("people/customers")).expect("customers");
        let mut targets = Vec::new();
        collect_link_targets(&customers.body, &mut targets);
        assert_eq!(targets, vec![Some("tables/orders".to_string())]);
        assert!(customers.broken_links.is_empty());
    }

    fn collect_link_targets(nodes: &[MdNode], out: &mut Vec<Option<String>>) {
        for node in nodes {
            match node {
                MdNode::Paragraph { children } | MdNode::Heading { children, .. } => {
                    collect_inline_targets(children, out);
                }
                MdNode::BlockQuote { children } | MdNode::FootnoteDefinition { children, .. } => {
                    collect_link_targets(children, out);
                }
                MdNode::List { items, .. } => {
                    for item in items {
                        collect_link_targets(item, out);
                    }
                }
                MdNode::Table { head, rows, .. } => {
                    for cell in head {
                        collect_inline_targets(cell, out);
                    }
                    for row in rows {
                        for cell in row {
                            collect_inline_targets(cell, out);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn collect_inline_targets(inlines: &[MdInline], out: &mut Vec<Option<String>>) {
        for inline in inlines {
            match inline {
                MdInline::Link {
                    target, children, ..
                } => {
                    out.push(target.clone());
                    collect_inline_targets(children, out);
                }
                MdInline::Emphasis { children }
                | MdInline::Strong { children }
                | MdInline::Strikethrough { children } => collect_inline_targets(children, out),
                _ => {}
            }
        }
    }

    #[test]
    fn markdown_shapes_become_nodes_and_html_stays_text() {
        let text = "# Title\n\nA **bold** and *italic* [link](https://example.com) with `code`.\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n\n> quote\n\n| A | B |\n|:--|--:|\n| 1 | 2 |\n\n<script>alert(1)</script>\n\nFootnote[^1].\n\n[^1]: Note text.\n";
        let (nodes, truncated) = parse_markdown(text);
        assert!(!truncated);
        assert!(matches!(&nodes[0], MdNode::Heading { level: 1, .. }));
        assert!(matches!(&nodes[1], MdNode::Paragraph { .. }));
        let paragraph = match &nodes[1] {
            MdNode::Paragraph { children } => children,
            _ => unreachable!(),
        };
        assert!(paragraph
            .iter()
            .any(|i| matches!(i, MdInline::Strong { .. })));
        assert!(paragraph
            .iter()
            .any(|i| matches!(i, MdInline::Emphasis { .. })));
        assert!(paragraph
            .iter()
            .any(|i| matches!(i, MdInline::Code { text } if text == "code")));
        let has_html = nodes.iter().any(|node| match node {
            MdNode::HtmlBlock { text } => text.contains("<script>"),
            MdNode::Paragraph { children } => children
                .iter()
                .any(|i| matches!(i, MdInline::Html { text } if text.contains("<script>"))),
            _ => false,
        });
        assert!(has_html, "raw HTML is kept as literal text");
        let table = nodes
            .iter()
            .find_map(|node| match node {
                MdNode::Table {
                    alignments,
                    head,
                    rows,
                } => Some((alignments, head, rows)),
                _ => None,
            })
            .expect("table");
        assert_eq!(
            table.0.iter().map(String::as_str).collect::<Vec<_>>(),
            ["left", "right"]
        );
        assert_eq!(table.1.len(), 2);
        assert_eq!(table.2.len(), 1);
        assert!(nodes
            .iter()
            .any(|node| matches!(node, MdNode::FootnoteDefinition { label, .. } if label == "1")));
    }

    #[test]
    fn frontmatter_nested_values_survive_as_json() {
        let text = "---\ntype: Attested Computation\ntitle: \"Check\"\ntags: [a, b]\nsources:\n  - path: /src/a.md\n    confidence: high\nverified:\n  by: human\n  at: 2026-12-24\n---\nBody\n";
        let parsed = parse_frontmatter(text);
        assert!(parsed.has_frontmatter);
        assert_eq!(parsed.body, "Body\n");
        assert_eq!(
            non_empty_string_field(&parsed.fields, "type").as_deref(),
            Some("Attested Computation")
        );
        assert_eq!(
            tags_field(&parsed.fields),
            vec!["a".to_string(), "b".to_string()]
        );
        let sources = parsed.fields.iter().find(|f| f.key == "sources").unwrap();
        let Value::Array(items) = &sources.value else {
            panic!("sources is a list");
        };
        assert_eq!(items[0]["confidence"], Value::String("high".to_string()));
        let verified = parsed.fields.iter().find(|f| f.key == "verified").unwrap();
        assert_eq!(verified.value["by"], Value::String("human".to_string()));
    }

    #[test]
    fn malformed_frontmatter_is_reported_without_losing_the_body() {
        let text = "---\ntype: [unclosed\n---\n\nStill readable.\n";
        let parsed = parse_frontmatter(text);
        assert!(parsed.has_frontmatter);
        assert!(parsed.fields.is_empty());
        assert!(parsed.warnings[0].contains("not valid YAML"));
        assert!(parsed.body.contains("Still readable."));
    }

    #[test]
    fn an_unclosed_frontmatter_block_is_body_text() {
        let parsed = parse_frontmatter("---\ntype: Metric\nNo closing fence.\n");
        assert!(!parsed.has_frontmatter);
        assert!(parsed.warnings[0].contains("not closed"));
        assert!(parsed.body.contains("type: Metric"));
    }

    #[test]
    fn a_single_concept_opens_even_without_a_type_and_says_why() {
        let root = dir("single");
        let path = root.join("loose.md");
        write(&path, "# Loose notes\n\nNo metadata here.\n");
        let (info, state) = open(&path).expect("single file opens");
        assert!(!info.is_bundle);
        assert_eq!(info.concepts, 0);
        assert!(info.active.missing_type);
        assert!(info.warnings.iter().any(|w| w.contains("type")));
        let page = page(&state, None).expect("the single page");
        assert_eq!(page.kind, "other");
        assert!(matches!(&page.body[0], MdNode::Heading { level: 1, .. }));
    }

    #[test]
    fn a_single_concept_supports_its_frontmatter_and_markdown_links() {
        let root = dir("single-concept");
        let path = root.join("metric.md");
        write(
            &path,
            "---\ntype: Metric\ntitle: Active users\ntags: [growth]\n---\n\nDefined by the [query](https://example.com/q).\n",
        );
        let (info, state) = open(&path).expect("single concept opens");
        assert_eq!(info.format, "OKF concept (md)");
        assert_eq!(info.title, "Active users");
        assert_eq!(info.concepts, 1);
        let page = page(&state, None).expect("page");
        assert_eq!(page.concept_type.as_deref(), Some("Metric"));
        assert!(!page.missing_type);
        assert!(!info.active.missing_type);
        assert!(!info.warnings.iter().any(|w| w.contains("type")));
        assert_eq!(page.broken_links.len(), 0);
    }

    #[test]
    fn a_page_request_cannot_leave_the_bundle() {
        let root = bundle("traversal");
        let (_info, state) = open(&root).expect("bundle opens");
        assert!(page(&state, Some("../secret")).is_err());
        assert!(page(&state, Some("tables/../../secret")).is_err());
        assert!(page(&state, Some("not-a-page")).is_err());
    }

    #[test]
    fn old_bundles_may_resolve_root_relative_links_without_a_slash() {
        let root = dir("fallback");
        write(
            &root.join("index.md"),
            "---\ntitle: Old bundle\n---\n\n[start](concepts/start.md)\n",
        );
        write(
            &root.join("deep/page.md"),
            &concept(Some("Note"), "Page", "[start](concepts/start.md)\n"),
        );
        write(
            &root.join("concepts/start.md"),
            &concept(Some("Note"), "Start", "Hello\n"),
        );
        let (info, state) = open(&root).expect("bundle opens");
        assert_eq!(info.okf_version, None);
        let page = page(&state, Some("deep/page")).expect("page");
        let mut targets = Vec::new();
        collect_link_targets(&page.body, &mut targets);
        assert_eq!(targets, vec![Some("concepts/start".to_string())]);
    }

    #[test]
    fn escaping_and_external_schemes_are_resolved_without_touching_the_network() {
        let root = bundle("schemes");
        let (_info, state) = open(&root).expect("bundle opens");
        let orders = page(&state, Some("tables/orders")).expect("page");
        assert!(orders.broken_links == vec!["missing.md"]);

        let current = "tables/orders";
        let known: HashSet<String> = ["tables/orders", "people/customers", "index"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let ctx = LinkContext {
            current_id: current,
            known_ids: &known,
            fallback_root: false,
        };
        assert!(matches!(
            resolve_destination("https://example.com", &ctx),
            Resolved::External
        ));
        assert!(matches!(
            resolve_destination("javascript:alert(1)", &ctx),
            Resolved::External
        ));
        assert!(matches!(
            resolve_destination("#section", &ctx),
            Resolved::Anchor
        ));
        assert!(matches!(
            resolve_destination("../people/customers.md?x=1", &ctx),
            Resolved::Page(id) if id == "people/customers"
        ));
        assert!(matches!(
            resolve_destination("../../outside.md", &ctx),
            Resolved::Broken
        ));
    }

    #[test]
    fn a_folder_without_markdown_is_refused_clearly() {
        let root = dir("empty");
        let error = open(&root).err().expect("an error");
        assert!(error.contains("no Markdown files"));
    }
}
