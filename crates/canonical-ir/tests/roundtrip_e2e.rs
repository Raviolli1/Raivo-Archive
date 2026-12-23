//! Comprehensive end-to-end integration tests for `canonical-ir` (Phase A):
//! - EPUB 2/3 -> `.rbook` -> HTML -> on-the-fly EPUB 3.3 -> re-ingest round-trip
//! - Cyrillic Windows-1251 FB2 & FB2.ZIP (poems, epigraphs, `<binary>`, footnotes)
//! - Born-digital PDF (`FlateDecode` + `BT..ET` + `TJ` + `/ToUnicode` CMap)
//! - Scanned-only PDF automatic detection -> `needs_vlm_ocr` + Tier 3 `FacsimilePageRef`
//! - Pluggable VLM-OCR importers (`Docling`/`pages[]`, `MinerU`, `olmOCR`, page-comment Markdown)
//! - MinHash/SimHash work-family clustering + "Git for Books" structural `EditionDelta`

use std::collections::BTreeMap;
use std::io::Write;

use base64::Engine as _;
use canonical_ir::{
    apply_edition_delta, assets_to_blob_map, cluster_work_families, compute_delta_stats,
    compute_edition_delta, decode_edition_delta, decode_rbook, encode_edition_delta, encode_rbook,
    ingest_book_bytes, ingest_fb2_bytes, ingest_pdf_bytes, ingest_vlm_ocr_bytes,
    render_book_html_chapters, render_epub3_bytes, AssetKind, Block, BookMetadata, CanonicalBook,
    CanonicalChapter, HtmlRenderOptions, Inline, MathSyntax, ProvenanceRecord, StylePreset,
    TocEntry, DEFAULT_OCR_CONFIDENCE_THRESHOLD, RBOOK_SCHEMA_VERSION,
};
use crc32fast::Hasher as Crc32Hasher;
use flate2::write::{DeflateEncoder, ZlibEncoder};
use flate2::Compression;

/// Minimal valid 1x1 PNG image (67 bytes) for testing Tier 2 image deduplication & dimension sniffing.
fn tiny_png_1x1() -> Vec<u8> {
    let b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    base64::engine::general_purpose::STANDARD
        .decode(b64)
        .unwrap()
}

/// Builds a minimal valid ZIP archive with stored/deflated entries for synthetic test fixtures.
fn build_test_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut cd = Vec::new();

    for &(name, raw, deflate) in entries {
        let mut h = Crc32Hasher::new();
        h.update(raw);
        let crc = h.finalize();
        let (method, payload) = if deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(raw).unwrap();
            (8u16, enc.finish().unwrap())
        } else {
            (0u16, raw.to_vec())
        };
        let local_off = buf.len() as u32;
        let nb = name.as_bytes();

        buf.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        buf.extend_from_slice(&20u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&method.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0x0021u16.to_le_bytes());
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        buf.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(nb);
        buf.extend_from_slice(&payload);

        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&method.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0x0021u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&local_off.to_le_bytes());
        cd.extend_from_slice(nb);
    }

    let cd_off = buf.len() as u32;
    let cd_len = cd.len() as u32;
    let count = entries.len() as u16;
    buf.extend_from_slice(&cd);

    buf.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&count.to_le_bytes());
    buf.extend_from_slice(&count.to_le_bytes());
    buf.extend_from_slice(&cd_len.to_le_bytes());
    buf.extend_from_slice(&cd_off.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf
}

#[test]
fn epub_to_rbook_to_html_and_epub3_roundtrip_preserves_semantics_and_dedups_assets() {
    let png = tiny_png_1x1();
    let fake_garamond_font = vec![0x00, 0x01, 0x00, 0x00, 0xDE, 0xAD, 0xBE, 0xEF];

    let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;

    let opf = br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Principia Mathematica Excerpt</dc:title>
    <dc:creator>Isaac Newton</dc:creator>
    <dc:language>en</dc:language>
    <dc:date>1687</dc:date>
    <dc:publisher>Royal Society</dc:publisher>
  </metadata>
  <manifest>
    <item id="ch1" href="text/ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="cover-img" href="images/cover.png" media-type="image/png" properties="cover-image"/>
    <item id="dup-fig" href="images/fig1.png" media-type="image/png"/>
    <item id="font1" href="fonts/EBGaramond-Regular.ttf" media-type="font/ttf"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;

    let ch1 = br##"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops">
<head><title>Book I</title><style>body{font-family:EBGaramond;}</style></head>
<body>
  <span epub:type="pagebreak" title="14"/>
  <h1>Book I: Motion of Bodies</h1>
  <p>Every body perseveres in its state of <em>rest</em> or <strong>uniform motion</strong><a epub:type="noteref" href="#fn1">1</a>.</p>
  <blockquote>Force equals mass times acceleration.</blockquote>
  <p><img src="../images/fig1.png" alt="Orbit diagram"/></p>
  <table><tr><th>Law</th><th>Summary</th></tr><tr><td>First</td><td>Inertia</td></tr></table>
  <aside epub:type="footnote" id="fn1">Translated from the 1687 Latin edition.</aside>
</body>
</html>"##;

    let epub_bytes = build_test_zip(&[
        ("mimetype", b"application/epub+zip", false),
        ("META-INF/container.xml", container, true),
        ("OEBPS/content.opf", opf, true),
        ("OEBPS/text/ch1.xhtml", ch1, true),
        ("OEBPS/images/cover.png", &png, false),
        // Identical bytes to cover.png -> must deduplicate into a SINGLE Tier 2 SHA-256 asset!
        ("OEBPS/images/fig1.png", &png, false),
        ("OEBPS/fonts/EBGaramond-Regular.ttf", &fake_garamond_font, false),
    ]);

    let ingested = ingest_book_bytes(&epub_bytes, "epub", "Fallback").unwrap();
    let book = &ingested.book;

    assert_eq!(book.metadata.title, "Principia Mathematica Excerpt");
    assert_eq!(book.metadata.authors, vec!["Isaac Newton"]);
    assert_eq!(book.metadata.year, Some(1687));
    assert!(book.metadata.cover_asset_sha256.is_some());

    // Cover + dup figure collapsed to 1 binary asset; Garamond mapped to font token (0 bytes stored!)
    assert_eq!(ingested.assets.len(), 1);
    assert_eq!(ingested.assets[0].meta.width, Some(1));
    assert_eq!(ingested.assets[0].meta.height, Some(1));
    assert!(book
        .assets
        .iter()
        .any(|a| a.kind == AssetKind::FontSubset && a.font_family_token.as_deref() == Some("serif:garamond")));

    // Verify PageBreak, Heading, Paragraph, BlockQuote, Figure, Table, Footnote extracted
    assert_eq!(book.chapters.len(), 1);
    let blocks = &book.chapters[0].blocks;
    assert!(blocks.iter().any(|b| matches!(b, Block::PageBreak { print_label, .. } if print_label == "14")));
    assert!(blocks.iter().any(|b| matches!(b, Block::Figure { alt, .. } if alt == "Orbit diagram")));
    assert!(blocks.iter().any(|b| matches!(b, Block::Table { .. })));
    assert!(book.footnotes.contains_key("fn1"));

    // `.rbook` deterministic binary frame round-trip
    let rbook_bytes = encode_rbook(book).unwrap();
    let decoded = decode_rbook(&rbook_bytes).unwrap();
    assert_eq!(&decoded, book);

    // HTML rendering: inline data URI mode AND lazy Tier 2 placeholder mode
    let blob_map = assets_to_blob_map(&ingested.assets);
    let html_inline = render_book_html_chapters(&decoded, &blob_map, &HtmlRenderOptions::default());
    assert!(html_inline[0].body_html.contains("data:image/png;base64,"));
    assert!(html_inline[0].body_html.contains("rbook-page-anchor"));
    assert!(html_inline[0].body_html.contains("1687 Latin edition"));

    let html_lazy = render_book_html_chapters(
        &decoded,
        &std::collections::HashMap::new(),
        &HtmlRenderOptions::default(),
    );
    assert!(html_lazy[0].body_html.contains("rbook-figure-lazy"));
    assert!(html_lazy[0].body_html.contains("data-asset-sha256="));

    // On-the-fly deterministic EPUB 3.3 synthesis!
    let epub3_a = render_epub3_bytes(&decoded, &blob_map).unwrap();
    let epub3_b = render_epub3_bytes(&decoded, &blob_map).unwrap();
    assert_eq!(epub3_a, epub3_b, "EPUB 3.3 synthesis must be byte-deterministic");
    // Verify EPUB 3.3 OCF spec: uncompressed `mimetype` starts right at offset 30 ("mimetypeapplication/epub+zip")
    assert_eq!(&epub3_a[30..38], b"mimetype");
    assert_eq!(&epub3_a[38..58], b"application/epub+zip");

    // Re-ingest synthesized EPUB 3.3 back into CanonicalBook!
    let reingested = ingest_book_bytes(&epub3_a, "epub", "Re").unwrap();
    assert_eq!(reingested.book.metadata.title, "Principia Mathematica Excerpt");
    assert_eq!(reingested.book.chapters.len(), 1);
    assert!(reingested.book.extract_plain_text().contains("uniform motion"));
    assert!(reingested.book.footnotes.contains_key("fn1"));
    assert!(reingested.book.chapters[0]
        .blocks
        .iter()
        .any(|b| matches!(b, Block::PageBreak { print_label, .. } if print_label == "14")));
}

#[test]
fn fb2_cp1251_and_fb2_zip_preserve_cyrillic_poems_binaries_and_footnotes() {
    let png_b64 = base64::engine::general_purpose::STANDARD.encode(tiny_png_1x1());
    let utf8_fb2 = format!(
        r##"<?xml version="1.0" encoding="windows-1251"?>
<FictionBook xmlns="http://www.gribuser.ru/xml/fictionbook/2.0" xmlns:l="http://www.w3.org/1999/xlink">
  <description>
    <title-info>
      <genre>poetry</genre>
      <author><first-name>Александр</first-name><last-name>Пушкин</last-name></author>
      <book-title>Евгений Онегин</book-title>
      <lang>ru</lang>
      <date>1833</date>
      <coverpage><image l:href="#cover.png"/></coverpage>
    </title-info>
  </description>
  <body>
    <section id="ch1">
      <title><p>Глава первая</p></title>
      <epigraph><p>И жить торопится и чувствовать спешит.</p><text-author>Кн. Вяземский</text-author></epigraph>
      <poem>
        <stanza>
          <v>Мой дядя самых честных правил<a l:href="#n1" type="note">[1]</a>,</v>
          <v>Когда не в шутку занемог.</v>
        </stanza>
      </poem>
      <image l:href="#cover.png"/>
    </section>
  </body>
  <body name="notes">
    <section id="n1"><p>Первая строка романа в стихах.</p></section>
  </body>
  <binary id="cover.png" content-type="image/png">{png_b64}</binary>
</FictionBook>"##
    );

    // Encode UTF-8 Cyrillic into authentic legacy Windows-1251 bytes!
    let cp1251_bytes: Vec<u8> = utf8_fb2
        .chars()
        .map(|ch| match ch {
            '\u{0000}'..='\u{007F}' => ch as u8,
            '\u{0410}'..='\u{042F}' => 0xC0 + (ch as u32 - 0x0410) as u8,
            '\u{0430}'..='\u{044F}' => 0xE0 + (ch as u32 - 0x0430) as u8,
            '\u{0401}' => 0xA8,
            '\u{0451}' => 0xB8,
            _ => b'?',
        })
        .collect();

    let raw_res = ingest_fb2_bytes(&cp1251_bytes, "Fallback").unwrap();
    assert_eq!(raw_res.book.metadata.title, "Евгений Онегин");
    assert_eq!(raw_res.book.metadata.authors, vec!["Александр Пушкин"]);
    assert_eq!(raw_res.book.metadata.language.as_deref(), Some("ru"));
    assert_eq!(raw_res.book.metadata.year, Some(1833));
    assert_eq!(raw_res.assets.len(), 1);
    assert!(raw_res.book.footnotes.contains_key("n1"));
    assert!(raw_res.book.chapters[0]
        .blocks
        .iter()
        .any(|b| matches!(b, Block::Poem { stanzas, .. } if stanzas.len() == 1 && stanzas[0].len() == 2)));
    assert!(raw_res.book.chapters[0]
        .blocks
        .iter()
        .any(|b| matches!(b, Block::BlockQuote { .. })));

    // Also test zipped `.fb2.zip`
    let fb2_zip = build_test_zip(&[("onegin.fb2", &cp1251_bytes, true)]);
    let zip_res = ingest_book_bytes(&fb2_zip, "fb2.zip", "Fallback").unwrap();
    assert_eq!(zip_res.book.metadata.title, "Евгений Онегин");
    assert_eq!(zip_res.book.chapters.len(), raw_res.book.chapters.len());
}

#[test]
fn pdf_born_digital_extracts_text_and_scanned_pdf_flags_vlm_ocr_fallback() {
    // 1. Synthetic born-digital PDF with FlateDecode stream, TJ kerning, and /Info metadata
    let content = b"BT\n/F1 12 Tf\n72 720 Td\n(Information theory proves that human literature) Tj\n0 -16 Td\n[(can) -250 (compress) -250 (by) -250 (two) -250 (orders) -250 (of) -250 (magnitude.)] TJ\nET\n";
    let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(content).unwrap();
    let compressed = z.finish().unwrap();

    let mut born_pdf = Vec::new();
    born_pdf.extend_from_slice(b"%PDF-1.4\n");
    born_pdf.extend_from_slice(b"1 0 obj << /Title (Shannon Compression) /Author (Claude Shannon) /CreationDate (D:19480701) >> endobj\n");
    born_pdf.extend_from_slice(b"2 0 obj << /Type /Page /Contents 3 0 R >> endobj\n");
    born_pdf.extend_from_slice(
        format!("3 0 obj << /Length {} /Filter /FlateDecode >>\nstream\n", compressed.len()).as_bytes(),
    );
    born_pdf.extend_from_slice(&compressed);
    born_pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");

    let born_res = ingest_pdf_bytes(&born_pdf, "Fallback").unwrap();
    assert_eq!(born_res.book.metadata.title, "Shannon Compression");
    assert_eq!(born_res.book.metadata.authors, vec!["Claude Shannon"]);
    assert_eq!(born_res.book.metadata.year, Some(1948));
    assert!(!born_res.book.provenance.needs_vlm_ocr);
    assert_eq!(born_res.book.provenance.overall_confidence, 100);
    assert!(born_res.book.facsimile_fallbacks.is_empty());
    let plain = born_res.book.extract_plain_text();
    assert!(plain.contains("Information theory proves"));
    assert!(plain.contains("two orders of magnitude"));

    // 2. Synthetic scanned-only PDF (2 raster pages with /Subtype /Image XObjects and zero text)
    let scanned_pdf = b"%PDF-1.4\n\
1 0 obj << /Type /Page /Resources << /XObject << /Im1 3 0 R >> >> /Contents 4 0 R >> endobj\n\
2 0 obj << /Type /Page /Resources << /XObject << /Im2 5 0 R >> >> /Contents 6 0 R >> endobj\n\
3 0 obj << /Type /XObject /Subtype /Image /Width 1600 /Height 2400 /Filter /DCTDecode >> stream\n\xff\xd8\xff\xd9\nendstream endobj\n\
4 0 obj << /Length 12 >> stream\nq /Im1 Do Q\nendstream endobj\n\
5 0 obj << /Type /XObject /Subtype /Image /Width 1600 /Height 2400 /Filter /DCTDecode >> stream\n\xff\xd8\xff\xd9\nendstream endobj\n\
6 0 obj << /Length 12 >> stream\nq /Im2 Do Q\nendstream endobj\n\
%%EOF\n";

    let scan_res = ingest_pdf_bytes(scanned_pdf, "Rare 1892 Scan").unwrap();
    assert!(scan_res.book.provenance.needs_vlm_ocr);
    assert_eq!(scan_res.book.provenance.overall_confidence, 0);
    assert_eq!(scan_res.book.facsimile_fallbacks.len(), 2);
    assert_eq!(scan_res.book.facsimile_fallbacks[0].reason, "scanned_only_page");
    assert_eq!(scan_res.book.facsimile_fallbacks[1].page_number, 2);
}

#[test]
fn vlm_ocr_importers_handle_docling_mineru_olmocr_and_tier3_fallbacks() {
    // 1. Docling / generic `pages[]` JSON with low-confidence page 2
    let docling_json = br##"{
      "engine": "docling-2.1",
      "title": "Organic Chemistry Fundamentals",
      "authors": ["A. Researcher"],
      "language": "en",
      "year": 1962,
      "domain": "organic_chemistry",
      "pages": [
        {
          "page_number": 1,
          "confidence": 0.97,
          "markdown": "# Chapter 1: Bonding\n\nCarbon forms four covalent bonds.\n\n$$E = mc^2$$"
        },
        {
          "page_number": 2,
          "confidence": 0.72,
          "reason": "dense_math_table",
          "markdown": "| Reagent | Yield |\n|---|---|\n| NaBH4 | 94% |"
        }
      ]
    }"##;
    let doc_res = ingest_vlm_ocr_bytes(docling_json, "Fallback", DEFAULT_OCR_CONFIDENCE_THRESHOLD).unwrap();
    assert_eq!(doc_res.book.provenance.ocr_engine.as_deref(), Some("docling-2.1"));
    assert_eq!(doc_res.book.metadata.conditioning_prefix(), "[lang=en][year=1962][domain=organic_chemistry]");
    assert_eq!(doc_res.book.facsimile_fallbacks.len(), 1);
    assert_eq!(doc_res.book.facsimile_fallbacks[0].page_number, 2);
    assert_eq!(doc_res.book.facsimile_fallbacks[0].confidence, 72);
    assert_eq!(doc_res.book.facsimile_fallbacks[0].reason, "dense_math_table");

    // HTML output must surface the Tier 3 facsimile banner for page 2
    let html = render_book_html_chapters(&doc_res.book, &std::collections::HashMap::new(), &HtmlRenderOptions::default());
    assert!(html[0].body_html.contains("rbook-facsimile-banner"));
    assert!(html[0].body_html.contains("data-ocr-confidence=\"72\""));

    // 2. MinerU `content_list.json` array
    let mineru_json = br#"[
      {"type": "text", "text": "Quantum Electrodynamics", "text_level": 1, "page_idx": 0, "score": 0.98},
      {"type": "equation", "text": "$$\\mathcal{L} = \\bar{\\psi}(i\\gamma^\\mu D_\\mu - m)\\psi$$", "page_idx": 0, "score": 0.94},
      {"type": "table", "table_body": "<table><tr><th>Particle</th><th>Charge</th></tr><tr><td>Electron</td><td>-1</td></tr></table>", "page_idx": 1, "score": 0.79}
    ]"#;
    let mineru_res = ingest_vlm_ocr_bytes(mineru_json, "Fallback", 85).unwrap();
    assert_eq!(mineru_res.book.metadata.title, "Quantum Electrodynamics");
    assert_eq!(mineru_res.book.provenance.ocr_engine.as_deref(), Some("mineru"));
    assert_eq!(mineru_res.book.facsimile_fallbacks.len(), 1);
    assert_eq!(mineru_res.book.facsimile_fallbacks[0].page_number, 2);
    assert!(mineru_res.book.chapters[0].blocks.iter().any(|b| matches!(b, Block::MathBlock { syntax: MathSyntax::Latex, .. })));
    assert!(mineru_res.book.chapters[0].blocks.iter().any(|b| matches!(b, Block::Table { .. })));

    // 3. olmOCR Dolma JSON
    let olm_text = "Page one discusses entropy.\nPage two has faint marginalia.";
    let split = "Page one discusses entropy.\n".len();
    let olm_json = serde_json::json!({
        "text": olm_text,
        "metadata": { "olmocr-version": "0.2.0", "title": "Entropy Monograph" },
        "attributes": {
            "pdf_page_numbers": [[0, split, 1], [split, olm_text.len(), 2]],
            "page_confidences": [96, 64]
        }
    });
    let olm_res = ingest_vlm_ocr_bytes(olm_json.to_string().as_bytes(), "Fallback", 85).unwrap();
    assert_eq!(olm_res.book.metadata.title, "Entropy Monograph");
    assert_eq!(olm_res.book.facsimile_fallbacks.len(), 1);
    assert_eq!(olm_res.book.facsimile_fallbacks[0].page_number, 2);
}

#[test]
fn minhash_clustering_and_git_for_books_edition_delta_achieve_high_savings_and_exact_reconstruction() {
    fn make_textbook(edition: &str, revise_ch3: bool, add_appendix: bool) -> CanonicalBook {
        let mut chapters = Vec::new();
        let mut toc = Vec::new();
        for ch_num in 1..=8 {
            let mut blocks = vec![Block::Heading {
                level: 1,
                id: Some(format!("ch{ch_num}")),
                c: vec![Inline::Text {
                    v: format!("Chapter {ch_num}: Foundations of Distributed Archiving"),
                }],
            }];
            for p in 1..=20 {
                let text = if revise_ch3 && ch_num == 3 && p == 7 {
                    format!(
                        "REVISED IN 4TH EDITION: Paragraph {p} of chapter {ch_num} now details RFC 8949 deterministic CBOR and neural ANS arithmetic coding across 50 million books."
                    )
                } else {
                    format!(
                        "Paragraph {p} of chapter {ch_num} explains content-addressed Merkle DAGs, zstd dictionary training, and peer-to-peer resilient library preservation across consumer drives."
                    )
                };
                blocks.push(Block::Paragraph {
                    c: vec![Inline::Text { v: text }],
                    align: None,
                });
            }
            if revise_ch3 && ch_num == 3 {
                blocks.push(Block::MathBlock {
                    syntax: MathSyntax::Latex,
                    source: "H(X) = -\\sum_i p(x_i) \\log_2 p(x_i)".into(),
                    label: Some("3.1".into()),
                });
            }
            toc.push(TocEntry {
                title: format!("Chapter {ch_num}"),
                level: 1,
                chapter_index: (ch_num - 1) as u32,
                block_index: Some(0),
            });
            chapters.push(CanonicalChapter {
                id: format!("ch-{ch_num}"),
                title: format!("Chapter {ch_num}"),
                blocks,
            });
        }
        if add_appendix {
            let idx = chapters.len() as u32;
            toc.push(TocEntry {
                title: "Appendix A: New Errata".into(),
                level: 1,
                chapter_index: idx,
                block_index: Some(0),
            });
            chapters.push(CanonicalChapter {
                id: "appendix-a".into(),
                title: "Appendix A: New Errata".into(),
                blocks: vec![Block::Paragraph {
                    c: vec![Inline::Text {
                        v: "New fourth-edition appendix summarizing updated benchmark numbers.".into(),
                    }],
                    align: None,
                }],
            });
        }

        let mut book = CanonicalBook {
            schema_version: RBOOK_SCHEMA_VERSION,
            work_cluster_id: "work:distributed-archiving".into(),
            edition_id: String::new(),
            metadata: BookMetadata {
                title: "Distributed Archiving Systems".into(),
                authors: vec!["M. Archivist".into()],
                edition_label: Some(edition.into()),
                language: Some("en".into()),
                year: Some(if revise_ch3 { 2026 } else { 2023 }),
                domain: Some("computer_science".into()),
                ..Default::default()
            },
            style_preset: StylePreset::Textbook,
            style_overrides: vec![],
            provenance: ProvenanceRecord {
                source_format: "epub".into(),
                source_byte_len: 420_000,
                overall_confidence: 100,
                ..Default::default()
            },
            assets: vec![],
            toc,
            chapters,
            footnotes: BTreeMap::new(),
            facsimile_fallbacks: vec![],
        };
        book.finalize_edition_id().unwrap();
        book
    }

    let ed3 = make_textbook("3rd Edition", false, false);
    let ed4 = make_textbook("4th Edition", true, true);

    // Unrelated novel to confirm clustering doesn't false-positive merge distinct works
    let mut unrelated = CanonicalBook {
        schema_version: RBOOK_SCHEMA_VERSION,
        work_cluster_id: "work:seafaring-tale".into(),
        edition_id: String::new(),
        metadata: BookMetadata {
            title: "Voyages of the Northern Star".into(),
            language: Some("en".into()),
            ..Default::default()
        },
        style_preset: StylePreset::TradeNovel,
        style_overrides: vec![],
        provenance: ProvenanceRecord {
            source_format: "txt".into(),
            source_byte_len: 2048,
            overall_confidence: 100,
            ..Default::default()
        },
        assets: vec![],
        toc: vec![],
        chapters: vec![CanonicalChapter {
            id: "ch1".into(),
            title: "Harbor Departure".into(),
            blocks: vec![Block::Paragraph {
                c: vec![Inline::Text {
                    v: "Salt spray drenched the wooden deck as the schooner cleared the rocky lighthouse headland under winter stars and rising tides across the Baltic coast.".into(),
                }],
                align: None,
            }],
        }],
        footnotes: BTreeMap::new(),
        facsimile_fallbacks: vec![],
    };
    unrelated.finalize_edition_id().unwrap();

    // 1. Cluster work families via MinHash/SimHash + LSH
    let clusters = cluster_work_families(&[ed3.clone(), unrelated.clone(), ed4.clone()]);
    assert_eq!(clusters.len(), 2, "ed3 + ed4 should merge into 1 family; unrelated stays separate");
    let textbook_cluster = clusters
        .iter()
        .find(|c| !c.delta_indices.is_empty())
        .expect("expected 2-edition textbook cluster");
    assert_eq!(textbook_cluster.delta_indices.len(), 1);

    // 2. Compute Git-for-Books structural EditionDelta (3rd ed -> 4th ed)
    let delta = compute_edition_delta(&ed3, &ed4).unwrap();
    let stats = compute_delta_stats(&ed3, &ed4, &delta).unwrap();
    assert_eq!(stats.reused_chapters, 7, "7 of 8 chapters must be zero-copy reused");
    assert_eq!(stats.patched_chapters, 1, "Chapter 3 must be block-level patched");
    assert_eq!(stats.full_chapters, 1, "Brand-new Appendix A must be stored as FullChapter");
    assert!(
        stats.savings_bps >= 8_500,
        "expected >= 85% structural byte savings on 4th-edition textbook, got {} bps (delta {}B vs target {}B)",
        stats.savings_bps,
        stats.delta_cbor_bytes,
        stats.target_cbor_bytes
    );

    // 3. Wire-frame `.rdelta` round-trip & bit-exact SHA-256 verified reconstruction!
    let encoded_delta = encode_edition_delta(&delta).unwrap();
    let decoded_delta = decode_edition_delta(&encoded_delta).unwrap();
    let reconstructed_ed4 = apply_edition_delta(&ed3, &decoded_delta).unwrap();
    assert_eq!(reconstructed_ed4, ed4);
    assert_eq!(reconstructed_ed4.edition_id, ed4.edition_id);
}

#[test]
fn epub3_and_html_renderers_block_lang_asset_href_css_and_svg_injection() {
    use canonical_ir::{render_standalone_html, HtmlRenderOptions, StyleOverride};
    use std::io::Read;

    let hostile_sha = "../../evil\" onclick=\"alert(1)";
    let mut book = CanonicalBook {
        schema_version: 1,
        edition_id: String::new(),
        work_cluster_id: "wc-sec".into(),
        metadata: BookMetadata {
            title: "Safe Title".into(),
            authors: vec!["Author".into()],
            language: Some("en\" onload=\"alert(1)".into()),
            cover_asset_sha256: Some(hostile_sha.into()),
            ..Default::default()
        },
        style_preset: StylePreset::TradeNovel,
        style_overrides: vec![
            StyleOverride {
                selector: "body".into(),
                property: "background".into(),
                value: "url(https://evil.example/leak.png)".into(),
            },
            StyleOverride {
                selector: "@import".into(),
                property: "x".into(),
                value: "y".into(),
            },
        ],
        provenance: ProvenanceRecord::default(),
        assets: vec![],
        toc: vec![],
        chapters: vec![CanonicalChapter {
            id: "ch1".into(),
            title: "Chapter".into(),
            blocks: vec![
                Block::Paragraph {
                    c: vec![
                        Inline::Link {
                            href: "JaVaScRiPt:alert(1)".into(),
                            c: vec![Inline::Text { v: "bad1".into() }],
                        },
                        Inline::Link {
                            href: "https://example.org/\nInjected".into(),
                            c: vec![Inline::Text { v: "bad2".into() }],
                        },
                        Inline::InlineImage {
                            asset_sha256: hostile_sha.into(),
                            alt: "svg".into(),
                        },
                    ],
                    align: None,
                },
                Block::Figure {
                    asset_sha256: hostile_sha.into(),
                    alt: "fig".into(),
                    caption: None,
                    width_pct: None,
                },
            ],
        }],
        footnotes: BTreeMap::new(),
        facsimile_fallbacks: vec![],
    };
    book.finalize_edition_id().unwrap();

    let mut assets = std::collections::HashMap::new();
    assets.insert(
        hostile_sha.to_owned(),
        canonical_ir::AssetBlob {
            mime_type: "image/svg+xml".into(),
            bytes: b"<svg onload=\"alert(1)\"></svg>".to_vec(),
        },
    );

    // 1. Standalone HTML must sanitize lang, escape attribute values, skip SVG data: URI, block bad links and CSS url()
    let html = render_standalone_html(&book, &assets, &HtmlRenderOptions::default());
    assert!(!html.contains("onload=\""), "{html}");
    assert!(!html.contains("onclick=\""), "{html}");
    assert!(html.contains("data-asset-sha256=\"../../evil&quot;"), "{html}");
    assert!(!html.contains("image/svg+xml"), "{html}");
    assert!(!html.to_ascii_lowercase().contains("javascript:"), "{html}");
    assert!(!html.contains("url(https://evil.example"), "{html}");
    assert!(!html.contains("@import"), "{html}");
    assert!(html.contains("<html lang=\"enonloadalert1\">"), "{html}");

    // 2. EPUB 3.3 ZIP entries must not contain `../` traversal paths or unescaped attributes
    let epub = render_epub3_bytes(&book, &assets).unwrap();
    let entries = container_index::zip::scan_zip(&mut std::io::Cursor::new(&epub), false).unwrap();
    let mut all_text = String::new();
    for entry in &entries {
        let name = &entry.path;
        assert!(!name.contains(".."), "traversal ZIP entry name: {name}");
        assert!(!name.contains('"'), "quote in ZIP entry name: {name}");
        if name.ends_with(".xhtml") || name.ends_with(".opf") || name.ends_with(".css") {
            let start = entry.payload_offset as usize;
            let end = start + entry.compressed_size as usize;
            let raw = &epub[start..end];
            let decoded = match entry.compression_flag {
                archive_schema::CompressionFlag::None => raw.to_vec(),
                archive_schema::CompressionFlag::ZipDeflate => {
                    let mut dec = flate2::read::DeflateDecoder::new(raw);
                    let mut out = Vec::new();
                    dec.read_to_end(&mut out).unwrap();
                    out
                }
                other => panic!("unexpected EPUB compression flag: {other:?}"),
            };
            all_text.push_str(&String::from_utf8(decoded).unwrap());
        }
    }
    assert!(!all_text.contains("onload=\"alert(1)\""), "{all_text}");
    assert!(!all_text.contains("onclick=\"alert(1)\""), "{all_text}");
    assert!(!all_text.to_ascii_lowercase().contains("javascript:"), "{all_text}");
    assert!(!all_text.contains("url(https://evil.example"), "{all_text}");
}

#[test]
fn apply_edition_delta_rejects_reuse_chapter_and_copy_range_bombs() {
    use canonical_ir::{BlockDeltaOp, ChapterDeltaOp, EditionDelta};

    // Build a base book with one chapter holding 500 small paragraphs (~100 KiB est.)
    let base_blocks: Vec<Block> = (0..500)
        .map(|i| Block::Paragraph {
            c: vec![Inline::Text {
                v: format!("Paragraph {i}: ").repeat(8),
            }],
            align: None,
        })
        .collect();
    let mut base = CanonicalBook {
        schema_version: 1,
        edition_id: String::new(),
        work_cluster_id: "wc-bomb".into(),
        metadata: BookMetadata {
            title: "Base".into(),
            ..Default::default()
        },
        style_preset: StylePreset::TradeNovel,
        style_overrides: vec![],
        provenance: ProvenanceRecord::default(),
        assets: vec![],
        toc: vec![],
        chapters: vec![CanonicalChapter {
            id: "ch1".into(),
            title: "One".into(),
            blocks: base_blocks,
        }],
        footnotes: BTreeMap::new(),
        facsimile_fallbacks: vec![],
    };
    base.finalize_edition_id().unwrap();

    // 1. ReuseBaseChapter bomb: 5,000 copies of a 500-block chapter = 2.5M blocks (> 250k limit)
    let reuse_bomb = EditionDelta {
        schema_version: 1,
        work_cluster_id: "wc-bomb".into(),
        base_edition_id: base.edition_id.clone(),
        target_edition_id: "0".repeat(64),
        metadata: base.metadata.clone(),
        style_preset: base.style_preset,
        style_overrides: vec![],
        provenance: ProvenanceRecord::default(),
        assets: vec![],
        toc: vec![],
        chapter_ops: (0..5_000)
            .map(|_| ChapterDeltaOp::ReuseBaseChapter {
                base_chapter_index: 0,
                id: None,
                title: None,
            })
            .collect(),
        footnotes: BTreeMap::new(),
        facsimile_fallbacks: vec![],
    };
    let err1 = apply_edition_delta(&base, &reuse_bomb).unwrap_err();
    assert!(
        err1.to_string().contains("safety limit"),
        "expected safety limit error, got: {err1}"
    );

    // 2. CopyBaseRange bomb: 600 copies of 500 blocks = 300k blocks (> 250k limit)
    let copy_bomb = EditionDelta {
        chapter_ops: vec![ChapterDeltaOp::PatchChapter {
            base_chapter_index: 0,
            id: "ch1".into(),
            title: "Bomb".into(),
            block_ops: (0..600)
                .map(|_| BlockDeltaOp::CopyBaseRange { start: 0, len: 500 })
                .collect(),
        }],
        ..reuse_bomb
    };
    let err2 = apply_edition_delta(&base, &copy_bomb).unwrap_err();
    assert!(
        err2.to_string().contains("safety limit"),
        "expected safety limit error, got: {err2}"
    );
}
