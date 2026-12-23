//! Bulk local folder and Calibre (`metadata.db`) personal library importer.
//!
//! Scans either a Calibre library directory (reading `books`, `data`, `authors`, `languages`,
//! `identifiers`, `tags`, `series`, and `series_index` read-only via `rusqlite`) or a plain
//! folder of DRM-free books recursively, deduplicates already-cached SHA-256s, and applies
//! tags, series, ISBN/DOI, optional target shelf, and reading status.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::error::ReaderCoreError;
use crate::seeder::{normalize_label_list, CachedBookEntry, ReadingStatus};

/// Request payload for bulk-importing a local book folder or Calibre library into the personal shelf.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkImportRequest {
    pub folder_path: PathBuf,
    #[serde(default)]
    pub shelf: Option<String>,
    #[serde(default)]
    pub reading_status: Option<ReadingStatus>,
    #[serde(default)]
    pub max_books: Option<usize>,
}

/// Result summary returned after a bulk folder or Calibre `metadata.db` import completes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BulkImportReport {
    /// `"calibre"` when `metadata.db` was read, otherwise `"folder"`.
    pub source_kind: String,
    pub scanned: usize,
    pub imported: usize,
    pub skipped_existing: usize,
    pub failed: usize,
    pub warnings: Vec<String>,
    pub imported_books: Vec<CachedBookEntry>,
}

/// Single candidate book discovered during a folder or Calibre library scan.
#[derive(Debug, Clone)]
pub struct BulkImportCandidate {
    pub file_path: PathBuf,
    pub title: Option<String>,
    pub author: Option<String>,
    pub language: Option<String>,
    pub year: Option<i64>,
    pub tags: Vec<String>,
    pub series_name: Option<String>,
    pub series_index: Option<f32>,
    pub isbn13: Option<String>,
    pub doi: Option<String>,
}

/// Scans `folder_path` as a Calibre library when `metadata.db` is present, falling back to
/// a recursive directory walk for supported DRM-free book formats.
pub fn scan_library_folder_or_calibre(
    folder_path: &Path,
) -> Result<(String, Vec<BulkImportCandidate>, Vec<String>), ReaderCoreError> {
    if !folder_path.is_dir() {
        return Err(ReaderCoreError::InvalidRequest(format!(
            "directory does not exist: '{}'",
            folder_path.display()
        )));
    }

    let calibre_db = folder_path.join("metadata.db");
    if calibre_db.is_file() {
        match scan_calibre_database(folder_path, &calibre_db) {
            Ok((items, warnings)) => return Ok(("calibre".to_owned(), items, warnings)),
            Err(err) => {
                let (items, mut warnings) = scan_plain_folder(folder_path)?;
                warnings.insert(
                    0,
                    format!(
                        "Found metadata.db in '{}' but could not read Calibre schema ({err}); fell back to folder scan.",
                        folder_path.display()
                    ),
                );
                return Ok(("folder".to_owned(), items, warnings));
            }
        }
    }

    let (items, warnings) = scan_plain_folder(folder_path)?;
    Ok(("folder".to_owned(), items, warnings))
}

fn scan_plain_folder(
    folder_path: &Path,
) -> Result<(Vec<BulkImportCandidate>, Vec<String>), ReaderCoreError> {
    let mut items = Vec::new();
    let warnings = Vec::new();

    for entry in WalkDir::new(folder_path)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            let name = e.file_name().to_string_lossy();
            !name.starts_with('.')
        })
    {
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if !is_supported_import_path(path) {
            continue;
        }
        items.push(BulkImportCandidate {
            file_path: path.to_path_buf(),
            title: None,
            author: None,
            language: None,
            year: None,
            tags: Vec::new(),
            series_name: None,
            series_index: None,
            isbn13: None,
            doi: None,
        });
    }
    items.sort_by(|a, b| a.file_path.cmp(&b.file_path));
    Ok((items, warnings))
}

fn scan_calibre_database(
    lib_dir: &Path,
    db_path: &Path,
) -> Result<(Vec<BulkImportCandidate>, Vec<String>), ReaderCoreError> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("Calibre DB open error: {e}")))?;

    let has_table = |name: &str| -> bool {
        conn.query_row(
            "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type='table' AND name=?1",
            [name],
            |r| r.get(0),
        )
        .unwrap_or(false)
    };
    if !has_table("books") || !has_table("data") {
        return Err(ReaderCoreError::InvalidRequest(
            "SQLite database is missing Calibre 'books'/'data' tables".into(),
        ));
    }

    let mut authors_by_book: HashMap<i64, Vec<String>> = HashMap::new();
    if has_table("books_authors_link") && has_table("authors") {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT bal.book, a.name FROM books_authors_link bal \
             JOIN authors a ON a.id = bal.author ORDER BY bal.id",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
                for (bid, name) in rows.flatten() {
                    let clean = name.trim();
                    if !clean.is_empty() {
                        authors_by_book.entry(bid).or_default().push(clean.to_owned());
                    }
                }
            }
        }
    }

    let mut lang_by_book: HashMap<i64, String> = HashMap::new();
    if has_table("books_languages_link") && has_table("languages") {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT bll.book, l.lang_code FROM books_languages_link bll \
             JOIN languages l ON l.id = bll.lang_code ORDER BY bll.item_order, bll.id",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
                for (bid, code) in rows.flatten() {
                    let norm = code.trim().to_ascii_lowercase();
                    if !norm.is_empty() {
                        lang_by_book.entry(bid).or_insert(norm);
                    }
                }
            }
        }
    }

    let mut tags_by_book: HashMap<i64, Vec<String>> = HashMap::new();
    if has_table("books_tags_link") && has_table("tags") {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT btl.book, t.name FROM books_tags_link btl \
             JOIN tags t ON t.id = btl.tag ORDER BY t.name",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
                for (bid, tag) in rows.flatten() {
                    let clean = tag.trim();
                    if !clean.is_empty() {
                        tags_by_book.entry(bid).or_default().push(clean.to_owned());
                    }
                }
            }
        }
    }

    let mut series_by_book: HashMap<i64, String> = HashMap::new();
    if has_table("books_series_link") && has_table("series") {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT bsl.book, s.name FROM books_series_link bsl \
             JOIN series s ON s.id = bsl.series ORDER BY bsl.id",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))) {
                for (bid, sname) in rows.flatten() {
                    let clean = sname.trim();
                    if !clean.is_empty() {
                        series_by_book.entry(bid).or_insert_with(|| clean.to_owned());
                    }
                }
            }
        }
    }

    let mut isbn_by_book: HashMap<i64, String> = HashMap::new();
    let mut doi_by_book: HashMap<i64, String> = HashMap::new();
    if has_table("identifiers") {
        if let Ok(mut stmt) = conn.prepare("SELECT book, type, val FROM identifiers") {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }) {
                for (bid, kind, val) in rows.flatten() {
                    let v = val.trim();
                    if v.is_empty() {
                        continue;
                    }
                    match kind.trim().to_ascii_lowercase().as_str() {
                        "isbn" | "isbn13" | "isbn-13" => {
                            isbn_by_book.entry(bid).or_insert_with(|| v.to_owned());
                        }
                        "doi" => {
                            doi_by_book.entry(bid).or_insert_with(|| v.to_owned());
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    let has_series_index = conn
        .prepare("PRAGMA table_info(books)")
        .ok()
        .and_then(|mut s| {
            s.query_map([], |r| r.get::<_, String>(1))
                .ok()
                .map(|rows| rows.flatten().any(|c| c.eq_ignore_ascii_case("series_index")))
        })
        .unwrap_or(false);

    let sql = if has_series_index {
        "SELECT b.id, b.title, COALESCE(b.pubdate, ''), COALESCE(b.path, ''), \
                COALESCE(b.series_index, 0.0), d.format, d.name \
         FROM books b JOIN data d ON d.book = b.id ORDER BY b.id, d.id"
    } else {
        "SELECT b.id, b.title, COALESCE(b.pubdate, ''), COALESCE(b.path, ''), \
                0.0, d.format, d.name \
         FROM books b JOIN data d ON d.book = b.id ORDER BY b.id, d.id"
    };

    let canon_lib_dir = fs::canonicalize(lib_dir)
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("Invalid Calibre directory: {e}")))?;

    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("Calibre query failed: {e}")))?;

    let mut best_by_book: HashMap<i64, (u8, BulkImportCandidate)> = HashMap::new();
    let mut warnings = Vec::new();

    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, f64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ))
        })
        .map_err(|e| ReaderCoreError::InvalidRequest(format!("Calibre row error: {e}")))?;

    for row in rows.flatten() {
        let (bid, title, pubdate, rel_dir, raw_sidx, raw_fmt, file_stem) = row;
        let fmt = raw_fmt.trim().to_ascii_lowercase();
        let rank = format_preference_rank(&fmt);
        if rank == u8::MAX {
            continue;
        }
        let file_path = match resolve_calibre_book_path(&canon_lib_dir, &rel_dir, &file_stem, &raw_fmt) {
            Ok(Some(p)) => p,
            Ok(None) => {
                warnings.push(format!("Missing Calibre file for '{title}' ({fmt})"));
                continue;
            }
            Err(reason) => {
                warnings.push(format!("Skipped unsafe Calibre path for '{title}': {reason}"));
                continue;
            }
        };

        let replace = match best_by_book.get(&bid) {
            Some((cur_rank, _)) => rank < *cur_rank,
            None => true,
        };
        if !replace {
            continue;
        }

        let series_name = series_by_book.get(&bid).cloned();
        let series_index = if series_name.is_some() && raw_sidx.is_finite() && raw_sidx > 0.0 {
            Some(raw_sidx as f32)
        } else {
            None
        };
        let year = parse_year_prefix(&pubdate);
        let author = authors_by_book
            .get(&bid)
            .filter(|v| !v.is_empty())
            .map(|v| v.join(", "));
        let tags = tags_by_book
            .get(&bid)
            .cloned()
            .map(normalize_label_list)
            .unwrap_or_default();

        best_by_book.insert(
            bid,
            (
                rank,
                BulkImportCandidate {
                    file_path,
                    title: (!title.trim().is_empty()).then(|| title.trim().to_owned()),
                    author,
                    language: lang_by_book.get(&bid).cloned(),
                    year,
                    tags,
                    series_name,
                    series_index,
                    isbn13: isbn_by_book.get(&bid).cloned(),
                    doi: doi_by_book.get(&bid).cloned(),
                },
            ),
        );
    }

    let mut ordered: Vec<(i64, BulkImportCandidate)> = best_by_book
        .into_iter()
        .map(|(bid, (_, cand))| (bid, cand))
        .collect();
    ordered.sort_by_key(|(bid, _)| *bid);
    Ok((ordered.into_iter().map(|(_, c)| c).collect(), warnings))
}

fn format_preference_rank(ext_lower: &str) -> u8 {
    match ext_lower {
        "rbk" | "rbook" => 0,
        "epub" => 1,
        "pdf" => 2,
        "fb2" => 3,
        "cbz" => 4,
        "mobi" => 5,
        "azw3" => 6,
        "djvu" => 7,
        "cbr" => 8,
        "txt" | "md" => 9,
        _ => u8::MAX,
    }
}

pub fn is_supported_import_path(path: &Path) -> bool {
    let lower = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    lower.ends_with(".rbk")
        || lower.ends_with(".rbook")
        || lower.ends_with(".epub")
        || lower.ends_with(".pdf")
        || lower.ends_with(".fb2")
        || lower.ends_with(".fb2.zip")
        || lower.ends_with(".cbz")
        || lower.ends_with(".cbr")
        || lower.ends_with(".djvu")
        || lower.ends_with(".mobi")
        || lower.ends_with(".azw3")
        || lower.ends_with(".txt")
        || lower.ends_with(".md")
}

fn parse_year_prefix(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let y: i64 = s.get(..4)?.parse().ok()?;
    (1000..=2100).contains(&y).then_some(y)
}

/// Computes the lowercase hex SHA-256 of a local file using a bounded 64 KiB streaming buffer.
pub fn compute_file_sha256_hex(path: &Path) -> Result<String, ReaderCoreError> {
    use std::io::Read;
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Strictly resolves a Calibre `metadata.db` book file inside `canon_lib_dir`, rejecting
/// traversal segments, absolute paths, non-allowlisted formats, and symlinks.
pub(crate) fn resolve_calibre_book_path(
    canon_lib_dir: &Path,
    rel_dir: &str,
    file_stem: &str,
    raw_fmt: &str,
) -> Result<Option<PathBuf>, String> {
    if rel_dir.contains('\0')
        || rel_dir.contains('\\')
        || rel_dir.starts_with('/')
        || rel_dir.as_bytes().get(1) == Some(&b':')
        || Path::new(rel_dir).is_absolute()
    {
        return Err("absolute or backslash path in books.path".into());
    }
    let mut dir_path = canon_lib_dir.to_path_buf();
    for comp in Path::new(rel_dir).components() {
        match comp {
            std::path::Component::Normal(seg) => dir_path.push(seg),
            _ => return Err("disallowed component in books.path".into()),
        }
    }

    if file_stem.is_empty()
        || file_stem == "."
        || file_stem == ".."
        || file_stem.contains('/')
        || file_stem.contains('\\')
        || file_stem.contains('\0')
        || file_stem.contains("..")
    {
        return Err("unsafe filename stem in data.name".into());
    }
    let mut stem_comps = Path::new(file_stem).components();
    match (stem_comps.next(), stem_comps.next()) {
        (Some(std::path::Component::Normal(_)), None) => {}
        _ => return Err("data.name must be a single path segment".into()),
    }

    if crate::formats::normalize_safe_book_extension(raw_fmt).is_none() {
        return Err(format!("disallowed book format '{raw_fmt}'"));
    }

    let trimmed_fmt = raw_fmt.trim();
    for ext in [trimmed_fmt.to_ascii_lowercase(), trimmed_fmt.to_ascii_uppercase()] {
        let cand = dir_path.join(format!("{file_stem}.{ext}"));
        let meta = match fs::symlink_metadata(&cand) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(format!("cannot inspect candidate path: {err}")),
        };
        if meta.file_type().is_symlink() {
            return Err("symlink inside Calibre library rejected".into());
        }
        if !meta.is_file() {
            continue;
        }
        let canon_cand = fs::canonicalize(&cand)
            .map_err(|err| format!("cannot canonicalize candidate path: {err}"))?;
        if !canon_cand.starts_with(canon_lib_dir) || canon_cand == canon_lib_dir {
            return Err("resolved path escapes Calibre library root".into());
        }
        return Ok(Some(canon_cand));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::epub::build_minimal_epub_bytes;
    use crate::seeder::UpdateBookMetadataRequest;
    use crate::ReaderEngine;
    use tempfile::tempdir;

    #[test]
    fn bulk_import_calibre_reads_series_tags_author_and_is_idempotent() {
        let tmp = tempdir().unwrap();
        let calibre_dir = tmp.path().join("calibre_lib");
        let book_dir = calibre_dir.join("Frank Herbert").join("Dune (1)");
        fs::create_dir_all(&book_dir).unwrap();

        let epub_bytes = build_minimal_epub_bytes("Dune", "Frank Herbert", &[]);
        fs::write(book_dir.join("Dune - Frank Herbert.epub"), &epub_bytes).unwrap();

        let conn = Connection::open(calibre_dir.join("metadata.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, pubdate TEXT, path TEXT, series_index REAL);
             CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, name TEXT, uncompressed_size INTEGER);
             CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_authors_link (id INTEGER PRIMARY KEY, book INTEGER, author INTEGER);
             CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
             CREATE TABLE books_languages_link (id INTEGER PRIMARY KEY, book INTEGER, lang_code INTEGER, item_order INTEGER);
             CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_tags_link (id INTEGER PRIMARY KEY, book INTEGER, tag INTEGER);
             CREATE TABLE series (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_series_link (id INTEGER PRIMARY KEY, book INTEGER, series INTEGER);
             CREATE TABLE identifiers (id INTEGER PRIMARY KEY, book INTEGER, type TEXT, val TEXT);

             INSERT INTO books VALUES (1, 'Dune', '1965-08-01 00:00:00', 'Frank Herbert/Dune (1)', 1.0);
             INSERT INTO data VALUES (1, 1, 'EPUB', 'Dune - Frank Herbert', 1024);
             INSERT INTO authors VALUES (1, 'Frank Herbert');
             INSERT INTO books_authors_link VALUES (1, 1, 1);
             INSERT INTO languages VALUES (1, 'eng');
             INSERT INTO books_languages_link VALUES (1, 1, 1, 0);
             INSERT INTO tags VALUES (1, 'Sci-Fi'), (2, 'Classic');
             INSERT INTO books_tags_link VALUES (1, 1, 1), (2, 1, 2);
             INSERT INTO series VALUES (1, 'Dune Chronicles');
             INSERT INTO books_series_link VALUES (1, 1, 1);
             INSERT INTO identifiers VALUES (1, 1, 'isbn', '9780441172719');",
        )
        .unwrap();
        drop(conn);

        let engine_dir = tmp.path().join("engine_data");
        let engine = ReaderEngine::open(&engine_dir, true).unwrap();

        let report = engine
            .bulk_import_folder(BulkImportRequest {
                folder_path: calibre_dir.clone(),
                shelf: Some("Calibre Import".into()),
                reading_status: Some(ReadingStatus::WantToRead),
                max_books: None,
            })
            .unwrap();
        assert_eq!(report.source_kind, "calibre");
        assert_eq!(report.scanned, 1);
        assert_eq!(report.imported, 1);
        assert_eq!(report.skipped_existing, 0);
        assert_eq!(report.failed, 0);

        let book = &report.imported_books[0];
        assert_eq!(book.title, "Dune");
        assert_eq!(book.author.as_deref(), Some("Frank Herbert"));
        assert_eq!(book.year, Some(1965));
        assert_eq!(book.series_name.as_deref(), Some("Dune Chronicles"));
        assert_eq!(book.series_index, Some(1.0));
        assert_eq!(book.tags, vec!["Classic", "Sci-Fi"]);
        assert_eq!(book.shelves, vec!["Calibre Import"]);
        assert_eq!(book.isbn13.as_deref(), Some("9780441172719"));
        assert_eq!(book.reading_status, ReadingStatus::WantToRead);

        // Re-running import skips existing SHA-256 cleanly
        let second = engine
            .bulk_import_folder(BulkImportRequest {
                folder_path: calibre_dir,
                shelf: Some("Another Shelf".into()),
                reading_status: None,
                max_books: None,
            })
            .unwrap();
        assert_eq!(second.imported, 0);
        assert_eq!(second.skipped_existing, 1);

        // Also ensure update_book_metadata clears optional series cleanly
        let cleared = engine
            .update_book_metadata(UpdateBookMetadataRequest {
                file_sha256: book.file_sha256.clone(),
                series_name: Some("".into()),
                clear_series_index: true,
                ..Default::default()
            })
            .unwrap();
        assert!(cleared.series_name.is_none());
        assert!(cleared.series_index.is_none());
    }

    #[test]
    fn bulk_import_exceeding_rolling_budget_auto_pins_and_never_self_evicts() {
        let tmp = tempdir().unwrap();
        let books_dir = tmp.path().join("personal_books");
        fs::create_dir_all(&books_dir).unwrap();

        // Create 5 distinct 40 KiB TXT books (~200 KiB total), exceeding an 85 KiB rolling budget.
        for i in 1..=5 {
            let mut body = format!("Chapter 1: Book {i}\n\n");
            while body.len() < 40_000 {
                body.push_str(&format!("Unique line {i} preserving personal archive content.\n"));
            }
            fs::write(books_dir.join(format!("book_{i}.txt")), body.as_bytes()).unwrap();
        }

        let engine_dir = tmp.path().join("engine_data");
        let engine = ReaderEngine::open(&engine_dir, true).unwrap();
        let mut settings = engine.status_snapshot().settings;
        settings.rolling_cache_budget_bytes = 85_000;
        engine.update_settings(settings).unwrap();

        let report = engine
            .bulk_import_folder(BulkImportRequest {
                folder_path: books_dir,
                shelf: Some("Personal Archive".into()),
                reading_status: None,
                max_books: None,
            })
            .unwrap();

        assert_eq!(report.scanned, 5);
        assert_eq!(report.imported, 5);
        assert_eq!(report.failed, 0);
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.contains("auto-pinned to prevent eviction")),
            "expected budget-exceeded auto-pin notice in warnings: {:?}",
            report.warnings
        );

        let library = engine.list_local_library();
        assert_eq!(library.len(), 5, "none of the 5 imported books may be evicted");
        assert!(library.iter().all(|b| b.pinned_by_user));
        assert!(library.iter().all(|b| b.file_path.is_file()));

        // Verify persistence across reopen (single flushed index includes all 5 pinned books).
        drop(engine);
        let reopened = ReaderEngine::open(&engine_dir, true).unwrap();
        let persisted = reopened.list_local_library();
        assert_eq!(persisted.len(), 5);
        assert!(persisted.iter().all(|b| b.pinned_by_user));
        assert!(persisted
            .iter()
            .all(|b| b.shelves.contains(&"Personal Archive".to_owned())));
    }

    #[test]
    fn scan_calibre_database_blocks_traversal_and_symlink_escapes() {
        let tmp = tempdir().unwrap();
        let lib_dir = tmp.path().join("calibre_lib");
        let outside_dir = tmp.path().join("outside");
        let good_dir = lib_dir.join("Author Good").join("Safe Book (1)");
        fs::create_dir_all(&good_dir).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let good_file = good_dir.join("safe.epub");
        let secret_file = outside_dir.join("secret.epub");
        fs::write(&good_file, b"PK\x03\x04valid-book").unwrap();
        fs::write(&secret_file, b"PK\x03\x04secret-outside").unwrap();

        #[cfg(unix)]
        {
            let link_dir = lib_dir.join("Author Link").join("Trap (2)");
            fs::create_dir_all(&link_dir).unwrap();
            std::os::unix::fs::symlink(&secret_file, link_dir.join("trap.epub")).unwrap();
        }

        let db_path = lib_dir.join("metadata.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT, pubdate TEXT, path TEXT, series_index REAL);
             CREATE TABLE data (id INTEGER PRIMARY KEY, book INTEGER, format TEXT, name TEXT, uncompressed_size INTEGER);
             CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_authors_link (book INTEGER, author INTEGER);
             CREATE TABLE languages (id INTEGER PRIMARY KEY, lang_code TEXT);
             CREATE TABLE books_languages_link (book INTEGER, lang_code INTEGER);
             CREATE TABLE identifiers (book INTEGER, type TEXT, val TEXT);
             CREATE TABLE tags (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_tags_link (book INTEGER, tag INTEGER);
             CREATE TABLE series (id INTEGER PRIMARY KEY, name TEXT);
             CREATE TABLE books_series_link (book INTEGER, series INTEGER);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO books VALUES (1, 'Safe Book', '2020-01-01', 'Author Good/Safe Book (1)', 0.0)",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO data VALUES (1, 1, 'EPUB', 'safe', 16)", [])
            .unwrap();
        conn.execute(
            "INSERT INTO books VALUES (2, 'Traversal Dir', '2020-01-01', '../outside', 0.0)",
            [],
        )
        .unwrap();
        conn.execute("INSERT INTO data VALUES (2, 2, 'EPUB', 'secret', 16)", [])
            .unwrap();
        conn.execute(
            "INSERT INTO books VALUES (3, 'Traversal Stem', '2020-01-01', 'Author Good/Safe Book (1)', 0.0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO data VALUES (3, 3, 'EPUB', '../../../outside/secret', 16)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO books VALUES (4, 'Absolute Dir', '2020-01-01', ?1, 0.0)",
            [outside_dir.to_string_lossy().as_ref()],
        )
        .unwrap();
        conn.execute("INSERT INTO data VALUES (4, 4, 'EPUB', 'secret', 16)", [])
            .unwrap();
        #[cfg(unix)]
        {
            conn.execute(
                "INSERT INTO books VALUES (5, 'Symlink Book', '2020-01-01', 'Author Link/Trap (2)', 0.0)",
                [],
            )
            .unwrap();
            conn.execute("INSERT INTO data VALUES (5, 5, 'EPUB', 'trap', 16)", [])
                .unwrap();
        }
        drop(conn);

        let (cands, warnings) = scan_calibre_database(&lib_dir, &db_path).unwrap();
        assert_eq!(cands.len(), 1, "only the in-tree safe book should be returned");
        assert_eq!(cands[0].title.as_deref(), Some("Safe Book"));
        assert!(
            warnings.iter().any(|w| w.contains("Skipped unsafe Calibre path")),
            "expected unsafe path warnings, got: {warnings:?}"
        );
    }

    #[test]
    fn parse_year_prefix_handles_multibyte_utf8() {
        for input in [
            "Āāēīūčģķ",
            "русскийязык",
            "中文测试日期",
            "🔥📚🎉✨🚀",
            "19ā4",
        ] {
            assert_eq!(
                parse_year_prefix(input),
                None,
                "expected None (not panic) for {input:?}"
            );
        }
        assert_eq!(parse_year_prefix("1984-01-01"), Some(1984));
        assert_eq!(parse_year_prefix("2026"), Some(2026));
    }
}
