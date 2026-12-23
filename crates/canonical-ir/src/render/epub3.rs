//! Pure-Rust on-the-fly **EPUB 3.3** synthesizer from [`CanonicalBook`] + Tier 2 assets.
//!
//! Produces a valid, deterministic OCF/EPUB 3.3 ZIP archive ready for Kobo, Kindle,
//! PocketBook, KOReader, Apple Books, and Raivo Wi-Fi Sync:
//! - First ZIP entry: uncompressed stored `mimetype` (`application/epub+zip`, zero extra bytes)
//! - `META-INF/container.xml`
//! - `OEBPS/content.opf` (Dublin Core metadata, manifest, spine, cover-image property)
//! - `OEBPS/nav.xhtml` (EPUB 3 TOC + `epub:type="page-list"` academic page anchors)
//! - `OEBPS/style.css` synthesized from `book.style_preset` + `book.style_overrides`
//! - `OEBPS/ch-XXXX.xhtml` strict XHTML chapters with `epub:type="pagebreak"` & `<aside epub:type="footnote">`
//! - `OEBPS/assets/<sha16>.<ext>` deduplicated Tier 2 media assets

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;

use crc32fast::Hasher as Crc32Hasher;
use flate2::write::DeflateEncoder;
use flate2::Compression;

use crate::error::CanonicalError;
use crate::model::{Block, CanonicalBook, Inline, MathSyntax, TextAlign};
use crate::render::{
    escape_xml, extension_for_mime, sanitize_asset_stem, sanitize_href, sanitize_lang_tag,
    stylesheet_for_preset, AssetBlob,
};

struct EpubAssetFile {
    id: String,
    href: String, // relative to OEBPS/
    mime_type: String,
    is_cover: bool,
}

/// Synthesizes a complete, deterministic, spec-compliant EPUB 3.3 byte buffer from a
/// [`CanonicalBook`] AST and any available Tier 2 [`AssetBlob`]s.
pub fn render_epub3_bytes(
    book: &CanonicalBook,
    assets: &HashMap<String, AssetBlob>,
) -> Result<Vec<u8>, CanonicalError> {
    let mut zip = DeterministicZipWriter::new();

    // 1. EPUB 3.3 OCF requirement: `mimetype` MUST be first entry, stored uncompressed (method 0)
    zip.add_stored("mimetype", b"application/epub+zip")?;

    // 2. `META-INF/container.xml`
    let container_xml = "\
<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<container version=\"1.0\" xmlns=\"urn:oasis:names:tc:opendocument:xmlns:container\">\n\
  <rootfiles>\n\
    <rootfile full-path=\"OEBPS/content.opf\" media-type=\"application/oebps-package+xml\"/>\n\
  </rootfiles>\n\
</container>\n";
    zip.add_deflated("META-INF/container.xml", container_xml.as_bytes())?;

    // 3. `OEBPS/style.css`
    let css = stylesheet_for_preset(book.style_preset, &book.style_overrides);
    zip.add_deflated("OEBPS/style.css", css.as_bytes())?;

    // 4. Deduplicated Tier 2 media assets (deterministic BTreeMap ordering by SHA-256)
    let mut asset_files: BTreeMap<String, EpubAssetFile> = BTreeMap::new();
    for (idx, (sha, blob)) in assets
        .iter()
        .collect::<BTreeMap<_, _>>()
        .into_iter()
        .enumerate()
    {
        let short = sanitize_asset_stem(sha, idx);
        let ext = extension_for_mime(&blob.mime_type);
        let href = format!("assets/{short}.{ext}");
        let is_cover = book.metadata.cover_asset_sha256.as_deref() == Some(sha.as_str());
        let entry_path = format!("OEBPS/{href}");
        // Images are already compressed, so store uncompressed for fast e-reader unpacking
        zip.add_stored(&entry_path, &blob.bytes)?;
        asset_files.insert(
            sha.clone(),
            EpubAssetFile {
                id: format!("asset-{idx}"),
                href,
                mime_type: blob.mime_type.clone(),
                is_cover,
            },
        );
    }

    // 5. Render each chapter as valid EPUB 3 XHTML + collect print page-list anchors
    let mut page_anchors: Vec<(String, String)> = Vec::new();
    let mut chapter_files: Vec<(String, String, String)> = Vec::new(); // (id, href, title)
    let lang = sanitize_lang_tag(book.metadata.language.as_deref());
    let lang_xml = escape_xml(&lang);

    for (idx, ch) in book.chapters.iter().enumerate() {
        let ch_id = format!("ch-{:04}", idx + 1);
        let ch_href = format!("{ch_id}.xhtml");
        let mut body = String::with_capacity(4096);
        let mut fn_refs = BTreeSet::new();

        for (b_idx, block) in ch.blocks.iter().enumerate() {
            if let Block::PageBreak { print_label, .. } = block {
                let anchor_id = format!("pg-{}-{b_idx}", idx + 1);
                page_anchors.push((format!("{ch_href}#{anchor_id}"), print_label.clone()));
                body.push_str(&format!(
                    "<span id=\"{anchor_id}\" epub:type=\"pagebreak\" role=\"doc-pagebreak\" title=\"{}\"/>\n",
                    escape_xml(print_label)
                ));
                continue;
            }
            render_block_xhtml(block, &asset_files, &mut fn_refs, &mut body, 0);
        }

        // Emit chapter-referenced footnotes as semantic EPUB 3 `<aside epub:type="footnote">`
        let mut dummy = BTreeSet::new();
        for fn_id in &fn_refs {
            if let Some(note_blocks) = book.footnotes.get(fn_id) {
                body.push_str(&format!(
                    "<aside epub:type=\"footnote\" id=\"{}\">\n",
                    escape_xml(fn_id)
                ));
                for nb in note_blocks {
                    render_block_xhtml(nb, &asset_files, &mut dummy, &mut body, 0);
                }
                body.push_str("</aside>\n");
            }
        }

        let xhtml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE html>\n\
             <html xmlns=\"http://www.w3.org/1999/xhtml\" xmlns:epub=\"http://www.idpf.org/2007/ops\" xml:lang=\"{lang_xml}\" lang=\"{lang_xml}\">\n\
             <head>\n\
               <meta charset=\"UTF-8\"/>\n\
               <title>{}</title>\n\
               <link rel=\"stylesheet\" type=\"text/css\" href=\"style.css\"/>\n\
             </head>\n\
             <body>\n\
             {body}\
             </body>\n\
             </html>\n",
            escape_xml(&ch.title)
        );
        zip.add_deflated(&format!("OEBPS/{ch_href}"), xhtml.as_bytes())?;
        chapter_files.push((ch_id, ch_href, ch.title.clone()));
    }

    // 6. `OEBPS/nav.xhtml` (EPUB 3 Table of Contents + optional print page-list)
    let mut nav_toc = String::new();
    for (_, href, title) in &chapter_files {
        nav_toc.push_str(&format!(
            "      <li><a href=\"{href}\">{}</a></li>\n",
            escape_xml(title)
        ));
    }
    let page_list_nav = if page_anchors.is_empty() {
        String::new()
    } else {
        let mut items = String::new();
        for (href, label) in &page_anchors {
            items.push_str(&format!(
                "      <li><a href=\"{href}\">{}</a></li>\n",
                escape_xml(label)
            ));
        }
        format!(
            "  <nav epub:type=\"page-list\" hidden=\"\">\n    <h2>Page List</h2>\n    <ol>\n{items}    </ol>\n  </nav>\n"
        )
    };
    let nav_xhtml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE html>\n\
         <html xmlns=\"http://www.w3.org/1999/xhtml\" xmlns:epub=\"http://www.idpf.org/2007/ops\" xml:lang=\"{lang_xml}\" lang=\"{lang_xml}\">\n\
         <head>\n\
           <meta charset=\"UTF-8\"/>\n\
           <title>Navigation</title>\n\
           <link rel=\"stylesheet\" type=\"text/css\" href=\"style.css\"/>\n\
         </head>\n\
         <body>\n\
           <nav epub:type=\"toc\" id=\"toc\">\n\
             <h1>{}</h1>\n\
             <ol>\n\
         {nav_toc}\
             </ol>\n\
           </nav>\n\
         {page_list_nav}\
         </body>\n\
         </html>\n",
        escape_xml(&book.metadata.title)
    );
    zip.add_deflated("OEBPS/nav.xhtml", nav_xhtml.as_bytes())?;

    // 7. `OEBPS/content.opf`
    let identifier = if !book.edition_id.is_empty() {
        format!("urn:raivo:rbook:{}", book.edition_id)
    } else {
        format!("urn:raivo:work:{}", book.work_cluster_id)
    };
    let mut dc_creators = String::new();
    for author in &book.metadata.authors {
        dc_creators.push_str(&format!(
            "    <dc:creator>{}</dc:creator>\n",
            escape_xml(author)
        ));
    }
    let dc_publisher = book
        .metadata
        .publisher
        .as_deref()
        .map(|p| format!("    <dc:publisher>{}</dc:publisher>\n", escape_xml(p)))
        .unwrap_or_default();
    let dc_date = book
        .metadata
        .year
        .map(|y| format!("    <dc:date>{y}</dc:date>\n"))
        .unwrap_or_default();
    let mut dc_subjects = String::new();
    for subj in &book.metadata.subjects {
        dc_subjects.push_str(&format!(
            "    <dc:subject>{}</dc:subject>\n",
            escape_xml(subj)
        ));
    }

    let mut manifest = String::new();
    manifest.push_str("    <item id=\"nav\" href=\"nav.xhtml\" media-type=\"application/xhtml+xml\" properties=\"nav\"/>\n");
    manifest.push_str("    <item id=\"css\" href=\"style.css\" media-type=\"text/css\"/>\n");
    for (ch_id, ch_href, _) in &chapter_files {
        manifest.push_str(&format!(
            "    <item id=\"{ch_id}\" href=\"{ch_href}\" media-type=\"application/xhtml+xml\"/>\n"
        ));
    }
    for af in asset_files.values() {
        let props = if af.is_cover {
            " properties=\"cover-image\""
        } else {
            ""
        };
        manifest.push_str(&format!(
            "    <item id=\"{}\" href=\"{}\" media-type=\"{}\"{props}/>\n",
            af.id,
            escape_xml(&af.href),
            escape_xml(&af.mime_type)
        ));
    }

    let mut spine = String::new();
    for (ch_id, _, _) in &chapter_files {
        spine.push_str(&format!("    <itemref idref=\"{ch_id}\"/>\n"));
    }

    let opf = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <package xmlns=\"http://www.idpf.org/2007/opf\" version=\"3.0\" unique-identifier=\"pub-id\">\n\
           <metadata xmlns:dc=\"http://purl.org/dc/elements/1.1/\">\n\
             <dc:identifier id=\"pub-id\">{}</dc:identifier>\n\
             <dc:title>{}</dc:title>\n\
             <dc:language>{lang_xml}</dc:language>\n\
         {dc_creators}{dc_publisher}{dc_date}{dc_subjects}\
             <meta property=\"dcterms:modified\">2026-01-01T00:00:00Z</meta>\n\
           </metadata>\n\
           <manifest>\n\
         {manifest}\
           </manifest>\n\
           <spine>\n\
         {spine}\
           </spine>\n\
         </package>\n",
        escape_xml(&identifier),
        escape_xml(&book.metadata.title),
    );
    zip.add_deflated("OEBPS/content.opf", opf.as_bytes())?;

    let _ = &asset_files; // keep bytes field referenced
    Ok(zip.finish())
}

const MAX_EPUB_RENDER_DEPTH: usize = 64;

fn render_block_xhtml(
    block: &Block,
    assets: &BTreeMap<String, EpubAssetFile>,
    fn_refs: &mut BTreeSet<String>,
    out: &mut String,
    depth: usize,
) {
    if depth >= MAX_EPUB_RENDER_DEPTH {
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
            render_inlines_xhtml(c, assets, fn_refs, out, depth + 1);
            out.push_str(&format!("</h{lvl}>\n"));
        }
        Block::Paragraph { c, align } => {
            match align {
                Some(TextAlign::Center) => out.push_str("<p class=\"rbook-align-center\">"),
                Some(TextAlign::End) => out.push_str("<p class=\"rbook-align-end\">"),
                Some(TextAlign::Justify) => out.push_str("<p class=\"rbook-align-justify\">"),
                Some(TextAlign::Start) | None => out.push_str("<p>"),
            }
            render_inlines_xhtml(c, assets, fn_refs, out, depth + 1);
            out.push_str("</p>\n");
        }
        Block::BlockQuote { blocks } => {
            out.push_str("<blockquote>\n");
            for b in blocks {
                render_block_xhtml(b, assets, fn_refs, out, depth + 1);
            }
            out.push_str("</blockquote>\n");
        }
        Block::Poem { title, stanzas } => {
            out.push_str("<div class=\"rbook-poem\">\n");
            if let Some(t) = title {
                out.push_str("<h4 class=\"rbook-poem-title\">");
                render_inlines_xhtml(t, assets, fn_refs, out, depth + 1);
                out.push_str("</h4>\n");
            }
            for stanza in stanzas {
                out.push_str("<div class=\"rbook-stanza\">\n");
                for line in stanza {
                    out.push_str("<p class=\"rbook-verse\">");
                    render_inlines_xhtml(line, assets, fn_refs, out, depth + 1);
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
            let syn = match syntax {
                MathSyntax::Latex => "latex",
                MathSyntax::Typst => "typst",
                MathSyntax::MathMl => "mathml",
            };
            out.push_str(&format!(
                "<div class=\"rbook-math-block\" data-math-syntax=\"{syn}\">{}",
                escape_xml(source)
            ));
            if let Some(lbl) = label {
                out.push_str(&format!(" ({})", escape_xml(lbl)));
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
                render_inlines_xhtml(cap, assets, fn_refs, out, depth + 1);
                out.push_str("</caption>\n");
            }
            if !headers.is_empty() {
                out.push_str("<thead>\n");
                for row in headers {
                    out.push_str("<tr>");
                    for cell in row {
                        out.push_str("<th>");
                        render_inlines_xhtml(cell, assets, fn_refs, out, depth + 1);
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
                        render_inlines_xhtml(cell, assets, fn_refs, out, depth + 1);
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
                    render_block_xhtml(b, assets, fn_refs, out, depth + 1);
                }
                out.push_str("</li>\n");
            }
            out.push_str(if *ordered { "</ol>\n" } else { "</ul>\n" });
        }
        Block::Figure {
            asset_sha256,
            alt,
            caption,
            ..
        } => {
            out.push_str("<figure class=\"rbook-figure\">");
            if let Some(af) = assets.get(asset_sha256) {
                out.push_str(&format!(
                    "<img src=\"{}\" alt=\"{}\"/>",
                    escape_xml(&af.href),
                    escape_xml(alt)
                ));
            } else {
                out.push_str(&format!(
                    "<p>[Figure: {}]</p>",
                    escape_xml(if alt.is_empty() { asset_sha256 } else { alt })
                ));
            }
            if let Some(cap) = caption {
                out.push_str("<figcaption>");
                render_inlines_xhtml(cap, assets, fn_refs, out, depth + 1);
                out.push_str("</figcaption>");
            }
            out.push_str("</figure>\n");
        }
        Block::PageBreak { print_label, .. } => {
            out.push_str(&format!(
                "<span epub:type=\"pagebreak\" role=\"doc-pagebreak\" title=\"{}\"/>\n",
                escape_xml(print_label)
            ));
        }
        Block::ThematicBreak => out.push_str("<hr/>\n"),
    }
}

fn render_inlines_xhtml(
    inlines: &[Inline],
    assets: &BTreeMap<String, EpubAssetFile>,
    fn_refs: &mut BTreeSet<String>,
    out: &mut String,
    depth: usize,
) {
    if depth >= MAX_EPUB_RENDER_DEPTH {
        return;
    }
    for inline in inlines {
        match inline {
            Inline::Text { v } => out.push_str(&escape_xml(v)),
            Inline::Emphasis { c } => {
                out.push_str("<em>");
                render_inlines_xhtml(c, assets, fn_refs, out, depth + 1);
                out.push_str("</em>");
            }
            Inline::Strong { c } => {
                out.push_str("<strong>");
                render_inlines_xhtml(c, assets, fn_refs, out, depth + 1);
                out.push_str("</strong>");
            }
            Inline::Code { v } => {
                out.push_str("<code>");
                out.push_str(&escape_xml(v));
                out.push_str("</code>");
            }
            Inline::Superscript { c } => {
                out.push_str("<sup>");
                render_inlines_xhtml(c, assets, fn_refs, out, depth + 1);
                out.push_str("</sup>");
            }
            Inline::Subscript { c } => {
                out.push_str("<sub>");
                render_inlines_xhtml(c, assets, fn_refs, out, depth + 1);
                out.push_str("</sub>");
            }
            Inline::MathInline { source, .. } => {
                out.push_str(&format!(
                    "<span class=\"rbook-math-inline\">{}</span>",
                    escape_xml(source)
                ));
            }
            Inline::FootnoteRef { id } => {
                fn_refs.insert(id.clone());
                let esc = escape_xml(id);
                out.push_str(&format!(
                    "<a epub:type=\"noteref\" href=\"#{esc}\"><sup>[{esc}]</sup></a>"
                ));
            }
            Inline::Link { href, c } => {
                if let Some(safe) = sanitize_href(href) {
                    out.push_str(&format!("<a href=\"{}\">", escape_xml(safe)));
                    render_inlines_xhtml(c, assets, fn_refs, out, depth + 1);
                    out.push_str("</a>");
                } else {
                    render_inlines_xhtml(c, assets, fn_refs, out, depth + 1);
                }
            }
            Inline::InlineImage { asset_sha256, alt } => {
                if let Some(af) = assets.get(asset_sha256) {
                    out.push_str(&format!(
                        "<img src=\"{}\" alt=\"{}\"/>",
                        escape_xml(&af.href),
                        escape_xml(alt)
                    ));
                }
            }
            Inline::SoftBreak => out.push_str("<br/>"),
        }
    }
}

// ============================================================================
// Pure-Rust Deterministic ZIP Writer (Store + Deflate, zero external crates)
// ============================================================================

struct ZipCdEntry {
    name: Vec<u8>,
    method: u16,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    local_header_offset: u32,
}

struct DeterministicZipWriter {
    buf: Vec<u8>,
    entries: Vec<ZipCdEntry>,
}

impl DeterministicZipWriter {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(16 * 1024),
            entries: Vec::new(),
        }
    }

    fn add_stored(&mut self, name: &str, data: &[u8]) -> Result<(), CanonicalError> {
        self.add_entry(name, data, 0, data)
    }

    fn add_deflated(&mut self, name: &str, data: &[u8]) -> Result<(), CanonicalError> {
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
        enc.write_all(data)?;
        let compressed = enc.finish()?;
        self.add_entry(name, data, 8, &compressed)
    }

    fn add_entry(
        &mut self,
        name: &str,
        raw: &[u8],
        method: u16,
        payload: &[u8],
    ) -> Result<(), CanonicalError> {
        let mut crc_hasher = Crc32Hasher::new();
        crc_hasher.update(raw);
        let crc32 = crc_hasher.finalize();

        let name_bytes = name.as_bytes().to_vec();
        let local_header_offset = u32::try_from(self.buf.len())
            .map_err(|_| CanonicalError::Ingest("EPUB archive exceeds 4 GiB ZIP32 limit".into()))?;
        let compressed_size = u32::try_from(payload.len())
            .map_err(|_| CanonicalError::Ingest("EPUB entry exceeds ZIP32 limit".into()))?;
        let uncompressed_size = u32::try_from(raw.len())
            .map_err(|_| CanonicalError::Ingest("EPUB entry exceeds ZIP32 limit".into()))?;

        // Local File Header (PK\x03\x04) — fixed deterministic timestamp (1980-01-01)
        self.buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        self.buf.extend_from_slice(&20u16.to_le_bytes()); // version needed: 2.0
        self.buf.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename flag
        self.buf.extend_from_slice(&method.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // mod time
        self.buf.extend_from_slice(&0x0021u16.to_le_bytes()); // mod date (1980-01-01)
        self.buf.extend_from_slice(&crc32.to_le_bytes());
        self.buf.extend_from_slice(&compressed_size.to_le_bytes());
        self.buf.extend_from_slice(&uncompressed_size.to_le_bytes());
        self.buf
            .extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra len = 0
        self.buf.extend_from_slice(&name_bytes);
        self.buf.extend_from_slice(payload);

        self.entries.push(ZipCdEntry {
            name: name_bytes,
            method,
            crc32,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
        Ok(())
    }

    fn finish(mut self) -> Vec<u8> {
        let cd_offset = self.buf.len() as u32;
        for entry in &self.entries {
            self.buf.extend_from_slice(&0x0201_4b50u32.to_le_bytes()); // Central Dir header
            self.buf.extend_from_slice(&20u16.to_le_bytes()); // version made by
            self.buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
            self.buf.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
            self.buf.extend_from_slice(&entry.method.to_le_bytes());
            self.buf.extend_from_slice(&0u16.to_le_bytes());
            self.buf.extend_from_slice(&0x0021u16.to_le_bytes());
            self.buf.extend_from_slice(&entry.crc32.to_le_bytes());
            self.buf
                .extend_from_slice(&entry.compressed_size.to_le_bytes());
            self.buf
                .extend_from_slice(&entry.uncompressed_size.to_le_bytes());
            self.buf
                .extend_from_slice(&(entry.name.len() as u16).to_le_bytes());
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // comment len
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk start
            self.buf.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            self.buf.extend_from_slice(&0u32.to_le_bytes()); // external attrs
            self.buf
                .extend_from_slice(&entry.local_header_offset.to_le_bytes());
            self.buf.extend_from_slice(&entry.name);
        }
        let cd_size = (self.buf.len() as u32).saturating_sub(cd_offset);
        let count = self.entries.len() as u16;

        // End of Central Directory (PK\x05\x06)
        self.buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // disk number
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
        self.buf.extend_from_slice(&count.to_le_bytes());
        self.buf.extend_from_slice(&count.to_le_bytes());
        self.buf.extend_from_slice(&cd_size.to_le_bytes());
        self.buf.extend_from_slice(&cd_offset.to_le_bytes());
        self.buf.extend_from_slice(&0u16.to_le_bytes()); // comment len

        self.buf
    }
}
