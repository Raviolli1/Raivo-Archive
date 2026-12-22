//! Persistent per-book highlights, marginalia notes, and Markdown / JSON export.
//!
//! Stored locally in `<data_dir>/annotations.json` with atomic write-and-rename persistence so
//! users' highlights and notes stay private, offline-first, and portable across `.rbk`, `.rpk`,
//! `.epub`, `.fb2`, and `.txt` books.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::ReaderCoreError;

static ANN_SEQ: AtomicU64 = AtomicU64::new(1);

const ANNOTATIONS_SCHEMA_VERSION: u32 = 1;
const MAX_QUOTE_CHARS: usize = 4_000;
const MAX_NOTE_CHARS: usize = 8_000;
const MAX_CONTEXT_CHARS: usize = 96;

/// Highlight marker tint persisted alongside each passage annotation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HighlightColor {
    #[default]
    Yellow,
    Green,
    Blue,
    Pink,
}

impl HighlightColor {
    pub fn as_label(self) -> &'static str {
        match self {
            Self::Yellow => "Yellow",
            Self::Green => "Green",
            Self::Blue => "Blue",
            Self::Pink => "Pink",
        }
    }
}

/// Normalized bounding rectangle (`0.0..=1.0`) relative to a rendered PDF page viewport,
/// keeping page-anchored highlights accurate across every zoom level.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PdfHighlightRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl PdfHighlightRect {
    fn clamped(self) -> Option<Self> {
        if !self.x.is_finite()
            || !self.y.is_finite()
            || !self.width.is_finite()
            || !self.height.is_finite()
        {
            return None;
        }
        let x = self.x.clamp(0.0, 1.0);
        let y = self.y.clamp(0.0, 1.0);
        let width = self.width.clamp(0.0, 1.0 - x);
        let height = self.height.clamp(0.0, 1.0 - y);
        if width < 0.0005 || height < 0.0005 {
            return None;
        }
        Some(Self { x, y, width, height })
    }
}

/// Single highlighted passage and optional reader note anchored inside a book chapter or PDF page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BookAnnotation {
    pub id: String,
    pub file_sha256: String,
    pub chapter_index: usize,
    #[serde(default)]
    pub chapter_title: String,
    pub quote: String,
    /// Up to ~48 characters immediately preceding `quote` for robust re-anchoring.
    #[serde(default)]
    pub prefix_context: String,
    /// Up to ~48 characters immediately following `quote` for robust re-anchoring.
    #[serde(default)]
    pub suffix_context: String,
    #[serde(default)]
    pub color: HighlightColor,
    #[serde(default)]
    pub note: String,
    /// Optional 1-indexed PDF page number for page-anchored highlights.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_number: Option<u32>,
    /// Optional zoom-invariant normalized PDF highlight rectangles (`0.0..=1.0`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pdf_rects: Vec<PdfHighlightRect>,
    pub created_at: u64,
    pub updated_at: u64,
}

/// Request payload to create a new highlight/note or update an existing annotation by `id`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveAnnotationRequest {
    #[serde(default)]
    pub id: Option<String>,
    pub file_sha256: String,
    pub chapter_index: usize,
    #[serde(default)]
    pub chapter_title: String,
    pub quote: String,
    #[serde(default)]
    pub prefix_context: String,
    #[serde(default)]
    pub suffix_context: String,
    #[serde(default)]
    pub color: HighlightColor,
    #[serde(default)]
    pub note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_number: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pdf_rects: Vec<PdfHighlightRect>,
}

/// Result returned when exporting a book's highlights and notes to Markdown or JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedAnnotationsResult {
    pub format: String,
    pub output_path: PathBuf,
    pub byte_len: u64,
    pub annotation_count: usize,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AnnotationsStoreFile {
    schema_version: u32,
    annotations: HashMap<String, Vec<BookAnnotation>>,
}

#[derive(Debug, Clone, Serialize)]
struct AnnotationsExportDocument<'a> {
    schema_version: u32,
    exported_at: u64,
    file_sha256: &'a str,
    title: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: Option<&'a str>,
    annotation_count: usize,
    annotations: &'a [BookAnnotation],
}

/// Atomic local store for per-book highlights and annotations (`<data_dir>/annotations.json`).
pub struct AnnotationsStore {
    path: PathBuf,
    by_book: HashMap<String, Vec<BookAnnotation>>,
}

impl AnnotationsStore {
    pub fn open(path: PathBuf) -> Result<Self, ReaderCoreError> {
        let mut by_book = HashMap::new();
        if path.exists() {
            let parsed: AnnotationsStoreFile = serde_json::from_slice(&fs::read(&path)?)?;
            for (sha, mut items) in parsed.annotations {
                let norm = sha.trim().to_ascii_lowercase();
                if norm.is_empty() {
                    continue;
                }
                sort_annotations(&mut items);
                by_book.insert(norm, items);
            }
        }
        Ok(Self { path, by_book })
    }

    pub fn list_for_book(&self, file_sha256: &str) -> Vec<BookAnnotation> {
        let key = file_sha256.trim().to_ascii_lowercase();
        self.by_book.get(&key).cloned().unwrap_or_default()
    }

    pub fn counts_by_book(&self) -> HashMap<String, usize> {
        self.by_book
            .iter()
            .filter(|(_, items)| !items.is_empty())
            .map(|(k, items)| (k.clone(), items.len()))
            .collect()
    }

    pub fn all_annotations(&self) -> HashMap<String, Vec<BookAnnotation>> {
        self.by_book.clone()
    }

    /// Merges incoming annotations by `(file_sha256, id)` using last-writer-wins (`updated_at`).
    pub fn merge_from(
        &mut self,
        incoming: &HashMap<String, Vec<BookAnnotation>>,
    ) -> Result<usize, ReaderCoreError> {
        let mut merged = 0usize;
        for (sha, items) in incoming {
            let key = sha.trim().to_ascii_lowercase();
            if key.is_empty() || items.is_empty() {
                continue;
            }
            let list = self.by_book.entry(key.clone()).or_default();
            for inc in items {
                let id = inc.id.trim();
                if id.is_empty() {
                    continue;
                }
                let mut clean = inc.clone();
                clean.file_sha256 = key.clone();
                clean.id = id.to_owned();
                clean.pdf_rects = clamp_pdf_rects(&clean.pdf_rects);
                if let Some(existing) = list.iter_mut().find(|a| a.id == id) {
                    if clean.updated_at > existing.updated_at {
                        *existing = clean;
                        merged += 1;
                    }
                } else {
                    list.push(clean);
                    merged += 1;
                }
            }
            sort_annotations(list);
        }
        if merged > 0 {
            self.save_atomic()?;
        }
        Ok(merged)
    }

    pub fn upsert(&mut self, req: SaveAnnotationRequest) -> Result<BookAnnotation, ReaderCoreError> {
        let key = req.file_sha256.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "file_sha256 cannot be empty".into(),
            ));
        }

        let quote = truncate_chars(req.quote.trim(), MAX_QUOTE_CHARS);
        if quote.is_empty() {
            return Err(ReaderCoreError::InvalidRequest(
                "highlighted passage quote cannot be empty".into(),
            ));
        }

        let note = truncate_chars(req.note.trim(), MAX_NOTE_CHARS);
        let chapter_title = truncate_chars(req.chapter_title.trim(), 240);
        let prefix_context = truncate_tail_chars(&req.prefix_context, MAX_CONTEXT_CHARS);
        let suffix_context = truncate_chars(&req.suffix_context, MAX_CONTEXT_CHARS);
        let page_number = req.page_number.filter(|&p| p >= 1);
        let pdf_rects = clamp_pdf_rects(&req.pdf_rects);
        let now = now_unix_secs();

        let list = self.by_book.entry(key.clone()).or_default();
        let saved = if let Some(existing_id) = req.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(found) = list.iter_mut().find(|a| a.id == existing_id) {
                found.color = req.color;
                found.note = note;
                if !chapter_title.is_empty() {
                    found.chapter_title = chapter_title;
                }
                if page_number.is_some() {
                    found.page_number = page_number;
                }
                if !pdf_rects.is_empty() {
                    found.pdf_rects = pdf_rects;
                }
                found.updated_at = now;
                found.clone()
            } else {
                let ann = BookAnnotation {
                    id: existing_id.to_owned(),
                    file_sha256: key,
                    chapter_index: req.chapter_index,
                    chapter_title,
                    quote,
                    prefix_context,
                    suffix_context,
                    color: req.color,
                    note,
                    page_number,
                    pdf_rects,
                    created_at: now,
                    updated_at: now,
                };
                list.push(ann.clone());
                ann
            }
        } else {
            let id = next_annotation_id();
            let ann = BookAnnotation {
                id,
                file_sha256: key,
                chapter_index: req.chapter_index,
                chapter_title,
                quote,
                prefix_context,
                suffix_context,
                color: req.color,
                note,
                page_number,
                pdf_rects,
                created_at: now,
                updated_at: now,
            };
            list.push(ann.clone());
            ann
        };

        sort_annotations(list);
        self.save_atomic()?;
        Ok(saved)
    }

    pub fn delete(&mut self, file_sha256: &str, annotation_id: &str) -> Result<bool, ReaderCoreError> {
        let key = file_sha256.trim().to_ascii_lowercase();
        let target_id = annotation_id.trim();
        let Some(list) = self.by_book.get_mut(&key) else {
            return Ok(false);
        };
        let before = list.len();
        list.retain(|a| a.id != target_id);
        let removed = list.len() < before;
        if list.is_empty() {
            self.by_book.remove(&key);
        }
        if removed {
            self.save_atomic()?;
        }
        Ok(removed)
    }

    fn save_atomic(&self) -> Result<(), ReaderCoreError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = AnnotationsStoreFile {
            schema_version: ANNOTATIONS_SCHEMA_VERSION,
            annotations: self.by_book.clone(),
        };
        let tmp = self.path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&file)?)?;
        fs::rename(&tmp, &self.path)?;
        Ok(())
    }
}

/// Renders a book's highlights & notes as clean, portable Markdown grouped by chapter or PDF page.
pub fn format_annotations_markdown(
    file_sha256: &str,
    title: &str,
    author: Option<&str>,
    annotations: &[BookAnnotation],
) -> String {
    let mut out = String::new();
    let clean_title = if title.trim().is_empty() {
        "Untitled Book"
    } else {
        title.trim()
    };
    out.push_str(&format!("# {clean_title} — Reading Notes & Highlights\n\n"));
    if let Some(auth) = author.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!("- **Author**: {auth}\n"));
    }
    out.push_str(&format!("- **SHA-256**: `{}`\n", file_sha256.trim()));
    out.push_str(&format!("- **Highlights**: {}\n\n", annotations.len()));

    if annotations.is_empty() {
        out.push_str("_No highlights or notes saved for this book yet._\n");
        return out;
    }

    let mut current_section: Option<(Option<u32>, usize)> = None;
    for ann in annotations {
        let section_key = (ann.page_number, ann.chapter_index);
        if current_section != Some(section_key) {
            current_section = Some(section_key);
            let heading = if !ann.chapter_title.trim().is_empty() {
                ann.chapter_title.trim().to_owned()
            } else if let Some(p) = ann.page_number {
                format!("Page {p}")
            } else {
                format!("Chapter {}", ann.chapter_index + 1)
            };
            out.push_str(&format!("## {heading}\n\n"));
        }

        for line in ann.quote.lines() {
            out.push_str("> ");
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out.push('\n');
        if !ann.note.trim().is_empty() {
            out.push_str(&format!("**Note ({}):** {}\n\n", ann.color.as_label(), ann.note.trim()));
        } else {
            out.push_str(&format!("_Highlight: {}_\n\n", ann.color.as_label()));
        }
        out.push_str("---\n\n");
    }

    out
}

/// Renders a book's highlights & notes as structured JSON (`schema_version = 1`).
pub fn format_annotations_json(
    file_sha256: &str,
    title: &str,
    author: Option<&str>,
    annotations: &[BookAnnotation],
) -> Result<String, ReaderCoreError> {
    let payload = AnnotationsExportDocument {
        schema_version: ANNOTATIONS_SCHEMA_VERSION,
        exported_at: now_unix_secs(),
        file_sha256: file_sha256.trim(),
        title: if title.trim().is_empty() {
            "Untitled Book"
        } else {
            title.trim()
        },
        author: author.map(str::trim).filter(|s| !s.is_empty()),
        annotation_count: annotations.len(),
        annotations,
    };
    let mut rendered = serde_json::to_string_pretty(&payload)?;
    rendered.push('\n');
    Ok(rendered)
}

/// Writes exported Markdown or JSON notes to `output_path` (creating parent dirs if needed).
pub fn write_annotations_export_file(
    file_sha256: &str,
    title: &str,
    author: Option<&str>,
    annotations: &[BookAnnotation],
    format: &str,
    output_path: &Path,
) -> Result<ExportedAnnotationsResult, ReaderCoreError> {
    let norm_fmt = match format.trim().to_ascii_lowercase().as_str() {
        "json" => "json",
        "md" | "markdown" => "md",
        other => {
            return Err(ReaderCoreError::InvalidRequest(format!(
                "unsupported annotations export format '{other}' (expected 'md' or 'json')"
            )));
        }
    };

    let content = if norm_fmt == "json" {
        format_annotations_json(file_sha256, title, author, annotations)?
    } else {
        format_annotations_markdown(file_sha256, title, author, annotations)
    };

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(output_path, content.as_bytes())?;

    Ok(ExportedAnnotationsResult {
        format: norm_fmt.to_owned(),
        output_path: output_path.to_path_buf(),
        byte_len: content.len() as u64,
        annotation_count: annotations.len(),
        content,
    })
}

fn clamp_pdf_rects(rects: &[PdfHighlightRect]) -> Vec<PdfHighlightRect> {
    rects.iter().take(64).filter_map(|r| r.clamped()).collect()
}

fn sort_annotations(items: &mut [BookAnnotation]) {
    items.sort_by(|a, b| {
        a.page_number
            .unwrap_or(0)
            .cmp(&b.page_number.unwrap_or(0))
            .then_with(|| a.chapter_index.cmp(&b.chapter_index))
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn next_annotation_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let seq = ANN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("ann-{millis}-{seq}")
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        s.chars().take(max_chars).collect()
    }
}

fn truncate_tail_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        s.chars().skip(count - max_chars).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn annotations_store_crud_persistence_and_exports() {
        let dir = tempdir().unwrap();
        let store_path = dir.path().join("annotations.json");
        let sha = "a".repeat(64);

        let mut store = AnnotationsStore::open(store_path.clone()).unwrap();
        let a1 = store
            .upsert(SaveAnnotationRequest {
                id: None,
                file_sha256: sha.clone(),
                chapter_index: 1,
                chapter_title: "Chapter 2: Entropy".into(),
                quote: "Information is the resolution of uncertainty.".into(),
                prefix_context: "Shannon wrote: ".into(),
                suffix_context: " This defined the bit.".into(),
                color: HighlightColor::Yellow,
                note: "Core thesis".into(),
                page_number: None,
                pdf_rects: vec![],
            })
            .unwrap();
        let a2 = store
            .upsert(SaveAnnotationRequest {
                id: None,
                file_sha256: sha.clone(),
                chapter_index: 0,
                chapter_title: "Chapter 1: Intro".into(),
                quote: "A point is that which has no part.".into(),
                prefix_context: String::new(),
                suffix_context: String::new(),
                color: HighlightColor::Green,
                note: String::new(),
                page_number: None,
                pdf_rects: vec![],
            })
            .unwrap();

        // Update a1 note & color
        let updated = store
            .upsert(SaveAnnotationRequest {
                id: Some(a1.id.clone()),
                file_sha256: sha.clone(),
                chapter_index: 1,
                chapter_title: "Chapter 2: Entropy".into(),
                quote: a1.quote.clone(),
                prefix_context: a1.prefix_context.clone(),
                suffix_context: a1.suffix_context.clone(),
                color: HighlightColor::Blue,
                note: "Updated theorem note".into(),
                page_number: None,
                pdf_rects: vec![],
            })
            .unwrap();
        assert_eq!(updated.id, a1.id);
        assert_eq!(updated.color, HighlightColor::Blue);
        assert_eq!(updated.note, "Updated theorem note");

        // Reload from disk and verify chapter-order sorting (ch 0 before ch 1)
        let mut reloaded = AnnotationsStore::open(store_path).unwrap();
        let list = reloaded.list_for_book(&sha);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, a2.id);
        assert_eq!(list[1].id, a1.id);
        assert_eq!(reloaded.counts_by_book().get(&sha), Some(&2));

        // Export Markdown & JSON
        let md_path = dir.path().join("notes.md");
        let md_res = write_annotations_export_file(
            &sha,
            "Communication Theory",
            Some("Claude Shannon"),
            &list,
            "md",
            &md_path,
        )
        .unwrap();
        assert_eq!(md_res.format, "md");
        assert_eq!(md_res.annotation_count, 2);
        assert!(md_res.content.contains("# Communication Theory"));
        assert!(md_res.content.contains("## Chapter 1: Intro"));
        assert!(md_res.content.contains("> Information is the resolution of uncertainty."));
        assert!(md_res.content.contains("**Note (Blue):** Updated theorem note"));
        assert!(md_path.is_file());

        let json_path = dir.path().join("notes.json");
        let json_res = write_annotations_export_file(
            &sha,
            "Communication Theory",
            Some("Claude Shannon"),
            &list,
            "json",
            &json_path,
        )
        .unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_res.content).unwrap();
        assert_eq!(parsed["schema_version"], 1);
        assert_eq!(parsed["annotation_count"], 2);
        assert_eq!(parsed["annotations"][1]["note"], "Updated theorem note");
        assert!(json_path.is_file());

        // Delete one and verify persistence
        assert!(reloaded.delete(&sha, &a2.id).unwrap());
        assert_eq!(reloaded.list_for_book(&sha).len(), 1);
    }

    #[test]
    fn pdf_page_annotations_clamp_export_and_lww_merge() {
        let dir = tempdir().unwrap();
        let sha = "b".repeat(64);
        let mut store = AnnotationsStore::open(dir.path().join("annotations.json")).unwrap();

        let saved = store
            .upsert(SaveAnnotationRequest {
                id: Some("pdf-1".into()),
                file_sha256: sha.clone(),
                chapter_index: 4,
                chapter_title: String::new(),
                quote: "Theorem 1: Shannon limit".into(),
                prefix_context: String::new(),
                suffix_context: String::new(),
                color: HighlightColor::Pink,
                note: "Key bound".into(),
                page_number: Some(5),
                pdf_rects: vec![
                    PdfHighlightRect {
                        x: -0.1,
                        y: 0.25,
                        width: 1.5,
                        height: 0.04,
                    },
                    PdfHighlightRect {
                        x: 0.5,
                        y: 0.5,
                        width: 0.0,
                        height: 0.04,
                    },
                ],
            })
            .unwrap();
        assert_eq!(saved.page_number, Some(5));
        assert_eq!(saved.pdf_rects.len(), 1);
        assert_eq!(saved.pdf_rects[0].x, 0.0);
        assert_eq!(saved.pdf_rects[0].width, 1.0);

        let md = format_annotations_markdown(&sha, "Paper", None, &store.list_for_book(&sha));
        assert!(md.contains("## Page 5"));
        assert!(md.contains("> Theorem 1: Shannon limit"));

        // LWW merge updates newer note and ignores older duplicate
        let mut incoming = HashMap::new();
        let mut newer = saved.clone();
        newer.note = "Synced newer note".into();
        newer.updated_at = saved.updated_at + 100;
        let mut second = saved.clone();
        second.id = "pdf-2".into();
        second.page_number = Some(2);
        second.note = "Earlier page".into();
        incoming.insert(sha.clone(), vec![newer, second]);

        let merged = store.merge_from(&incoming).unwrap();
        assert_eq!(merged, 2);
        let list = store.list_for_book(&sha);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].page_number, Some(2));
        assert_eq!(list[1].note, "Synced newer note");
    }
}
