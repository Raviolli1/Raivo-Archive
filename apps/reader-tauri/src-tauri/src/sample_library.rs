use std::fs;
use std::path::PathBuf;

use index_compiler::{compile_tantivy_shard, ShardCompileOptions};
use manifest::{
    CuratorKeypair, GovernancePolicy, RecommendedCurator, RootManifestPayload, SignedRootManifest,
    MANIFEST_SCHEMA_VERSION,
};
use reader_core::{build_minimal_epub_bytes, ReaderEngine};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tantivy_p2p_vfs::CatalogDocument;


#[derive(Debug, Clone, Serialize)]
pub struct SampleBootstrapResult {
    pub curators_added: usize,
    pub books_imported: usize,
    pub shard_dir: PathBuf,
}

fn load_or_create_sample_key(path: &std::path::Path, label: &str) -> Result<CuratorKeypair, String> {
    if path.is_file() {
        if let Ok((kp, _)) = CuratorKeypair::load_key_file(path) {
            return Ok(kp);
        }
    }
    let kp = CuratorKeypair::generate().map_err(|e| e.to_string())?;
    let _ = kp.save_key_file(path, label);
    Ok(kp)
}

/// Compiles a verified public-domain sample catalog (EPUB + PDF) and subscribes two independent
/// curators so federated search, 1-click reader opening, and KOReader OPDS sync work immediately.
pub fn bootstrap_sample_public_domain_library(
    engine: &ReaderEngine,
) -> Result<SampleBootstrapResult, String> {
    let sample_root = engine.data_dir().join("sample_public_domain");
    let files_dir = sample_root.join("files");
    let shard_a = sample_root.join("shard_open_science");
    let shard_b = sample_root.join("shard_public_domain_errata");
    fs::create_dir_all(&files_dir).map_err(|e| e.to_string())?;

    let epub1 = build_minimal_epub_bytes(
        "The Elements of Euclid",
        "Euclid of Alexandria",
        &[
            (
                "Book I: Definitions",
                "<p>A point is that which has no part. A line is breadthless length. The extremities of a line are points.</p><p>A straight line is a line which lies evenly with the points on itself.</p>",
            ),
            (
                "Book I: Postulates",
                "<p>Let the following be postulated: to draw a straight line from any point to any point; to produce a finite straight line continuously in a straight line; and to describe a circle with any centre and distance.</p>",
            ),
        ],
    );
    let epub2 = build_minimal_epub_bytes(
        "On the Origin of Species",
        "Charles Darwin",
        &[
            (
                "Introduction",
                "<p>When on board H.M.S. Beagle, as naturalist, I was much struck with certain facts in the distribution of the inhabitants of South America, and in the geological relations of the present to the past inhabitants of that continent.</p>",
            ),
            (
                "Chapter I: Variation Under Domestication",
                "<p>When we look to the individuals of the same variety or sub-variety of our older cultivated plants and animals, one of the first points which strikes us is that they generally differ much more from each other than do the individuals of any one species or variety in a state of nature.</p>",
            ),
        ],
    );
    let pdf1 = build_minimal_pdf_bytes(
        "A Mathematical Theory of Communication (Excerpts)",
        "Claude E. Shannon (1948)",
        "The fundamental problem of communication is that of reproducing at one point either exactly or approximately a message selected at another point.",
    );

    let epub1_path = files_dir.join("elements_of_euclid.epub");
    let epub2_path = files_dir.join("origin_of_species.epub");
    let pdf1_path = files_dir.join("shannon_1948_excerpt.pdf");
    fs::write(&epub1_path, &epub1).map_err(|e| e.to_string())?;
    fs::write(&epub2_path, &epub2).map_err(|e| e.to_string())?;
    fs::write(&pdf1_path, &pdf1).map_err(|e| e.to_string())?;

    let sha1 = hex::encode(Sha256::digest(&epub1));
    let sha2 = hex::encode(Sha256::digest(&epub2));
    let sha3 = hex::encode(Sha256::digest(&pdf1));

    // Import into local rolling cache + Hot v2 background seeder
    engine
        .import_local_book(
            &epub1_path,
            Some("The Elements of Euclid".into()),
            Some("Euclid of Alexandria".into()),
            Some("en".into()),
            Some(1847),
        )
        .map_err(|e| e.to_string())?;
    engine
        .import_local_book(
            &epub2_path,
            Some("On the Origin of Species".into()),
            Some("Charles Darwin".into()),
            Some("en".into()),
            Some(1859),
        )
        .map_err(|e| e.to_string())?;
    engine
        .import_local_book(
            &pdf1_path,
            Some("A Mathematical Theory of Communication".into()),
            Some("Claude E. Shannon".into()),
            Some("en".into()),
            Some(1948),
        )
        .map_err(|e| e.to_string())?;

    // Compile two independent Phase 3 shards with overlapping file_sha256 to demonstrate federated deduplication
    let docs_a = vec![
        CatalogDocument {
            work_cluster_id: "W-EUCLID".into(),
            title: "The Elements of Euclid".into(),
            author: Some("Euclid of Alexandria".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1847),
            is_stem: true,
            filesize: epub1.len() as u64,
            demand_score: 96.0,
            file_sha256: Some(sha1.clone()),
            file_md5: None,
            bt2_merkle_root: Some(sha1.clone()),
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some("core-mathematics-v2".into()),
            oa_pdf_url: None,
            retrieval_json: None,
        },
        CatalogDocument {
            work_cluster_id: "W-SHANNON-1948".into(),
            title: "A Mathematical Theory of Communication".into(),
            author: Some("Claude E. Shannon".into()),
            isbn13: None,
            doi: Some("10.1002/j.1538-7305.1948.tb01338.x".into()),
            language: Some("en".into()),
            format: "pdf".into(),
            year: Some(1948),
            is_stem: true,
            filesize: pdf1.len() as u64,
            demand_score: 140.0,
            file_sha256: Some(sha3.clone()),
            file_md5: None,
            bt2_merkle_root: Some(sha3.clone()),
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some("core-stem-information-v2".into()),
            oa_pdf_url: None,
            retrieval_json: None,
        },
    ];
    let docs_b = vec![
        CatalogDocument {
            work_cluster_id: "W-DARWIN-1859".into(),
            title: "On the Origin of Species".into(),
            author: Some("Charles Darwin".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1859),
            is_stem: false,
            filesize: epub2.len() as u64,
            demand_score: 112.0,
            file_sha256: Some(sha2.clone()),
            file_md5: None,
            bt2_merkle_root: Some(sha2.clone()),
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some("core-natural-history-v2".into()),
            oa_pdf_url: None,
            retrieval_json: None,
        },
        CatalogDocument {
            work_cluster_id: "W-EUCLID-ERRATA".into(),
            title: "The Elements of Euclid (Verified Critical Edition)".into(),
            author: Some("Euclid of Alexandria".into()),
            isbn13: None,
            doi: None,
            language: Some("en".into()),
            format: "epub".into(),
            year: Some(1847),
            is_stem: true,
            filesize: epub1.len() as u64,
            demand_score: 96.0,
            file_sha256: Some(sha1),
            file_md5: None,
            bt2_merkle_root: None,
            v1_infohash: None,
            v2_infohash: None,
            collection_name: Some("core-mathematics-v2".into()),
            oa_pdf_url: None,
            retrieval_json: None,
        },
    ];

    compile_tantivy_shard(
        &docs_a,
        &shard_a,
        &ShardCompileOptions {
            shard_id: "open-science-sample".into(),
            build_torrent: false,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;
    compile_tantivy_shard(
        &docs_b,
        &shard_b,
        &ShardCompileOptions {
            shard_id: "public-domain-errata".into(),
            build_torrent: false,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;

    let k1 = load_or_create_sample_key(&sample_root.join("sample_k1.key.json"), "sample-science")?;
    let k2 = load_or_create_sample_key(&sample_root.join("sample_k2.key.json"), "sample-classics")?;
    let k3 = load_or_create_sample_key(&sample_root.join("sample_k3.key.json"), "sample-errata")?;

    // Compile a 3rd sample shard vouched for via Web-of-Trust `recommended_curators`
    // so new users can test 1-click recommended curator discovery immediately!
    let shard_c = sample_root.join("shard_sample_reference");
    let docs_c = vec![CatalogDocument {
        work_cluster_id: "W-SHANNON-ERRATA".into(),
        title: "A Mathematical Theory of Communication (Annotated 1948 Reprint)".into(),
        author: Some("Claude E. Shannon".into()),
        isbn13: None,
        doi: Some("10.1002/j.1538-7305.1948.tb01338.x".into()),
        language: Some("en".into()),
        format: "pdf".into(),
        year: Some(1948),
        is_stem: true,
        filesize: pdf1.len() as u64,
        demand_score: 145.0,
        file_sha256: Some(sha3),
        file_md5: None,
        bt2_merkle_root: None,
        v1_infohash: None,
        v2_infohash: None,
        collection_name: Some("sample-reference-v2".into()),
        oa_pdf_url: None,
        retrieval_json: None,
    }];
    compile_tantivy_shard(
        &docs_c,
        &shard_c,
        &ShardCompileOptions {
            shard_id: "sample-reference-errata".into(),
            build_torrent: false,
            ..Default::default()
        },
    )
    .map_err(|e| e.to_string())?;

    let signed_a = SignedRootManifest::sign_new(
        RootManifestPayload {
            schema_version: MANIFEST_SCHEMA_VERSION,
            curator_pubkey: k1.ed25519_uri(),
            curator_name: "Sample Science & Math".into(),
            sequence: 1,
            timestamp: 1_797_724_800,
            base_index_bt2: format!("btmh:1220{}", "11".repeat(32)),
            base_manifest_sha256: "22".repeat(32),
            delta_segments: vec![],
            offline_sqlite_bt2: None,
            bootstrap_relays: vec![],
            key_rotation: None,
            recommended_curators: vec![RecommendedCurator {
                alias: "Sample Reference & Errata".into(),
                governance: GovernancePolicy::single_key(&k3.public_key_bytes()),
                description: Some(
                    "Demo sibling curator with annotated metadata errata (click Subscribe to try Web-of-Trust discovery)."
                        .into(),
                ),
                suggested_priority: 120,
                nostr_relays: vec![],
                mirror_urls: vec![],
                local_shard_dir: Some(shard_c.to_string_lossy().into_owned()),
            }],
            codec_artifacts: vec![],
        },
        &k1,
    )
    .map_err(|e| e.to_string())?;

    let signed_b = SignedRootManifest::sign_new(
        RootManifestPayload {
            schema_version: MANIFEST_SCHEMA_VERSION,
            curator_pubkey: k2.ed25519_uri(),
            curator_name: "Sample Public-Domain Classics".into(),
            sequence: 1,
            timestamp: 1_797_724_801,
            base_index_bt2: format!("btmh:1220{}", "33".repeat(32)),
            base_manifest_sha256: "44".repeat(32),
            delta_segments: vec![],
            offline_sqlite_bt2: None,
            bootstrap_relays: vec![],
            key_rotation: None,
            recommended_curators: vec![RecommendedCurator {
                alias: "Sample Reference & Errata".into(),
                governance: GovernancePolicy::single_key(&k3.public_key_bytes()),
                description: None,
                suggested_priority: 120,
                nostr_relays: vec![],
                mirror_urls: vec![],
                local_shard_dir: Some(shard_c.to_string_lossy().into_owned()),
            }],
            codec_artifacts: vec![],
        },
        &k2,
    )
    .map_err(|e| e.to_string())?;

    engine
        .upsert_curator(
            "Sample Science & Math".into(),
            GovernancePolicy::single_key(&k1.public_key_bytes()),
            80,
            Some(shard_a.clone()),
            vec![],
            vec![],
            Some(signed_a),
        )
        .map_err(|e| e.to_string())?;
    engine
        .upsert_curator(
            "Sample Public-Domain Classics".into(),
            GovernancePolicy::single_key(&k2.public_key_bytes()),
            100,
            Some(shard_b),
            vec![],
            vec![],
            Some(signed_b),
        )
        .map_err(|e| e.to_string())?;

    Ok(SampleBootstrapResult {
        curators_added: 2,
        books_imported: 3,
        shard_dir: shard_a,
    })
}

/// Builds a compact, valid single-page PDF 1.4 document with Helvetica text so PDF.js renders cleanly.
pub fn build_minimal_pdf_bytes(title: &str, subtitle: &str, body: &str) -> Vec<u8> {
    let esc = |s: &str| {
        s.replace('\\', "\\\\")
            .replace('(', "\\(")
            .replace(')', "\\)")
    };
    let stream = format!(
        "BT\n/F1 18 Tf\n56 720 Td\n({}) Tj\n0 -24 Td\n/F1 12 Tf\n({}) Tj\n0 -36 Td\n/F1 11 Tf\n({}) Tj\nET\n",
        esc(title),
        esc(subtitle),
        esc(body)
    );
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets = vec![0usize];

    let push_obj = |pdf: &mut Vec<u8>, offsets: &mut Vec<usize>, num: usize, content: &str| {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{num} 0 obj\n{content}\nendobj\n").as_bytes());
    };

    push_obj(&mut pdf, &mut offsets, 1, "<< /Type /Catalog /Pages 2 0 R >>");
    push_obj(&mut pdf, &mut offsets, 2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
    push_obj(
        &mut pdf,
        &mut offsets,
        3,
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
    );
    push_obj(
        &mut pdf,
        &mut offsets,
        4,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    );
    push_obj(
        &mut pdf,
        &mut offsets,
        5,
        &format!("<< /Length {} >>\nstream\n{}endstream", stream.len(), stream),
    );

    let xref_offset = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", offsets.len()).as_bytes());
    for &off in &offsets[1..] {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            offsets.len()
        )
        .as_bytes(),
    );
    pdf
}
