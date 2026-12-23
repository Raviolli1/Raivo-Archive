//! On-the-fly XSS-safe HTML renderer for [`CanonicalBook`] chapters.
//!
//! Supports:
//! - Full semantic AST blocks (headings, paragraphs, blockquotes, poetry stanzas,
//!   syntax-tagged code, LaTeX/Typst/MathML math nodes, tables, ordered/unordered lists)
//! - Academic print page-number anchors (`<span class="rbook-page-anchor">`)
//! - Tier 2 inline Base64 data URIs OR lazy placeholder `<figure data-asset-sha256="...">`
//! - Automatic Tier 3 facsimile fallback banners when a page's OCR confidence falls below
//!   the configured threshold
//! - Per-chapter referenced footnotes rendered cleanly at the bottom of the chapter

use std::collections::{BTreeSet, HashMap};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::model::{
    append_block_plain_text, Block, CanonicalBook, CanonicalChapter, Inline, MathSyntax, TextAlign,
    DEFAULT_OCR_CONFIDENCE_THRESHOLD,
};
use crate::render::{
    escape_xml, is_safe_raster_image_mime, normalize_raster_image_mime, sanitize_href,
    sanitize_lang_tag, stylesheet_for_preset, AssetBlob,
};

/// Configuration knobs for on-the-fly HTML chapter rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlRenderOptions {
    /// Emit a Tier 3 facsimile peek banner whenever a page break has `ocr_confidence < threshold`.
    pub ocr_warning_threshold: u8,
    /// Render print page-number anchor badges inline.
    pub include_page_anchors: bool,
    /// Embed resolved Tier 2 [`AssetBlob`] bytes directly as `data:<mime>;base64,...` URIs.
    pub inline_assets_as_data_uri: bool,
}

impl Default for HtmlRenderOptions {
    fn default() -> Self {
        Self {
            ocr_warning_threshold: DEFAULT_OCR_CONFIDENCE_THRESHOLD,
            include_page_anchors: true,
            inline_assets_as_data_uri: true,
        }
    }
}

/// Rendered HTML output for a single [`CanonicalChapter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedHtmlChapter {
    pub index: usize,
    pub id: String,
    pub title: String,
    pub body_html: String,
    pub word_count: usize,
}

/// Renders all chapters of a [`CanonicalBook`] into XSS-safe HTML chapters.
pub fn render_book_html_chapters(
    book: &CanonicalBook,
    assets: &HashMap<String, AssetBlob>,
    opts: &HtmlRenderOptions,
) -> Vec<RenderedHtmlChapter> {
    book.chapters
        .iter()
        .enumerate()
        .map(|(index, chapter)| render_single_chapter(book, index, chapter, assets, opts))
        .collect()
}

/// Renders a single 0-indexed chapter of a [`CanonicalBook`] into XSS-safe HTML.
pub fn render_chapter_html(
    book: &CanonicalBook,
    chapter_index: usize,
    assets: &HashMap<String, AssetBlob>,
    opts: &HtmlRenderOptions,
) -> Option<RenderedHtmlChapter> {
    let chapter = book.chapters.get(chapter_index)?;
    Some(render_single_chapter(book, chapter_index, chapter, assets, opts))
}

/// Renders an entire [`CanonicalBook`] (+ optional Tier 2 assets) into a self-contained,
/// zero-JS, XSS-safe standalone HTML5 document ready for browsers, e-readers, or archival export.
pub fn render_standalone_html(
    book: &CanonicalBook,
    assets: &HashMap<String, AssetBlob>,
    opts: &HtmlRenderOptions,
) -> String {
    let lang = sanitize_lang_tag(book.metadata.language.as_deref());
    let preset_css = stylesheet_for_preset(book.style_preset, &book.style_overrides);
    let chapters = render_book_html_chapters(book, assets, opts);

    let mut out = String::with_capacity(16 * 1024);
    out.push_str("<!DOCTYPE html>\n<html lang=\"");
    out.push_str(&escape_xml(&lang));
    out.push_str("\">\n<head>\n<meta charset=\"UTF-8\" />\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\" />\n<title>");
    out.push_str(&escape_xml(&book.metadata.title));
    out.push_str("</title>\n<style>\n");
    out.push_str(&preset_css);
    out.push_str(
        "\n:root{color-scheme:light dark;}\n\
         body{max-width:740px;margin:2.2rem auto;padding:0 1.25rem 4rem;color:#1b1a17;background:#fbfaf7;}\n\
         header.rbook-header{border-bottom:1px solid #d8d3c8;padding-bottom:1.4rem;margin-bottom:2rem;text-align:center;}\n\
         header.rbook-header h1{margin:0 0 0.4rem;text-indent:0;}\n\
         header.rbook-header .rbook-authors{margin:0.2rem 0;font-size:1.05rem;opacity:0.82;text-indent:0;}\n\
         header.rbook-header .rbook-meta{margin:0.35rem 0 0;font-size:0.85rem;opacity:0.65;text-indent:0;}\n\
         header.rbook-header .rbook-cover{max-width:260px;max-height:380px;width:auto;height:auto;border-radius:6px;margin:0 auto 1rem;display:block;box-shadow:0 6px 20px rgba(0,0,0,0.14);}\n\
         nav.rbook-toc{margin:0 0 2.2rem;padding:1rem 1.25rem;border:1px solid #d8d3c8;border-radius:8px;}\n\
         nav.rbook-toc h2{margin:0 0 0.6rem;font-size:0.95rem;text-transform:uppercase;letter-spacing:0.06em;}\n\
         nav.rbook-toc ol{margin:0;padding-left:1.3rem;}\n\
         nav.rbook-toc li{margin:0.25rem 0;}\n\
         section.rbook-chapter{margin-bottom:2.8rem;padding-top:0.5rem;}\n\
         .rbook-facsimile-banner{margin:0.9rem 0;padding:0.6rem 0.9rem;border-left:3px solid #b45309;background:rgba(180,83,9,0.08);font-size:0.88rem;}\n\
         @media (prefers-color-scheme: dark){\n\
           body{color:#ebe7de;background:#161513;}\n\
           header.rbook-header,nav.rbook-toc,.rbook-footnotes{border-color:#34312b;}\n\
           pre{background:#23211d;}\n\
           table.rbook-table th,table.rbook-table td{border-color:#3c3830;}\n\
         }\n",
    );
    out.push_str("</style>\n</head>\n<body>\n<header class=\"rbook-header\">\n");

    if opts.inline_assets_as_data_uri {
        if let Some(ref cover_sha) = book.metadata.cover_asset_sha256 {
            if let Some(blob) = assets.get(cover_sha) {
                if is_safe_raster_image_mime(&blob.mime_type) {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&blob.bytes);
                    let mime = normalize_raster_image_mime(&blob.mime_type);
                    out.push_str(&format!(
                        "<img class=\"rbook-cover\" src=\"data:{};base64,{b64}\" alt=\"Cover of {}\" />\n",
                        escape_xml(&mime),
                        escape_xml(&book.metadata.title)
                    ));
                }
            }
        }
    }

    out.push_str("<h1>");
    out.push_str(&escape_xml(&book.metadata.title));
    out.push_str("</h1>\n");

    if !book.metadata.authors.is_empty() {
        out.push_str("<p class=\"rbook-authors\">");
        out.push_str(&escape_xml(&book.metadata.authors.join(", ")));
        out.push_str("</p>\n");
    }

    let mut meta_parts: Vec<String> = Vec::new();
    if let Some(y) = book.metadata.year {
        meta_parts.push(y.to_string());
    }
    if let Some(ref pub_name) = book.metadata.publisher {
        if !pub_name.trim().is_empty() {
            meta_parts.push(pub_name.trim().to_owned());
        }
    }
    if !meta_parts.is_empty() {
        out.push_str("<p class=\"rbook-meta\">");
        out.push_str(&escape_xml(&meta_parts.join(" · ")));
        out.push_str("</p>\n");
    }
    out.push_str("</header>\n");

    if chapters.len() > 1 {
        out.push_str("<nav class=\"rbook-toc\" aria-label=\"Table of Contents\">\n<h2>Contents</h2>\n<ol>\n");
        for ch in &chapters {
            out.push_str(&format!(
                "<li><a href=\"#ch-{}\">{}</a></li>\n",
                ch.index + 1,
                escape_xml(&ch.title)
            ));
        }
        out.push_str("</ol>\n</nav>\n");
    }

    out.push_str("<main>\n");
    for ch in &chapters {
        out.push_str(&format!(
            "<section class=\"rbook-chapter\" id=\"ch-{}\">\n{}</section>\n",
            ch.index + 1,
            ch.body_html
        ));
    }
    out.push_str("</main>\n</body>\n</html>\n");
    out
}

const MAX_HTML_RENDER_DEPTH: usize = 64;

fn render_single_chapter(
    book: &CanonicalBook,
    index: usize,
    chapter: &CanonicalChapter,
    assets: &HashMap<String, AssetBlob>,
    opts: &HtmlRenderOptions,
) -> RenderedHtmlChapter {
    let mut html = String::with_capacity(4096);
    let mut referenced_footnotes = BTreeSet::new();
    let mut plain = String::new();

    for block in &chapter.blocks {
        append_block_plain_text(block, &mut plain);
        plain.push('\n');
        render_block_html(block, assets, opts, &mut referenced_footnotes, &mut html, 0);
    }

    // Append chapter-local footnotes if any references resolve in `book.footnotes`
    let resolved_notes: Vec<(&String, &Vec<Block>)> = referenced_footnotes
        .iter()
        .filter_map(|id| book.footnotes.get(id).map(|b| (id, b)))
        .collect();
    if !resolved_notes.is_empty() {
        html.push_str("<section class=\"rbook-footnotes\"><ol>\n");
        let mut dummy = BTreeSet::new();
        for (id, note_blocks) in resolved_notes {
            html.push_str(&format!("<li id=\"fn-{}\">", escape_xml(id)));
            for nb in note_blocks {
                render_block_html(nb, assets, opts, &mut dummy, &mut html, 0);
            }
            html.push_str("</li>\n");
        }
        html.push_str("</ol></section>\n");
    }

    RenderedHtmlChapter {
        index,
        id: chapter.id.clone(),
        title: chapter.title.clone(),
        body_html: html,
        word_count: plain.split_whitespace().count(),
    }
}

fn render_block_html(
    block: &Block,
    assets: &HashMap<String, AssetBlob>,
    opts: &HtmlRenderOptions,
    fn_refs: &mut BTreeSet<String>,
    out: &mut String,
    depth: usize,
) {
    if depth >= MAX_HTML_RENDER_DEPTH {
        return;
    }
    match block {
        Block::Heading { level, id, c } => {
            let lvl = (*level).clamp(1, 6);
            if let Some(id_val) = id {
                out.push_str(&format!("<h{lvl} id=\"{}\">", escape_xml(id_val)));
            } else {
                out.push_str(&format!("<h{lvl}>"));
            }
            render_inlines_html(c, assets, opts, fn_refs, out, depth + 1);
            out.push_str(&format!("</h{lvl}>\n"));
        }
        Block::Paragraph { c, align } => {
            match align {
                Some(TextAlign::Center) => out.push_str("<p class=\"rbook-align-center\">"),
                Some(TextAlign::End) => out.push_str("<p class=\"rbook-align-end\">"),
                Some(TextAlign::Justify) => out.push_str("<p class=\"rbook-align-justify\">"),
                Some(TextAlign::Start) | None => out.push_str("<p>"),
            }
            render_inlines_html(c, assets, opts, fn_refs, out, depth + 1);
            out.push_str("</p>\n");
        }
        Block::BlockQuote { blocks } => {
            out.push_str("<blockquote>\n");
            for b in blocks {
                render_block_html(b, assets, opts, fn_refs, out, depth + 1);
            }
            out.push_str("</blockquote>\n");
        }
        Block::Poem { title, stanzas } => {
            out.push_str("<div class=\"rbook-poem\">\n");
            if let Some(t) = title {
                out.push_str("<h4 class=\"rbook-poem-title\">");
                render_inlines_html(t, assets, opts, fn_refs, out, depth + 1);
                out.push_str("</h4>\n");
            }
            for stanza in stanzas {
                out.push_str("<div class=\"rbook-stanza\">\n");
                for line in stanza {
                    out.push_str("<p class=\"rbook-verse\">");
                    render_inlines_html(line, assets, opts, fn_refs, out, depth + 1);
                    out.push_str("</p>\n");
                }
                out.push_str("</div>\n");
            }
            out.push_str("</div>\n");
        }
        Block::CodeBlock { language, code } => {
            if let Some(lang) = language {
                out.push_str(&format!(
                    "<pre><code class=\"language-{}\">{}</code></pre>\n",
                    escape_xml(lang),
                    escape_xml(code)
                ));
            } else {
                out.push_str(&format!("<pre><code>{}</code></pre>\n", escape_xml(code)));
            }
        }
        Block::MathBlock {
            syntax,
            source,
            label,
        } => {
            let syn = math_syntax_tag(*syntax);
            out.push_str(&format!(
                "<div class=\"rbook-math-block\" data-math-syntax=\"{syn}\">{}",
                escape_xml(source)
            ));
            if let Some(lbl) = label {
                out.push_str(&format!(
                    "<span class=\"rbook-math-label\">({})</span>",
                    escape_xml(lbl)
                ));
            }
            out.push_str("</div>\n");
        }
        Block::Table {
            caption,
            headers,
            rows,
        } => {
            out.push_str("<table class=\"rbook-table\">\n");
            if let Some(cap) = caption {
                out.push_str("<caption>");
                render_inlines_html(cap, assets, opts, fn_refs, out, depth + 1);
                out.push_str("</caption>\n");
            }
            if !headers.is_empty() {
                out.push_str("<thead>\n");
                for row in headers {
                    out.push_str("<tr>");
                    for cell in row {
                        out.push_str("<th>");
                        render_inlines_html(cell, assets, opts, fn_refs, out, depth + 1);
                        out.push_str("</th>");
                    }
                    out.push_str("</tr>\n");
                }
                out.push_str("</thead>\n");
            }
            if !rows.is_empty() {
                out.push_str("<tbody>\n");
                for row in rows {
                    out.push_str("<tr>");
                    for cell in row {
                        out.push_str("<td>");
                        render_inlines_html(cell, assets, opts, fn_refs, out, depth + 1);
                        out.push_str("</td>");
                    }
                    out.push_str("</tr>\n");
                }
                out.push_str("</tbody>\n");
            }
            out.push_str("</table>\n");
        }
        Block::List {
            ordered,
            start,
            items,
        } => {
            if *ordered {
                if *start != 1 {
                    out.push_str(&format!("<ol start=\"{start}\">\n"));
                } else {
                    out.push_str("<ol>\n");
                }
            } else {
                out.push_str("<ul>\n");
            }
            for item_blocks in items {
                out.push_str("<li>");
                for b in item_blocks {
                    render_block_html(b, assets, opts, fn_refs, out, depth + 1);
                }
                out.push_str("</li>\n");
            }
            out.push_str(if *ordered { "</ol>\n" } else { "</ul>\n" });
        }
        Block::Figure {
            asset_sha256,
            alt,
            caption,
            width_pct,
        } => {
            let style_attr = width_pct
                .map(|w| format!(" style=\"max-width:{}%\"", w.clamp(10, 100)))
                .unwrap_or_default();
            if opts.inline_assets_as_data_uri {
                if let Some(blob) = assets.get(asset_sha256) {
                    if is_safe_raster_image_mime(&blob.mime_type) {
                        let safe_mime = normalize_raster_image_mime(&blob.mime_type);
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&blob.bytes);
                        out.push_str(&format!(
                            "<figure class=\"rbook-figure\" data-asset-sha256=\"{}\"><img src=\"data:{safe_mime};base64,{b64}\" alt=\"{}\"{style_attr} />",
                            escape_xml(asset_sha256),
                            escape_xml(alt)
                        ));
                    } else {
                        emit_lazy_figure_placeholder(asset_sha256, alt, out);
                    }
                } else {
                    emit_lazy_figure_placeholder(asset_sha256, alt, out);
                }
            } else {
                emit_lazy_figure_placeholder(asset_sha256, alt, out);
            }
            if let Some(cap) = caption {
                out.push_str("<figcaption>");
                render_inlines_html(cap, assets, opts, fn_refs, out, depth + 1);
                out.push_str("</figcaption>");
            }
            out.push_str("</figure>\n");
        }
        Block::PageBreak {
            print_label,
            facsimile_page,
            ocr_confidence,
        } => {
            if opts.include_page_anchors {
                let fac_attr = facsimile_page
                    .map(|p| format!(" data-facsimile-page=\"{p}\""))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "<span class=\"rbook-page-anchor\" data-print-page=\"{}\"{fac_attr}>p. {}</span>\n",
                    escape_xml(print_label),
                    escape_xml(print_label)
                ));
            }
            if let Some(conf) = ocr_confidence {
                if *conf < opts.ocr_warning_threshold {
                    let page_num = facsimile_page.unwrap_or(1);
                    out.push_str(&format!(
                        "<div class=\"rbook-facsimile-banner\" data-facsimile-page=\"{page_num}\" data-ocr-confidence=\"{conf}\">Low OCR confidence ({conf}%) on page {} — Tier 3 original scan available.</div>\n",
                        escape_xml(print_label)
                    ));
                }
            }
        }
        Block::ThematicBreak => out.push_str("<hr class=\"rbook-hr\" />\n"),
    }
}

fn emit_lazy_figure_placeholder(asset_sha256: &str, alt: &str, out: &mut String) {
    let label = if alt.trim().is_empty() {
        "Tier 2 Figure (fetch on demand)"
    } else {
        alt
    };
    out.push_str(&format!(
        "<figure class=\"rbook-figure rbook-figure-lazy\" data-asset-sha256=\"{}\"><div class=\"rbook-asset-placeholder\">{}</div>",
        escape_xml(asset_sha256),
        escape_xml(label)
    ));
}

fn render_inlines_html(
    inlines: &[Inline],
    assets: &HashMap<String, AssetBlob>,
    opts: &HtmlRenderOptions,
    fn_refs: &mut BTreeSet<String>,
    out: &mut String,
    depth: usize,
) {
    if depth >= MAX_HTML_RENDER_DEPTH {
        return;
    }
    for inline in inlines {
        match inline {
            Inline::Text { v } => out.push_str(&escape_xml(v)),
            Inline::Emphasis { c } => {
                out.push_str("<em>");
                render_inlines_html(c, assets, opts, fn_refs, out, depth + 1);
                out.push_str("</em>");
            }
            Inline::Strong { c } => {
                out.push_str("<strong>");
                render_inlines_html(c, assets, opts, fn_refs, out, depth + 1);
                out.push_str("</strong>");
            }
            Inline::Code { v } => {
                out.push_str("<code>");
                out.push_str(&escape_xml(v));
                out.push_str("</code>");
            }
            Inline::Superscript { c } => {
                out.push_str("<sup>");
                render_inlines_html(c, assets, opts, fn_refs, out, depth + 1);
                out.push_str("</sup>");
            }
            Inline::Subscript { c } => {
                out.push_str("<sub>");
                render_inlines_html(c, assets, opts, fn_refs, out, depth + 1);
                out.push_str("</sub>");
            }
            Inline::MathInline { syntax, source } => {
                out.push_str(&format!(
                    "<span class=\"rbook-math-inline\" data-math-syntax=\"{}\">{}</span>",
                    math_syntax_tag(*syntax),
                    escape_xml(source)
                ));
            }
            Inline::FootnoteRef { id } => {
                fn_refs.insert(id.clone());
                let esc = escape_xml(id);
                out.push_str(&format!(
                    "<sup><a class=\"rbook-noteref\" href=\"#fn-{esc}\">[{esc}]</a></sup>"
                ));
            }
            Inline::Link { href, c } => {
                if let Some(safe) = sanitize_href(href) {
                    out.push_str(&format!(
                        "<a href=\"{}\" rel=\"noopener noreferrer\">",
                        escape_xml(safe)
                    ));
                    render_inlines_html(c, assets, opts, fn_refs, out, depth + 1);
                    out.push_str("</a>");
                } else {
                    render_inlines_html(c, assets, opts, fn_refs, out, depth + 1);
                }
            }
            Inline::InlineImage { asset_sha256, alt } => {
                if opts.inline_assets_as_data_uri {
                    if let Some(blob) = assets.get(asset_sha256) {
                        if is_safe_raster_image_mime(&blob.mime_type) {
                            let safe_mime = normalize_raster_image_mime(&blob.mime_type);
                            let b64 = base64::engine::general_purpose::STANDARD.encode(&blob.bytes);
                            out.push_str(&format!(
                                "<img class=\"rbook-inline-img\" data-asset-sha256=\"{}\" src=\"data:{safe_mime};base64,{b64}\" alt=\"{}\" />",
                                escape_xml(asset_sha256),
                                escape_xml(alt)
                            ));
                            continue;
                        }
                    }
                }
                out.push_str(&format!(
                    "<span class=\"rbook-inline-img-lazy\" data-asset-sha256=\"{}\">[{}]</span>",
                    escape_xml(asset_sha256),
                    escape_xml(if alt.is_empty() { "image" } else { alt })
                ));
            }
            Inline::SoftBreak => out.push_str("<br />"),
        }
    }
}

fn math_syntax_tag(syntax: MathSyntax) -> &'static str {
    match syntax {
        MathSyntax::Latex => "latex",
        MathSyntax::Typst => "typst",
        MathSyntax::MathMl => "mathml",
    }
}
