//! Pure-Rust Markdown & Plain Text -> [`CanonicalBook`] AST importer.
//!
//! Handles ATX headings (`#..######`), paragraphs, fenced code blocks, `$$...$$` and
//! `$...$` LaTeX math, blockquotes, ordered/unordered lists, pipe tables, `<!-- page: N -->`
//! print page anchors, inline `**strong**` / `*em*` / `` `code` `` / `[label](href)` /
//! `[^footnote]` references, and automatic seekable chapter chunking (`~24 KiB` target).

use std::collections::BTreeMap;

use crate::error::CanonicalError;
use crate::ingest::compute_source_provenance;
use crate::model::{
    Block, BookMetadata, CanonicalBook, CanonicalChapter, IngestedCanonicalBook, Inline,
    MathSyntax, StylePreset, TocEntry, RBOOK_SCHEMA_VERSION,
};

const TARGET_CHAPTER_CHARS: usize = 20_000;

/// Ingests raw UTF-8 (or lossy UTF-8) Markdown / plain text into a finalized [`CanonicalBook`].
pub fn ingest_text_bytes(
    bytes: &[u8],
    format_hint: &str,
    title_hint: &str,
) -> Result<IngestedCanonicalBook, CanonicalError> {
    let provenance = compute_source_provenance(bytes, format_hint);
    let raw = String::from_utf8_lossy(bytes);
    let text = raw.trim_start_matches('\u{feff}');
    let (blocks, footnotes) = parse_markdown_blocks(text);
    let (chapters, toc) = split_blocks_into_chapters(blocks, title_hint);

    let title = toc
        .first()
        .map(|t| t.title.clone())
        .filter(|t| !t.eq_ignore_ascii_case("Chapter 1") && !t.is_empty())
        .unwrap_or_else(|| title_hint.to_owned());

    let has_math = chapters.iter().any(|c| {
        c.blocks
            .iter()
            .any(|b| matches!(b, Block::MathBlock { .. }))
    });
    let has_code = chapters.iter().any(|c| {
        c.blocks
            .iter()
            .any(|b| matches!(b, Block::CodeBlock { .. }))
    });

    let work_id = provenance
        .source_sha256
        .as_ref()
        .map(|s| format!("sha256:{s}"))
        .unwrap_or_else(|| "work:text".into());

    let mut book = CanonicalBook {
        schema_version: RBOOK_SCHEMA_VERSION,
        work_cluster_id: work_id,
        edition_id: String::new(),
        metadata: BookMetadata {
            title,
            is_stem: has_math || has_code,
            domain: Some(if has_math {
                "stem".into()
            } else if has_code {
                "technical".into()
            } else {
                "prose".into()
            }),
            ..Default::default()
        },
        style_preset: if has_code {
            StylePreset::TechnicalCode
        } else if has_math {
            StylePreset::AcademicSingleCol
        } else {
            StylePreset::TradeNovel
        },
        style_overrides: vec![],
        provenance,
        assets: vec![],
        toc,
        chapters,
        footnotes,
        facsimile_fallbacks: vec![],
    };
    book.finalize_edition_id()?;
    Ok(IngestedCanonicalBook {
        book,
        assets: vec![],
        warnings: vec![],
    })
}

/// Parses Markdown / clean OCR prose into semantic [`Block`] nodes and extracted footnote bodies.
pub fn parse_markdown_blocks(input: &str) -> (Vec<Block>, BTreeMap<String, Vec<Block>>) {
    parse_markdown_blocks_depth(input, 0)
}

fn parse_markdown_blocks_depth(
    input: &str,
    depth: usize,
) -> (Vec<Block>, BTreeMap<String, Vec<Block>>) {
    let lines: Vec<&str> = input.lines().collect();
    let mut blocks: Vec<Block> = Vec::new();
    let mut footnotes: BTreeMap<String, Vec<Block>> = BTreeMap::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }

        // Explicit page marker comment: `<!-- page: 42 -->` or `<!-- page: iv confidence: 92 -->`
        if let Some((label, fac_page, conf)) = parse_page_comment(trimmed) {
            blocks.push(Block::PageBreak {
                print_label: label,
                facsimile_page: fac_page,
                ocr_confidence: conf,
            });
            i += 1;
            continue;
        }

        // Footnote definition: `[^1]: Footnote body...`
        if let Some((fn_id, rest)) = parse_footnote_definition(trimmed) {
            let mut body_lines = vec![rest.to_owned()];
            i += 1;
            while i < lines.len() && (lines[i].starts_with("  ") || lines[i].starts_with('\t')) {
                body_lines.push(lines[i].trim().to_owned());
                i += 1;
            }
            let para = Block::Paragraph {
                c: parse_inline_markdown_depth(&body_lines.join(" "), depth),
                align: None,
            };
            footnotes.entry(fn_id).or_default().push(para);
            continue;
        }

        // Fenced code block: ```lang
        if let Some(fence) = trimmed.strip_prefix("```") {
            let lang = fence.trim();
            let language = (!lang.is_empty()).then(|| lang.to_owned());
            let mut code_lines = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim().starts_with("```") {
                code_lines.push(lines[i]);
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            blocks.push(Block::CodeBlock {
                language,
                code: code_lines.join("\n"),
            });
            continue;
        }

        // Display math block: `$$ ... $$` (single-line or multi-line)
        if let Some(after_open) = trimmed.strip_prefix("$$") {
            if let Some(single) = after_open.strip_suffix("$$") {
                if !single.trim().is_empty() {
                    blocks.push(Block::MathBlock {
                        syntax: MathSyntax::Latex,
                        source: single.trim().to_owned(),
                        label: None,
                    });
                    i += 1;
                    continue;
                }
            }
            let mut math_lines = Vec::new();
            if !after_open.trim().is_empty() {
                math_lines.push(after_open.trim());
            }
            i += 1;
            while i < lines.len() {
                let l = lines[i].trim();
                if let Some(before_close) = l.strip_suffix("$$") {
                    if !before_close.trim().is_empty() {
                        math_lines.push(before_close.trim());
                    }
                    i += 1;
                    break;
                }
                math_lines.push(l);
                i += 1;
            }
            blocks.push(Block::MathBlock {
                syntax: MathSyntax::Latex,
                source: math_lines.join("\n"),
                label: None,
            });
            continue;
        }

        // Thematic break (`---`, `***`, `___`)
        if is_thematic_break(trimmed) {
            blocks.push(Block::ThematicBreak);
            i += 1;
            continue;
        }

        // ATX Heading (`# Title`)
        if let Some((level, heading_text)) = parse_atx_heading(trimmed) {
            blocks.push(Block::Heading {
                level,
                id: None,
                c: parse_inline_markdown_depth(heading_text, depth),
            });
            i += 1;
            continue;
        }

        // Blockquote (`> ...`)
        if trimmed.starts_with('>') {
            let mut quote_lines = Vec::new();
            while i < lines.len() && lines[i].trim().starts_with('>') {
                quote_lines.push(
                    lines[i]
                        .trim()
                        .strip_prefix('>')
                        .unwrap_or("")
                        .trim_start(),
                );
                i += 1;
            }
            if depth >= super::MAX_AST_NESTING_DEPTH {
                // Flatten arbitrarily deep blockquotes iteratively to prevent stack overflow
                // and keep CBOR nesting under MAX_CBOR_DEPTH.
                let flattened: Vec<&str> = quote_lines
                    .into_iter()
                    .map(|mut l| {
                        while let Some(rest) = l.trim_start().strip_prefix('>') {
                            l = rest;
                        }
                        l.trim()
                    })
                    .filter(|l| !l.is_empty())
                    .collect();
                if !flattened.is_empty() {
                    blocks.push(Block::Paragraph {
                        c: parse_inline_markdown_depth(&flattened.join(" "), depth),
                        align: None,
                    });
                }
            } else {
                let (inner, inner_fn) =
                    parse_markdown_blocks_depth(&quote_lines.join("\n"), depth + 1);
                footnotes.extend(inner_fn);
                if !inner.is_empty() {
                    blocks.push(Block::BlockQuote { blocks: inner });
                }
            }
            continue;
        }

        // Markdown pipe table (header + `|---|---|` separator + rows)
        if trimmed.contains('|')
            && i + 1 < lines.len()
            && is_pipe_table_separator(lines[i + 1].trim())
        {
            let header_cells = split_pipe_row(trimmed)
                .into_iter()
                .map(|c| parse_inline_markdown_depth(&c, depth))
                .collect::<Vec<_>>();
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() {
                let row_line = lines[i].trim();
                if row_line.is_empty() || !row_line.contains('|') {
                    break;
                }
                rows.push(
                    split_pipe_row(row_line)
                        .into_iter()
                        .map(|c| parse_inline_markdown_depth(&c, depth))
                        .collect(),
                );
                i += 1;
            }
            blocks.push(Block::Table {
                caption: None,
                headers: vec![header_cells],
                rows,
            });
            continue;
        }

        // List items (`- `, `* `, `+ `, `1. `)
        if let Some((ordered, start, _)) = parse_list_prefix(trimmed) {
            let mut items: Vec<Vec<Block>> = Vec::new();
            while i < lines.len() {
                let lt = lines[i].trim();
                if let Some((item_ord, _, content)) = parse_list_prefix(lt) {
                    if item_ord != ordered {
                        break;
                    }
                    items.push(vec![Block::Paragraph {
                        c: parse_inline_markdown_depth(content, depth),
                        align: None,
                    }]);
                    i += 1;
                } else {
                    break;
                }
            }
            blocks.push(Block::List {
                ordered,
                start,
                items,
            });
            continue;
        }

        // Default: accumulate paragraph lines until blank line or structural delimiter
        let mut para_lines = vec![trimmed];
        i += 1;
        while i < lines.len() {
            let nt = lines[i].trim();
            if nt.is_empty()
                || nt.starts_with('#')
                || nt.starts_with("```")
                || nt.starts_with("$$")
                || nt.starts_with('>')
                || is_thematic_break(nt)
                || parse_list_prefix(nt).is_some()
                || parse_page_comment(nt).is_some()
                || parse_footnote_definition(nt).is_some()
            {
                break;
            }
            para_lines.push(nt);
            i += 1;
        }
        blocks.push(Block::Paragraph {
            c: parse_inline_markdown_depth(&para_lines.join(" "), depth),
            align: None,
        });
    }

    (blocks, footnotes)
}

/// Parses inline Markdown spans (`**bold**`, `*italic*`, `` `code` ``, `$math$`, `[text](url)`, `[^fn]`).
pub fn parse_inline_markdown(input: &str) -> Vec<Inline> {
    parse_inline_markdown_depth(input, 0)
}

fn parse_inline_markdown_depth(input: &str, depth: usize) -> Vec<Inline> {
    if depth >= super::MAX_AST_NESTING_DEPTH {
        return vec![Inline::Text {
            v: input.to_owned(),
        }];
    }
    let mut out: Vec<Inline> = Vec::new();
    let mut buf = String::new();
    let bytes = input.as_bytes();
    let mut i = 0usize;

    let flush_text = |buf: &mut String, out: &mut Vec<Inline>| {
        if !buf.is_empty() {
            out.push(Inline::Text {
                v: std::mem::take(buf),
            });
        }
    };

    while i < bytes.len() {
        // Inline code: `...`
        if bytes[i] == b'`' {
            if let Some(end) = input[i + 1..].find('`') {
                flush_text(&mut buf, &mut out);
                out.push(Inline::Code {
                    v: input[i + 1..i + 1 + end].to_owned(),
                });
                i = i + 2 + end;
                continue;
            }
        }

        // Inline LaTeX math: `$...$` (not `$$`, and skip currency prose like `$100 or $200`)
        if bytes[i] == b'$' && bytes.get(i + 1) != Some(&b'$') {
            if let Some(end) = input[i + 1..].find('$') {
                let inner = &input[i + 1..i + 1 + end];
                let trailing = bytes.get(i + 2 + end).copied();
                if is_likely_inline_math_span(inner, trailing) {
                    flush_text(&mut buf, &mut out);
                    out.push(Inline::MathInline {
                        syntax: MathSyntax::Latex,
                        source: inner.to_owned(),
                    });
                    i = i + 2 + end;
                    continue;
                }
            }
        }

        // Strong: `**...**`
        if input[i..].starts_with("**") {
            if let Some(end) = input[i + 2..].find("**") {
                flush_text(&mut buf, &mut out);
                out.push(Inline::Strong {
                    c: parse_inline_markdown_depth(&input[i + 2..i + 2 + end], depth + 1),
                });
                i = i + 4 + end;
                continue;
            }
        }

        // Emphasis: `*...*`
        if bytes[i] == b'*' && bytes.get(i + 1) != Some(&b'*') {
            if let Some(end) = input[i + 1..].find('*') {
                let inner = &input[i + 1..i + 1 + end];
                if !inner.is_empty() && !inner.starts_with(' ') {
                    flush_text(&mut buf, &mut out);
                    out.push(Inline::Emphasis {
                        c: parse_inline_markdown_depth(inner, depth + 1),
                    });
                    i = i + 2 + end;
                    continue;
                }
            }
        }

        // Footnote reference: `[^id]`
        if input[i..].starts_with("[^") {
            if let Some(end) = input[i + 2..].find(']') {
                let fn_id = input[i + 2..i + 2 + end].trim();
                if !fn_id.is_empty() && !fn_id.contains(' ') {
                    flush_text(&mut buf, &mut out);
                    out.push(Inline::FootnoteRef {
                        id: fn_id.to_owned(),
                    });
                    i = i + 3 + end;
                    continue;
                }
            }
        }

        // Markdown link: `[label](href)`
        if bytes[i] == b'[' {
            if let Some(close_br) = input[i + 1..].find("](") {
                let label = &input[i + 1..i + 1 + close_br];
                let href_start = i + 1 + close_br + 2;
                if let Some(close_par) = input[href_start..].find(')') {
                    let href = input[href_start..href_start + close_par].trim();
                    if !href.is_empty() {
                        flush_text(&mut buf, &mut out);
                        out.push(Inline::Link {
                            href: href.to_owned(),
                            c: parse_inline_markdown_depth(label, depth + 1),
                        });
                        i = href_start + close_par + 1;
                        continue;
                    }
                }
            }
        }

        let ch = input[i..].chars().next().unwrap();
        buf.push(ch);
        i += ch.len_utf8();
    }

    flush_text(&mut buf, &mut out);
    if out.is_empty() {
        out.push(Inline::Text { v: String::new() });
    }
    out
}

fn is_likely_inline_math_span(inner: &str, trailing_byte: Option<u8>) -> bool {
    if inner.is_empty()
        || inner.starts_with(char::is_whitespace)
        || inner.ends_with(char::is_whitespace)
        || inner.contains('\n')
    {
        return false;
    }
    if inner.as_bytes()[0].is_ascii_digit() {
        // Reject currency pairs like `$100 or $200` where closing `$` immediately precedes a digit.
        if trailing_byte.is_some_and(|b| b.is_ascii_digit()) {
            return false;
        }
        let has_explicit_math = inner
            .bytes()
            .any(|b| matches!(b, b'\\' | b'^' | b'_' | b'=' | b'<' | b'>' | b'+' | b'*' | b'/'));
        if !has_explicit_math {
            let after_num =
                inner.trim_start_matches(|c: char| c.is_ascii_digit() || c == ',' || c == '.');
            if let Some(first) = after_num.chars().next() {
                if first.is_whitespace() {
                    let word_part = after_num.trim_start();
                    if word_part.starts_with(|c: char| c.is_ascii_alphabetic()) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// Partitions a flat list of [`Block`] nodes into seekable [`CanonicalChapter`] units
/// (breaking on level 1/2 headings or when a chapter exceeds [`TARGET_CHAPTER_CHARS`]).
pub(crate) fn split_blocks_into_chapters(
    blocks: Vec<Block>,
    fallback_title: &str,
) -> (Vec<CanonicalChapter>, Vec<TocEntry>) {
    if blocks.is_empty() {
        let ch = CanonicalChapter {
            id: "ch-1".into(),
            title: fallback_title.to_owned(),
            blocks: vec![],
        };
        let toc = vec![TocEntry {
            title: ch.title.clone(),
            level: 1,
            chapter_index: 0,
            block_index: Some(0),
        }];
        return (vec![ch], toc);
    }

    let mut chapters: Vec<CanonicalChapter> = Vec::new();
    let mut toc: Vec<TocEntry> = Vec::new();
    let mut cur_blocks: Vec<Block> = Vec::new();
    let mut cur_title = String::new();
    let mut cur_chars = 0usize;

    let flush = |chapters: &mut Vec<CanonicalChapter>,
                 toc: &mut Vec<TocEntry>,
                 cur_blocks: &mut Vec<Block>,
                 cur_title: &mut String,
                 cur_chars: &mut usize| {
        if cur_blocks.is_empty() {
            return;
        }
        let idx = chapters.len();
        let title = if cur_title.trim().is_empty() {
            if idx == 0 {
                fallback_title.to_owned()
            } else {
                format!("Section {}", idx + 1)
            }
        } else {
            std::mem::take(cur_title)
        };
        toc.push(TocEntry {
            title: title.clone(),
            level: 1,
            chapter_index: idx as u32,
            block_index: Some(0),
        });
        chapters.push(CanonicalChapter {
            id: format!("ch-{}", idx + 1),
            title,
            blocks: std::mem::take(cur_blocks),
        });
        *cur_chars = 0;
    };

    for block in blocks {
        let is_major_heading = matches!(&block, Block::Heading { level, .. } if *level <= 2);
        let has_substantive_content = cur_blocks
            .iter()
            .any(|b| !matches!(b, Block::PageBreak { .. } | Block::ThematicBreak));
        if is_major_heading && has_substantive_content {
            flush(
                &mut chapters,
                &mut toc,
                &mut cur_blocks,
                &mut cur_title,
                &mut cur_chars,
            );
        }
        if cur_title.is_empty() {
            if let Block::Heading { c, .. } = &block {
                let mut htxt = String::new();
                crate::model::append_inlines_plain_text(c, &mut htxt);
                let trimmed = htxt.trim();
                if !trimmed.is_empty() {
                    cur_title = trimmed.to_owned();
                }
            }
        }
        let mut tmp = String::new();
        crate::model::append_block_plain_text(&block, &mut tmp);
        cur_chars += tmp.len();
        cur_blocks.push(block);

        if cur_chars >= TARGET_CHAPTER_CHARS {
            flush(
                &mut chapters,
                &mut toc,
                &mut cur_blocks,
                &mut cur_title,
                &mut cur_chars,
            );
        }
    }

    flush(
        &mut chapters,
        &mut toc,
        &mut cur_blocks,
        &mut cur_title,
        &mut cur_chars,
    );
    (chapters, toc)
}

fn parse_atx_heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = line[hashes..].strip_prefix(' ')?;
    let title = rest.trim().trim_end_matches('#').trim();
    if title.is_empty() {
        None
    } else {
        Some((hashes as u8, title))
    }
}

fn is_thematic_break(line: &str) -> bool {
    let clean: String = line.chars().filter(|c| !c.is_whitespace()).collect();
    clean.len() >= 3
        && (clean.bytes().all(|b| b == b'-')
            || clean.bytes().all(|b| b == b'*')
            || clean.bytes().all(|b| b == b'_'))
}

fn parse_list_prefix(line: &str) -> Option<(bool, u32, &str)> {
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(marker) {
            return Some((false, 1, rest.trim()));
        }
    }
    let digits = line.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 && digits <= 5 {
        if let Some(rest) = line[digits..].strip_prefix(". ") {
            if let Ok(num) = line[..digits].parse::<u32>() {
                return Some((true, num, rest.trim()));
            }
        }
    }
    None
}

fn is_pipe_table_separator(line: &str) -> bool {
    let clean = line.trim().trim_matches('|');
    !clean.is_empty()
        && clean
            .split('|')
            .all(|seg| {
                let s = seg.trim();
                !s.is_empty() && s.bytes().all(|b| matches!(b, b'-' | b':'))
            })
}

fn split_pipe_row(line: &str) -> Vec<String> {
    line.trim()
        .trim_matches('|')
        .split('|')
        .map(|c| c.trim().to_owned())
        .collect()
}

fn parse_footnote_definition(line: &str) -> Option<(String, &str)> {
    let rest = line.strip_prefix("[^")?;
    let (id, after) = rest.split_once("]:")?;
    let clean_id = id.trim();
    if clean_id.is_empty() || clean_id.contains(' ') {
        None
    } else {
        Some((clean_id.to_owned(), after.trim()))
    }
}

/// Parses `<!-- page: 42 -->` or `<!-- page: iv confidence: 82 -->` markers.
pub(crate) fn parse_page_comment(line: &str) -> Option<(String, Option<u32>, Option<u8>)> {
    let inner = line.strip_prefix("<!--")?.strip_suffix("-->")?.trim();
    let lower = inner.to_ascii_lowercase();
    let rest = if lower.starts_with("page:") || lower.starts_with("page ") {
        inner[5..].trim()
    } else {
        return None;
    };
    let mut parts = rest.split_whitespace();
    let label = parts.next()?.to_owned();
    let fac_page = label.parse::<u32>().ok();
    let mut conf = None;
    let remaining: Vec<&str> = parts.collect();
    for w in remaining.windows(2) {
        if w[0].trim_end_matches(':').eq_ignore_ascii_case("confidence") {
            if let Ok(v) = w[1].trim_end_matches('%').parse::<u8>() {
                conf = Some(v.min(100));
            }
        }
    }
    Some((label, fac_page, conf))
}
