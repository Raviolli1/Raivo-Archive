//! Targeted regression tests for Step 4 ingest hardening:
//! - Per-font PDF `/ToUnicode` CMap + active `Tf` tracking (no global CMap clobbering)
//! - PDF 1.5+ `/Type /ObjStm` compressed object streams, array `beginbfrange`, UTF-16BE surrogate pairs
//! - Unmapped symbolic/TeX math font confidence downgrade + Tier 3 facsimile fallback
//! - Dirty EPUB (`<p/>`, percent-encoded hrefs, EPUB 2 cover meta, multi-`<p>` `<blockquote>`, `<figure>`+`<figcaption>`, CDATA, HTML5 entities)
//! - Markdown inline `$...$` currency prose guard

use std::io::Write;

use canonical_ir::{
    ingest_epub_bytes, ingest_pdf_bytes, ingest_text_bytes, Block, Inline,
    DEFAULT_OCR_CONFIDENCE_THRESHOLD,
};
use flate2::write::ZlibEncoder;
use flate2::Compression;

fn zlib_compress(data: &[u8]) -> Vec<u8> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}

fn push_pdf_obj(pdf: &mut Vec<u8>, obj_num: u32, body: &[u8]) {
    pdf.extend_from_slice(format!("{obj_num} 0 obj\n").as_bytes());
    pdf.extend_from_slice(body);
    pdf.extend_from_slice(b"\nendobj\n");
}

fn push_pdf_stream_obj(pdf: &mut Vec<u8>, obj_num: u32, extra_dict: &str, data: &[u8]) {
    let comp = zlib_compress(data);
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "<< /Filter /FlateDecode /Length {} {} >>\nstream\n",
            comp.len(),
            extra_dict
        )
        .as_bytes(),
    );
    body.extend_from_slice(&comp);
    body.extend_from_slice(b"\nendstream");
    push_pdf_obj(pdf, obj_num, &body);
}

fn build_stored_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let name_b = name.as_bytes();
        let offset = out.len() as u32;
        let crc = crc32fast::hash(data);
        let size = data.len() as u32;

        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_b);
        out.extend_from_slice(data);

        // Central directory header
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u32.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name_b);
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);

    // End of central directory
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn pdf_per_font_cmap_prevents_glyph_code_clobbering() {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    push_pdf_obj(&mut pdf, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
    push_pdf_obj(&mut pdf, 2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
    push_pdf_obj(
        &mut pdf,
        3,
        b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R /F2 6 0 R >> >> /Contents 8 0 R >>",
    );
    push_pdf_obj(&mut pdf, 4, b"<< /Type /Font /BaseFont /CMR10 /ToUnicode 5 0 R >>");
    push_pdf_stream_obj(
        &mut pdf,
        5,
        "",
        b"begincmap\n1 begincodespacerange\n<00> <FF>\nendcodespacerange\n1 beginbfchar\n<01> <0041>\nendbfchar\nendcmap\n",
    );
    push_pdf_obj(&mut pdf, 6, b"<< /Type /Font /BaseFont /CMMI10 /ToUnicode 7 0 R >>");
    push_pdf_stream_obj(
        &mut pdf,
        7,
        "",
        b"begincmap\n1 begincodespacerange\n<00> <FF>\nendcodespacerange\n1 beginbfchar\n<01> <03B1>\nendbfchar\nendcmap\n",
    );
    // Switch F1 -> 0x01 ('A'), F2 -> 0x01 ('α'), plus enough born-digital prose
    push_pdf_stream_obj(
        &mut pdf,
        8,
        "",
        b"BT /F1 12 Tf <01> Tj /F2 12 Tf <01> Tj /F1 12 Tf ( is distinct from alpha in LaTeX documents.) Tj ET\n",
    );
    pdf.extend_from_slice(b"trailer << /Root 1 0 R >>\n%%EOF\n");

    let ingested = ingest_pdf_bytes(&pdf, "CMap Test").unwrap();
    let plain = ingested.book.extract_plain_text();
    assert!(
        plain.contains("Aα"),
        "expected per-font CMap to decode F1 <01> as 'A' and F2 <01> as 'α', got: {plain}"
    );
}

#[test]
fn pdf_objstm_and_bfrange_array_with_surrogate_pair_decode_cleanly() {
    let mut pdf = b"%PDF-1.5\n".to_vec();

    // Pack Catalog (1), Pages (2), Page (3), and Font (4) inside an ObjStm (object 10)
    let o1 = b"<< /Type /Catalog /Pages 2 0 R >> ";
    let o2 = b"<< /Type /Pages /Kids [3 0 R] /Count 1 >> ";
    let o3 = b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 6 0 R >> ";
    let o4 = b"<< /Type /Font /BaseFont /STIXTwoMath /ToUnicode 5 0 R >>";

    let off1 = 0usize;
    let off2 = off1 + o1.len();
    let off3 = off2 + o2.len();
    let off4 = off3 + o3.len();
    let header = format!("1 {off1} 2 {off2} 3 {off3} 4 {off4}\n");
    let first = header.len();
    let mut objstm_data = header.into_bytes();
    objstm_data.extend_from_slice(o1);
    objstm_data.extend_from_slice(o2);
    objstm_data.extend_from_slice(o3);
    objstm_data.extend_from_slice(o4);

    push_pdf_stream_obj(
        &mut pdf,
        10,
        &format!("/Type /ObjStm /N 4 /First {first}"),
        &objstm_data,
    );
    // CMap with array-form beginbfrange containing ligature "fi" (<00660069>) and U+1D44E (<D835DC4E> = '𝑎')
    push_pdf_stream_obj(
        &mut pdf,
        5,
        "",
        b"begincmap\n1 begincodespacerange\n<00> <FF>\nendcodespacerange\n1 beginbfrange\n<01> <02> [<00660069> <D835DC4E>]\nendbfrange\nendcmap\n",
    );
    push_pdf_stream_obj(
        &mut pdf,
        6,
        "",
        b"BT /F1 12 Tf <0102> Tj ( equals the mathematical italic variable in this page.) Tj ET\n",
    );
    pdf.extend_from_slice(b"trailer << /Root 1 0 R >>\n%%EOF\n");

    let ingested = ingest_pdf_bytes(&pdf, "ObjStm Test").unwrap();
    let plain = ingested.book.extract_plain_text();
    assert!(
        plain.contains("fi\u{1D44E}"),
        "expected ligature 'fi' and UTF-16BE surrogate pair U+1D44E, got: {plain}"
    );
}

#[test]
fn pdf_unmapped_symbolic_math_font_downgrades_confidence_and_emits_tier3_fallback() {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    push_pdf_obj(&mut pdf, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
    push_pdf_obj(&mut pdf, 2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
    push_pdf_obj(
        &mut pdf,
        3,
        b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R /F2 5 0 R >> >> /Contents 6 0 R >>",
    );
    push_pdf_obj(&mut pdf, 4, b"<< /Type /Font /BaseFont /Times-Roman >>");
    // Symbolic TeX math font WITHOUT /ToUnicode or /Encoding /Differences
    push_pdf_obj(&mut pdf, 5, b"<< /Type /Font /BaseFont /CMMI10 >>");
    push_pdf_stream_obj(
        &mut pdf,
        6,
        "",
        b"BT /F1 12 Tf (Consider the integral equation with terms ) Tj /F2 12 Tf (abcdefgh) Tj /F1 12 Tf ( on this page.) Tj ET\n",
    );
    pdf.extend_from_slice(b"trailer << /Root 1 0 R >>\n%%EOF\n");

    let ingested = ingest_pdf_bytes(&pdf, "Math Fallback Test").unwrap();
    let fb = ingested
        .book
        .facsimile_fallbacks
        .iter()
        .find(|f| f.reason == "unmapped_custom_font")
        .expect("expected Tier 3 unmapped_custom_font fallback");
    assert!(
        fb.confidence < DEFAULT_OCR_CONFIDENCE_THRESHOLD,
        "expected confidence < {DEFAULT_OCR_CONFIDENCE_THRESHOLD}, got {}",
        fb.confidence
    );
    assert!(ingested.book.provenance.overall_confidence < DEFAULT_OCR_CONFIDENCE_THRESHOLD);
}

#[test]
fn dirty_epub_handles_self_closing_p_percent_href_epub2_cover_blockquote_figure_cdata_and_entities() {
    let png = b"\x89PNG\r\n\x1a\nFAKE_COVER_AND_FIG_DATA_123456".to_vec();
    let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
    let opf = br#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Caf&eacute; &amp; Math</dc:title>
    <dc:language>en</dc:language>
    <meta content="cov-item" name="cover"/>
  </metadata>
  <manifest>
    <item id="cov-item" href="images/Cover%20Image.png" media-type="image/png"/>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
    let ch1 = br#"<html><body>
  <nav><ul><li><nav>nested</nav>skip me</li></ul></nav>
  <p/>
  <h1>Chapter 1: 2 &times; 3</h1>
  <p><![CDATA[Raw CDATA text survives.]]> </p>
  <blockquote><p>First quote paragraph.</p><p>Second quote paragraph.</p></blockquote>
  <figure>
    <img src="images/Cover%20Image.png" alt="Cover"/>
    <figcaption>Figure 1: Caf&eacute; diagram</figcaption>
  </figure>
</body></html>"#;

    let epub = build_stored_zip(&[
        ("META-INF/container.xml", container),
        ("OEBPS/content.opf", opf),
        ("OEBPS/images/Cover Image.png", &png),
        ("OEBPS/ch1.xhtml", ch1),
    ]);

    let ingested = ingest_epub_bytes(&epub, "Fallback").unwrap();
    assert_eq!(ingested.book.metadata.title, "Café & Math");
    assert!(ingested.book.metadata.cover_asset_sha256.is_some());

    let blocks = &ingested.book.chapters[0].blocks;
    let plain = ingested.book.extract_plain_text();
    assert!(!plain.contains("skip me"), "nested <nav> leaked: {plain}");
    assert!(plain.contains("2 × 3"), "entity &times; missing: {plain}");
    assert!(plain.contains("Raw CDATA text survives."), "CDATA lost: {plain}");
    assert!(
        blocks.iter().any(|b| matches!(b, Block::BlockQuote { blocks: inner } if inner.len() == 2)),
        "expected blockquote with 2 separate paragraphs, got: {blocks:?}"
    );
    assert!(
        blocks.iter().any(|b| matches!(b, Block::Figure { caption: Some(cap), .. } if !cap.is_empty())),
        "expected figure with figcaption caption, got: {blocks:?}"
    );
}

#[test]
fn markdown_currency_guard_preserves_dollars_and_parses_real_math() {
    let md = "It costs $100 or $200 today, and $5.50 to $12.00 tomorrow, whereas $x^2 + y^2 = r^2$ and $2\\pi r$ are math.";
    let ingested = ingest_text_bytes(md.as_bytes(), "md", "Currency").unwrap();
    let inlines = match &ingested.book.chapters[0].blocks[0] {
        Block::Paragraph { c, .. } => c,
        other => panic!("expected paragraph, got {other:?}"),
    };
    let math_spans: Vec<&str> = inlines
        .iter()
        .filter_map(|i| match i {
            Inline::MathInline { source, .. } => Some(source.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(math_spans, vec!["x^2 + y^2 = r^2", "2\\pi r"]);
    let plain = ingested.book.extract_plain_text();
    assert!(plain.contains("$100 or $200"), "currency prose corrupted: {plain}");
}

fn assert_survives_rbook_and_render(book: &canonical_ir::CanonicalBook) {
    let rbk = canonical_ir::encode_rbook(book).unwrap();
    let decoded = canonical_ir::decode_rbook(&rbk).unwrap();
    let assets = std::collections::HashMap::new();
    let html = canonical_ir::render_book_html_chapters(
        &decoded,
        &assets,
        &canonical_ir::HtmlRenderOptions::default(),
    );
    assert!(!html.is_empty());
    let epub3 = canonical_ir::render_epub3_bytes(&decoded, &assets).unwrap();
    assert!(!epub3.is_empty());
}

#[test]
fn deeply_nested_markdown_blocks_and_inlines_do_not_overflow() {
    let md_quotes = format!("{}deep quote survives", "> ".repeat(5000));
    let ingested_q = ingest_text_bytes(md_quotes.as_bytes(), "md", "Deep Quotes").unwrap();
    let plain_q = ingested_q.book.extract_plain_text();
    assert!(plain_q.contains("deep quote survives"), "got: {plain_q}");
    assert_survives_rbook_and_render(&ingested_q.book);

    let md_strong = format!("{}core{}", "**".repeat(2500), "**".repeat(2500));
    let ingested_s = ingest_text_bytes(md_strong.as_bytes(), "md", "Deep Strong").unwrap();
    assert!(ingested_s.book.extract_plain_text().contains("core"));
    assert_survives_rbook_and_render(&ingested_s.book);

    let md_em = format!("{}core{}", "*".repeat(2500), "*".repeat(2500));
    let ingested_e = ingest_text_bytes(md_em.as_bytes(), "md", "Deep Em").unwrap();
    assert!(ingested_e.book.extract_plain_text().contains("core"));
    assert_survives_rbook_and_render(&ingested_e.book);

    let md_links = format!(
        "{}core{}",
        "[".repeat(2500),
        "](https://example.org)".repeat(2500)
    );
    let ingested_l = ingest_text_bytes(md_links.as_bytes(), "md", "Deep Links").unwrap();
    assert!(ingested_l.book.extract_plain_text().contains("core"));
    assert_survives_rbook_and_render(&ingested_l.book);
}

#[test]
fn deeply_nested_epub_blocks_and_inlines_do_not_overflow() {
    let container = br#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;
    let opf = br#"<?xml version="1.0" encoding="utf-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Deep EPUB</dc:title><dc:language>en</dc:language>
  </metadata>
  <manifest><item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/></manifest>
  <spine><itemref idref="ch1"/></spine>
</package>"#;
    let ch1 = format!(
        "<html><body>{}<p>{}EPUB deep text{}</p>{}</body></html>",
        "<blockquote>".repeat(5000),
        "<em>".repeat(5000),
        "</em>".repeat(5000),
        "</blockquote>".repeat(5000)
    );
    let epub = build_stored_zip(&[
        ("META-INF/container.xml", container),
        ("OEBPS/content.opf", opf),
        ("OEBPS/ch1.xhtml", ch1.as_bytes()),
    ]);

    let ingested = ingest_epub_bytes(&epub, "Deep EPUB").unwrap();
    let plain = ingested.book.extract_plain_text();
    assert!(plain.contains("EPUB deep text"), "got: {plain}");
    assert_survives_rbook_and_render(&ingested.book);
}

#[test]
fn deeply_nested_fb2_blocks_and_inlines_do_not_overflow() {
    let fb2 = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<FictionBook xmlns="http://www.gribuser.ru/xml/fictionbook/2.0">
  <description><title-info><book-title>Deep FB2</book-title><lang>en</lang></title-info></description>
  <body><section>{}<p>{}FB2 deep text{}</p>{}</section></body>
</FictionBook>"#,
        "<cite>".repeat(5000),
        "<emphasis>".repeat(5000),
        "</emphasis>".repeat(5000),
        "</cite>".repeat(5000)
    );

    let ingested = canonical_ir::ingest_fb2_bytes(fb2.as_bytes(), "Deep FB2").unwrap();
    let plain = ingested.book.extract_plain_text();
    assert!(plain.contains("FB2 deep text"), "got: {plain}");
    assert_survives_rbook_and_render(&ingested.book);
}

#[test]
fn deeply_nested_pdf_pages_tree_does_not_overflow() {
    let mut pdf = b"%PDF-1.4\n".to_vec();
    push_pdf_obj(&mut pdf, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
    // Linear 5,000-node /Pages chain terminating at a single leaf /Page (object 5002).
    for id in 2u32..5002u32 {
        let dict = format!("<< /Type /Pages /Kids [{} 0 R] /Count 1 >>", id + 1);
        push_pdf_obj(&mut pdf, id, dict.as_bytes());
    }
    push_pdf_obj(&mut pdf, 5002, b"<< /Type /Page /Parent 5001 0 R >>");
    pdf.extend_from_slice(b"trailer << /Root 1 0 R >>\n%%EOF\n");

    let ingested = ingest_pdf_bytes(&pdf, "Deep PDF Pages").unwrap();
    assert!(!ingested.book.chapters.is_empty());
}
