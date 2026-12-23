//! External OPDS 1.2 (Atom XML + OpenSearch) & OPDS 2.0 (Readium WebPub JSON) client,
//! persisted catalog store, 1-click open-library presets, and cross-source work merging.
//!
//! Connects Raivo Archive's Discover search bar to the wider open digital library ecosystem
//! (Project Gutenberg OPDS, ManyBooks, Open Library OPDS 2.0, Standard Ebooks Patrons,
//! Calibre-Web, Kavita, Komga, and Tor `.onion` OPDS servers) while strictly honoring
//! `PrivacyTransport` (`SOCKS5h` for Tor/SOCKS5, fail-closed under `I2pSam`).

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use manifest::{fetch_url_bytes_with_auth, FederatedSearchHit, WorkMirrorSource};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tantivy_p2p_vfs::{compare_catalog_docs, CatalogDocument, SearchQuery, SearchSort};

use crate::error::ReaderCoreError;

const MAX_OPDS_FEED_BYTES: usize = 8 * 1024 * 1024;
const MAX_OPENSEARCH_BYTES: usize = 256 * 1024;

/// Persisted external OPDS 1.2 or OPDS 2.0 library subscription (saved in `opds_catalogs.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpdsCatalogSubscription {
    pub id: String,
    pub alias: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_template: Option<String>,
    /// `"opds-1.2"` | `"opds-2.0"` | `"auto"`
    #[serde(default = "default_feed_format")]
    pub feed_format: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_opds_priority")]
    pub trust_priority: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Safe UI-facing projection of [`OpdsCatalogSubscription`] that never exposes raw passwords.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpdsCatalogView {
    pub id: String,
    pub alias: String,
    pub url: String,
    pub search_template: Option<String>,
    pub feed_format: String,
    pub enabled: bool,
    pub trust_priority: u32,
    pub username: Option<String>,
    pub has_credentials: bool,
    pub last_checked_at: Option<u64>,
    pub last_error: Option<String>,
}

impl From<&OpdsCatalogSubscription> for OpdsCatalogView {
    fn from(sub: &OpdsCatalogSubscription) -> Self {
        Self {
            id: sub.id.clone(),
            alias: sub.alias.clone(),
            url: sub.url.clone(),
            search_template: sub.search_template.clone(),
            feed_format: sub.feed_format.clone(),
            enabled: sub.enabled,
            trust_priority: sub.trust_priority,
            username: sub.username.clone(),
            has_credentials: sub
                .username
                .as_deref()
                .map(|u| !u.trim().is_empty())
                .unwrap_or(false),
            last_checked_at: sub.last_checked_at,
            last_error: sub.last_error.clone(),
        }
    }
}

/// Built-in opt-in OPDS library preset surfaced in the UI for 1-click connection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpdsCatalogPreset {
    pub id: String,
    pub alias: String,
    pub url: String,
    pub search_template: Option<String>,
    pub feed_format: String,
    pub description: String,
    pub requires_auth: bool,
    pub already_added: bool,
}

/// Persisted list of user-configured external OPDS catalogs (`opds_catalogs.json`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpdsCatalogStore {
    pub schema_version: u32,
    pub catalogs: Vec<OpdsCatalogSubscription>,
}

impl Default for OpdsCatalogStore {
    fn default() -> Self {
        Self {
            schema_version: 1,
            catalogs: Vec::new(),
        }
    }
}

impl OpdsCatalogStore {
    pub fn load_or_default(path: &Path) -> Result<Self, ReaderCoreError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read(path)?;
        let mut store: Self = serde_json::from_slice(&raw)?;
        if store.schema_version == 0 {
            store.schema_version = 1;
        }
        Ok(store)
    }

    pub fn save_atomic(&self, path: &Path) -> Result<(), ReaderCoreError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp = path.with_extension("tmp");
        let bytes = serde_json::to_vec_pretty(self)?;
        fs::write(&tmp, bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn upsert(&mut self, sub: OpdsCatalogSubscription) {
        if let Some(existing) = self
            .catalogs
            .iter_mut()
            .find(|c| c.id == sub.id || c.url.eq_ignore_ascii_case(&sub.url))
        {
            *existing = sub;
        } else {
            self.catalogs.push(sub);
        }
    }

    pub fn remove(&mut self, id_or_alias: &str) -> bool {
        let before = self.catalogs.len();
        self.catalogs
            .retain(|c| c.id != id_or_alias && !c.alias.eq_ignore_ascii_case(id_or_alias));
        self.catalogs.len() < before
    }

    pub fn find(&self, id_or_alias: &str) -> Option<&OpdsCatalogSubscription> {
        self.catalogs
            .iter()
            .find(|c| c.id == id_or_alias || c.alias.eq_ignore_ascii_case(id_or_alias))
    }

    pub fn find_mut(&mut self, id_or_alias: &str) -> Option<&mut OpdsCatalogSubscription> {
        self.catalogs
            .iter_mut()
            .find(|c| c.id == id_or_alias || c.alias.eq_ignore_ascii_case(id_or_alias))
    }

    pub fn views(&self) -> Vec<OpdsCatalogView> {
        self.catalogs.iter().map(OpdsCatalogView::from).collect()
    }
}

/// Curated opt-in open digital libraries supporting standard OPDS 1.2 / 2.0.
pub fn builtin_opds_presets(store: &OpdsCatalogStore) -> Vec<OpdsCatalogPreset> {
    let presets = vec![
        (
            "manybooks-opds",
            "ManyBooks Public Domain",
            "https://manybooks.net/opds/index.php",
            Some("https://manybooks.net/opds/search?q={searchTerms}"),
            "opds-1.2",
            "50,000+ free public-domain and Creative Commons EPUBs with instant live OPDS 1.2 search.",
            false,
        ),
        (
            "gutenberg-opds",
            "Project Gutenberg Live OPDS",
            "https://www.gutenberg.org/ebooks/search.opds/?query={searchTerms}",
            Some("https://www.gutenberg.org/ebooks/search.opds/?query={searchTerms}"),
            "opds-1.2",
            "Live Project Gutenberg OPDS 1.2 search catalog with automatic 1-hop EPUB acquisition.",
            false,
        ),
        (
            "openlibrary-opds",
            "Open Library (OPDS 2.0)",
            "https://openlibrary.org/opds",
            Some("https://openlibrary.org/opds/search{?query,language,mode,media_type,limit}"),
            "opds-2.0",
            "Internet Archive Open Library Readium OPDS 2.0 JSON catalog.",
            false,
        ),
        (
            "standard-ebooks-opds",
            "Standard Ebooks (Patrons OPDS)",
            "https://standardebooks.org/feeds/opds",
            None,
            "opds-1.2",
            "Carefully typeset public-domain EPUBs. Requires a Standard Ebooks Patrons Circle email in Username.",
            true,
        ),
    ];

    presets
        .into_iter()
        .map(
            |(id, alias, url, search_template, feed_format, description, requires_auth)| {
                let already_added = store
                    .catalogs
                    .iter()
                    .any(|c| c.id == id || c.url.eq_ignore_ascii_case(url));
                OpdsCatalogPreset {
                    id: id.to_owned(),
                    alias: alias.to_owned(),
                    url: url.to_owned(),
                    search_template: search_template.map(ToOwned::to_owned),
                    feed_format: feed_format.to_owned(),
                    description: description.to_owned(),
                    requires_auth,
                    already_added,
                }
            },
        )
        .collect()
}

/// Discovered metadata after probing an OPDS 1.2/2.0 catalog endpoint.
#[derive(Debug, Clone)]
pub struct ProbedOpdsCatalog {
    pub detected_title: Option<String>,
    pub feed_format: String,
    pub search_template: Option<String>,
}

/// Single parsed book entry returned from an external OPDS 1.2 or OPDS 2.0 feed.
#[derive(Debug, Clone)]
pub struct OpdsParsedEntry {
    pub doc: CatalogDocument,
    pub opds_entry_url: Option<String>,
}

fn default_feed_format() -> String {
    "auto".to_owned()
}

fn default_true() -> bool {
    true
}

fn default_opds_priority() -> u32 {
    55
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Derives a deterministic slug ID from an OPDS catalog URL.
pub fn derive_opds_id(url: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(url.trim().to_ascii_lowercase().as_bytes());
    let hex_digest = hex::encode(hasher.finalize());
    format!("opds-{}", &hex_digest[..12])
}

/// Probes an OPDS 1.2 or OPDS 2.0 root (or direct search template) URL to detect title,
/// protocol version, and OpenSearch / RFC 6570 search template.
pub fn probe_opds_catalog(
    url: &str,
    username: Option<&str>,
    password: Option<&str>,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<ProbedOpdsCatalog, ReaderCoreError> {
    let trimmed = url.trim();
    validate_opds_url(trimmed)?;

    // Direct search template URL (e.g. Gutenberg `/ebooks/search.opds/?query={searchTerms}`)
    if trimmed.contains("{searchTerms}") || trimmed.contains("{?query") {
        let probe_url = expand_search_template(trimmed, "book", None, 5);
        let auth = make_basic_auth(username, password);
        let bytes = fetch_url_bytes_with_auth(
            &probe_url,
            socks5_proxy,
            timeout,
            MAX_OPDS_FEED_BYTES,
            Some("application/opds+json, application/atom+xml, application/xml, text/xml;q=0.9, */*;q=0.5"),
            auth,
        )?;
        let (fmt, title, _) = inspect_opds_document(&probe_url, &bytes, auth, socks5_proxy, timeout);
        return Ok(ProbedOpdsCatalog {
            detected_title: title,
            feed_format: fmt,
            search_template: Some(trimmed.to_owned()),
        });
    }

    let auth = make_basic_auth(username, password);
    let bytes = fetch_url_bytes_with_auth(
        trimmed,
        socks5_proxy,
        timeout,
        MAX_OPDS_FEED_BYTES,
        Some("application/opds+json, application/atom+xml, application/xml, text/xml;q=0.9, */*;q=0.5"),
        auth,
    )?;
    let (fmt, title, search_template) =
        inspect_opds_document(trimmed, &bytes, auth, socks5_proxy, timeout);
    Ok(ProbedOpdsCatalog {
        detected_title: title,
        feed_format: fmt,
        search_template,
    })
}

fn inspect_opds_document(
    base_url: &str,
    bytes: &[u8],
    auth: Option<(&str, Option<&str>)>,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> (String, Option<String>, Option<String>) {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
            let title = val
                .pointer("/metadata/title")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let search_template = find_opds2_search_template(base_url, &val);
            return ("opds-2.0".to_owned(), title, search_template);
        }
    }

    // OPDS 1.2 Atom XML
    let feed_head = text.split("<entry").next().unwrap_or(&text);
    let title = extract_xml_tag_text(feed_head, "title")
        .map(|s| decode_xml_entities(&s).trim().to_owned())
        .filter(|s| !s.is_empty());

    let mut search_template: Option<String> = None;
    let mut opensearch_desc_url: Option<String> = None;

    for link_tag in find_xml_tags(feed_head, "link") {
        let rel = extract_xml_attr(&link_tag, "rel")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !rel.split_whitespace().any(|r| r == "search") {
            continue;
        }
        let Some(raw_href) = extract_xml_attr(&link_tag, "href") else {
            continue;
        };
        let href = resolve_url(base_url, &decode_xml_entities(&raw_href));
        let mime = extract_xml_attr(&link_tag, "type")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if href.contains("{searchTerms}") {
            search_template = Some(href);
            break;
        } else if mime.contains("opensearchdescription") {
            opensearch_desc_url = Some(href);
        } else if search_template.is_none() && (mime.contains("atom") || mime.contains("opds")) {
            search_template = Some(href);
        }
    }

    if search_template.is_none() {
        if let Some(osd_url) = opensearch_desc_url {
            let osd_auth = if opds_auth_allowed_for_url(base_url, &osd_url) {
                auth
            } else {
                None
            };
            if let Ok(osd_bytes) = fetch_url_bytes_with_auth(
                &osd_url,
                socks5_proxy,
                timeout.min(Duration::from_secs(8)),
                MAX_OPENSEARCH_BYTES,
                Some("application/opensearchdescription+xml, application/xml, text/xml"),
                osd_auth,
            ) {
                let osd_xml = String::from_utf8_lossy(&osd_bytes);
                if let Some(tpl) = parse_opensearch_template(&osd_url, &osd_xml) {
                    search_template = Some(tpl);
                }
            }
        }
    }

    ("opds-1.2".to_owned(), title, search_template)
}

/// Queries a single subscribed OPDS 1.2 or OPDS 2.0 catalog and returns filtered [`FederatedSearchHit`]s.
pub fn search_opds_catalog(
    sub: &OpdsCatalogSubscription,
    query: &SearchQuery,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<Vec<FederatedSearchHit>, ReaderCoreError> {
    let qtext = query.text.trim();
    let effective_query = if !qtext.is_empty() {
        qtext.to_owned()
    } else if let Some(ref isbn) = query.isbn13 {
        isbn.trim().to_owned()
    } else if let Some(ref doi) = query.doi {
        doi.trim().to_owned()
    } else {
        String::new()
    };

    let (fetch_url, local_text_filter_needed) = match sub.search_template.as_deref() {
        Some(tpl) if !effective_query.is_empty() => (
            expand_search_template(
                tpl,
                &effective_query,
                query.language.as_deref(),
                query.effective_limit().min(25),
            ),
            false,
        ),
        // When query is empty and the catalog URL itself is a search template, avoid sending blank query
        Some(_) if sub.url.contains("{searchTerms}") || sub.url.contains("{?query") => {
            return Ok(Vec::new());
        }
        _ => (sub.url.clone(), !effective_query.is_empty()),
    };

    let auth = if opds_auth_allowed_for_url(&sub.url, &fetch_url) {
        make_basic_auth(sub.username.as_deref(), sub.password.as_deref())
    } else {
        None
    };
    let bytes = fetch_url_bytes_with_auth(
        &fetch_url,
        socks5_proxy,
        timeout,
        MAX_OPDS_FEED_BYTES,
        Some("application/opds+json, application/atom+xml, application/xml, text/xml;q=0.9, */*;q=0.5"),
        auth,
    )?;

    let parsed_entries = parse_opds_entries(&fetch_url, &sub.id, &bytes)?;
    let query_tokens: Vec<String> = effective_query
        .to_ascii_lowercase()
        .split_whitespace()
        .filter(|t| t.len() >= 2)
        .map(ToOwned::to_owned)
        .collect();

    let mut out = Vec::new();
    for (idx, item) in parsed_entries.into_iter().enumerate() {
        if !matches_query_filters(&item.doc, query, &query_tokens, local_text_filter_needed) {
            continue;
        }
        let rank_score = (8.5 - (idx as f64 * 0.15)).max(1.0);
        let mut mirror = WorkMirrorSource::from_doc(&sub.alias, "opds", &item.doc);
        mirror.opds_entry_url = item.opds_entry_url;
        mirror.opds_catalog_id = Some(sub.id.clone());

        out.push(FederatedSearchHit {
            score: rank_score,
            primary_curator: sub.alias.clone(),
            primary_shard_id: format!("opds:{}", sub.id),
            primary_trust_priority: sub.trust_priority,
            curators_vouching: vec![sub.alias.clone()],
            doc: item.doc,
            sources: vec![mirror],
        });
    }

    Ok(out)
}

/// Resolves a 1-hop OPDS entry feed URL (such as Project Gutenberg `/ebooks/84.opds`)
/// into a direct EPUB or PDF acquisition download URL.
pub fn resolve_opds_acquisition_url(
    entry_url: &str,
    preferred_format: &str,
    username: Option<&str>,
    password: Option<&str>,
    socks5_proxy: Option<&str>,
    timeout: Duration,
) -> Result<(String, String), ReaderCoreError> {
    validate_opds_url(entry_url)?;
    let auth = make_basic_auth(username, password);
    let bytes = fetch_url_bytes_with_auth(
        entry_url,
        socks5_proxy,
        timeout,
        MAX_OPDS_FEED_BYTES,
        Some("application/opds+json, application/atom+xml, application/xml, text/xml;q=0.9, */*;q=0.5"),
        auth,
    )?;

    let text = String::from_utf8_lossy(&bytes);
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(links) = val.get("links").and_then(|v| v.as_array()) {
                if let Some((url, fmt)) = pick_opds2_acquisition_link(entry_url, links, preferred_format)
                {
                    return Ok((url, fmt));
                }
            }
            if let Some(pubs) = val.get("publications").and_then(|v| v.as_array()) {
                for p in pubs {
                    if let Some(links) = p.get("links").and_then(|v| v.as_array()) {
                        if let Some((url, fmt)) =
                            pick_opds2_acquisition_link(entry_url, links, preferred_format)
                        {
                            return Ok((url, fmt));
                        }
                    }
                }
            }
        }
    }

    // OPDS 1.2 Atom XML: scan all <link> elements across the entry/feed
    if let Some((url, fmt)) = pick_opds1_acquisition_link(entry_url, &text, preferred_format) {
        return Ok((url, fmt));
    }

    Err(ReaderCoreError::DownloadFailed(format!(
        "OPDS entry '{entry_url}' contained no downloadable EPUB or PDF acquisition link"
    )))
}

/// Parses OPDS 1.2 (Atom XML) or OPDS 2.0 (Readium JSON) feed bytes into canonical book entries.
pub fn parse_opds_entries(
    base_url: &str,
    catalog_id: &str,
    bytes: &[u8],
) -> Result<Vec<OpdsParsedEntry>, ReaderCoreError> {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if trimmed.starts_with('{') {
        return parse_opds2_entries(base_url, catalog_id, trimmed);
    }
    Ok(parse_opds1_entries(base_url, catalog_id, &text))
}

fn parse_opds2_entries(
    base_url: &str,
    catalog_id: &str,
    json_text: &str,
) -> Result<Vec<OpdsParsedEntry>, ReaderCoreError> {
    let root: serde_json::Value = serde_json::from_str(json_text)?;
    let mut pubs: Vec<&serde_json::Value> = Vec::new();
    if let Some(arr) = root.get("publications").and_then(|v| v.as_array()) {
        pubs.extend(arr.iter());
    }
    if let Some(groups) = root.get("groups").and_then(|v| v.as_array()) {
        for g in groups {
            if let Some(arr) = g.get("publications").and_then(|v| v.as_array()) {
                pubs.extend(arr.iter());
            }
        }
    }

    let mut out = Vec::new();
    for (idx, p) in pubs.into_iter().enumerate() {
        let Some(meta) = p.get("metadata") else {
            continue;
        };
        let title = extract_opds2_localized_str(meta.get("title"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        if title.is_empty() {
            continue;
        }
        let author = extract_opds2_authors(meta.get("author"));
        let language = extract_opds2_language(meta.get("language"));
        let year = meta
            .get("published")
            .and_then(|v| v.as_str())
            .and_then(parse_year_prefix);
        let raw_id = meta
            .get("identifier")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let (isbn13, doi) = extract_ids_from_text(raw_id.as_deref().unwrap_or(""));

        let links = p
            .get("links")
            .and_then(|v| v.as_array())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let direct = pick_opds2_acquisition_link(base_url, links, "epub");
        let entry_link = if direct.is_none() {
            links.iter().find_map(|l| {
                let rel = l.get("rel").and_then(|v| v.as_str()).unwrap_or("");
                let mime = l.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if (rel == "self" || rel == "subsection" || mime.contains("opds"))
                    && l.get("href").and_then(|v| v.as_str()).is_some()
                {
                    l.get("href")
                        .and_then(|v| v.as_str())
                        .map(|h| resolve_url(base_url, h))
                } else {
                    None
                }
            })
        } else {
            None
        };

        let (oa_url, fmt) = match direct {
            Some((u, f)) => (Some(u), f),
            None if entry_link.is_some() => (None, "epub".to_owned()),
            None => continue,
        };

        let wid = build_opds_work_id(catalog_id, raw_id.as_deref(), &title, idx);
        out.push(OpdsParsedEntry {
            doc: CatalogDocument {
                work_cluster_id: wid,
                title,
                author,
                isbn13,
                doi,
                language,
                format: fmt,
                year,
                is_stem: false,
                filesize: 0,
                demand_score: 50.0,
                file_sha256: None,
                file_md5: None,
                bt2_merkle_root: None,
                v1_infohash: None,
                v2_infohash: None,
                collection_name: Some(format!("opds:{catalog_id}")),
                oa_pdf_url: oa_url,
                retrieval_json: None,
            },
            opds_entry_url: entry_link,
        });
    }

    Ok(out)
}

fn parse_opds1_entries(base_url: &str, catalog_id: &str, xml: &str) -> Vec<OpdsParsedEntry> {
    let mut out = Vec::new();
    let mut cursor = xml;
    let mut idx = 0usize;

    while let Some(start) = cursor.find("<entry") {
        let after_start = &cursor[start..];
        let Some(tag_close) = after_start.find('>') else {
            break;
        };
        let body_start = &after_start[tag_close + 1..];
        let Some(end) = body_start.find("</entry>") else {
            break;
        };
        let entry_xml = &body_start[..end];
        cursor = &body_start[end + "</entry>".len()..];

        let title = extract_xml_tag_text(entry_xml, "title")
            .map(|s| decode_xml_entities(&s).trim().to_owned())
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }

        // Skip navigation-only entries like Gutenberg's "Authors" / "Subjects" meta-facets
        let direct = pick_opds1_acquisition_link(base_url, entry_xml, "epub");
        let entry_sub_url = if direct.is_none() {
            pick_opds1_book_entry_link(base_url, entry_xml)
        } else {
            None
        };
        if direct.is_none() && entry_sub_url.is_none() {
            continue;
        }

        let author = extract_xml_tag_text(entry_xml, "author")
            .and_then(|a| extract_xml_tag_text(&a, "name"))
            .or_else(|| extract_xml_tag_text(entry_xml, "dc:creator"))
            .or_else(|| {
                // Gutenberg OPDS search puts the author inside <content type="text">Mary Shelley</content>
                extract_xml_tag_text(entry_xml, "content").filter(|c| {
                    let t = c.trim();
                    !t.is_empty() && t.len() <= 120 && !t.contains("matches your search")
                })
            })
            .map(|s| decode_xml_entities(&s).trim().to_owned())
            .filter(|s| !s.is_empty());

        let language = extract_xml_tag_text(entry_xml, "dc:language")
            .or_else(|| extract_xml_tag_text(entry_xml, "dcterms:language"))
            .map(|s| normalize_language_code(&decode_xml_entities(&s)))
            .filter(|s| !s.is_empty());

        let year = extract_xml_tag_text(entry_xml, "dcterms:issued")
            .or_else(|| extract_xml_tag_text(entry_xml, "dc:issued"))
            .or_else(|| extract_xml_tag_text(entry_xml, "dc:date"))
            .or_else(|| extract_xml_tag_text(entry_xml, "published"))
            .and_then(|s| parse_year_prefix(&s));

        let raw_id = extract_xml_tag_text(entry_xml, "id").map(|s| decode_xml_entities(&s));
        let dc_id = extract_xml_tag_text(entry_xml, "dc:identifier")
            .or_else(|| extract_xml_tag_text(entry_xml, "dcterms:identifier"))
            .map(|s| decode_xml_entities(&s))
            .unwrap_or_default();
        let (isbn13, doi) = extract_ids_from_text(&format!(
            "{} {}",
            raw_id.as_deref().unwrap_or(""),
            dc_id
        ));

        let (oa_url, fmt) = match direct {
            Some((u, f)) => (Some(u), f),
            None => (None, "epub".to_owned()),
        };

        let wid = build_opds_work_id(catalog_id, raw_id.as_deref(), &title, idx);
        idx += 1;

        out.push(OpdsParsedEntry {
            doc: CatalogDocument {
                work_cluster_id: wid,
                title,
                author,
                isbn13,
                doi,
                language,
                format: fmt,
                year,
                is_stem: false,
                filesize: 0,
                demand_score: 50.0,
                file_sha256: None,
                file_md5: None,
                bt2_merkle_root: None,
                v1_infohash: None,
                v2_infohash: None,
                collection_name: Some(format!("opds:{catalog_id}")),
                oa_pdf_url: oa_url,
                retrieval_json: None,
            },
            opds_entry_url: entry_sub_url,
        });
    }

    out
}

fn infer_opds_format_priority(mime: &str, lower_href: &str, preferred_format: &str) -> Option<(&'static str, u8)> {
    let fmt = if mime.contains("epub") || lower_href.contains(".epub") {
        "epub"
    } else if mime.contains("pdf") || lower_href.ends_with(".pdf") {
        "pdf"
    } else if mime.contains("fictionbook")
        || mime.contains("fb2")
        || lower_href.ends_with(".fb2.zip")
        || lower_href.ends_with(".fb2")
    {
        "fb2"
    } else if mime.contains("comicbook+zip") || lower_href.ends_with(".cbz") {
        "cbz"
    } else if mime.contains("djvu") || lower_href.ends_with(".djvu") {
        "djvu"
    } else if mime.contains("amazon.ebook") || lower_href.ends_with(".azw3") {
        "azw3"
    } else if mime.contains("mobipocket") || lower_href.ends_with(".mobi") {
        "mobi"
    } else if mime.contains("comicbook-rar") || lower_href.ends_with(".cbr") {
        "cbr"
    } else if mime.starts_with("text/plain") || lower_href.ends_with(".txt") {
        "txt"
    } else {
        return None;
    };

    let pref = preferred_format.trim().to_ascii_lowercase();
    let prio = if !pref.is_empty() && fmt == pref {
        0u8
    } else {
        match fmt {
            "epub" => 1,
            "pdf" => 2,
            "fb2" => 3,
            "cbz" => 4,
            "djvu" => 5,
            "azw3" => 6,
            "mobi" => 7,
            "cbr" => 8,
            "txt" => 9,
            _ => 10,
        }
    };
    Some((fmt, prio))
}

fn pick_opds1_acquisition_link(
    base_url: &str,
    xml: &str,
    preferred_format: &str,
) -> Option<(String, String)> {
    let mut best: Option<(u8, String, String)> = None;

    for link_tag in find_xml_tags(xml, "link") {
        let rel = extract_xml_attr(&link_tag, "rel")
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !rel.contains("acquisition") && rel != "enclosure" {
            continue;
        }
        let Some(raw_href) = extract_xml_attr(&link_tag, "href") else {
            continue;
        };
        let href = resolve_url(base_url, &decode_xml_entities(&raw_href));
        let mime = extract_xml_attr(&link_tag, "type")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let lower_href = href.to_ascii_lowercase();

        let Some((fmt, mut prio)) = infer_opds_format_priority(&mime, &lower_href, preferred_format) else {
            continue;
        };

        // Prefer open-access / direct acquisition over sample/buy; prefer epub3/images over plain
        if rel.contains("open-access") {
            prio = prio.saturating_sub(0);
        } else if rel.contains("buy") || rel.contains("sample") || rel.contains("borrow") {
            continue;
        }
        if lower_href.contains("noimages") {
            prio = prio.saturating_add(1);
        }

        if best.as_ref().map(|b| prio < b.0).unwrap_or(true) {
            best = Some((prio, href, fmt.to_owned()));
        }
    }

    best.map(|(_, url, fmt)| (url, fmt))
}

fn pick_opds1_book_entry_link(base_url: &str, entry_xml: &str) -> Option<String> {
    let id_text = extract_xml_tag_text(entry_xml, "id").unwrap_or_default();
    let lower_id = id_text.to_ascii_lowercase();
    // Skip facet/navigation subsections like `/ebooks/authors/search.opds`
    if lower_id.contains("/search") || lower_id.contains("/authors/") || lower_id.contains("/subjects/") {
        return None;
    }

    for link_tag in find_xml_tags(entry_xml, "link") {
        let rel = extract_xml_attr(&link_tag, "rel")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let mime = extract_xml_attr(&link_tag, "type")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let Some(raw_href) = extract_xml_attr(&link_tag, "href") else {
            continue;
        };
        let href = resolve_url(base_url, &decode_xml_entities(&raw_href));
        let lower_href = href.to_ascii_lowercase();
        if lower_href.contains("/search")
            || lower_href.contains("/authors/")
            || lower_href.contains("/subjects/")
            || lower_href.contains("?query=")
        {
            continue;
        }
        if (rel == "subsection" || rel == "alternate")
            && (mime.contains("opds") || mime.contains("atom+xml"))
            && (lower_href.ends_with(".opds") || lower_href.contains("/ebooks/"))
        {
            return Some(href);
        }
    }
    None
}

fn pick_opds2_acquisition_link(
    base_url: &str,
    links: &[serde_json::Value],
    preferred_format: &str,
) -> Option<(String, String)> {
    let mut best: Option<(u8, String, String)> = None;

    for link in links {
        let Some(raw_href) = link.get("href").and_then(|v| v.as_str()) else {
            continue;
        };
        let rels: Vec<&str> = match link.get("rel") {
            Some(serde_json::Value::String(s)) => vec![s.as_str()],
            Some(serde_json::Value::Array(arr)) => arr.iter().filter_map(|v| v.as_str()).collect(),
            _ => Vec::new(),
        };
        let is_acq = rels.iter().any(|r| {
            let l = r.to_ascii_lowercase();
            l.contains("acquisition") && !l.contains("buy") && !l.contains("borrow") && !l.contains("sample")
        });
        if !is_acq {
            continue;
        }
        let mime = link
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let href = resolve_url(base_url, raw_href);
        let lower_href = href.to_ascii_lowercase();

        let Some((fmt, prio)) = infer_opds_format_priority(&mime, &lower_href, preferred_format) else {
            continue;
        };

        if best.as_ref().map(|b| prio < b.0).unwrap_or(true) {
            best = Some((prio, href, fmt.to_owned()));
        }
    }

    best.map(|(_, url, fmt)| (url, fmt))
}

fn find_opds2_search_template(base_url: &str, root: &serde_json::Value) -> Option<String> {
    let links = root.get("links")?.as_array()?;
    for link in links {
        let is_search = match link.get("rel") {
            Some(serde_json::Value::String(s)) => s.eq_ignore_ascii_case("search"),
            Some(serde_json::Value::Array(arr)) => arr
                .iter()
                .filter_map(|v| v.as_str())
                .any(|s| s.eq_ignore_ascii_case("search")),
            _ => false,
        };
        if is_search {
            if let Some(href) = link.get("href").and_then(|v| v.as_str()) {
                return Some(resolve_url(base_url, href));
            }
        }
    }
    None
}

fn parse_opensearch_template(base_url: &str, osd_xml: &str) -> Option<String> {
    let mut best: Option<(u8, String)> = None;
    for tag in find_xml_tags(osd_xml, "Url") {
        let Some(raw_tpl) = extract_xml_attr(&tag, "template") else {
            continue;
        };
        let tpl = resolve_url(base_url, &decode_xml_entities(&raw_tpl));
        let mime = extract_xml_attr(&tag, "type")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let prio = if mime.contains("opds") {
            0u8
        } else if mime.contains("atom+xml") {
            1u8
        } else if mime.contains("xml") || mime.contains("json") {
            2u8
        } else {
            continue;
        };
        if best.as_ref().map(|b| prio < b.0).unwrap_or(true) {
            best = Some((prio, tpl));
        }
    }
    best.map(|(_, t)| t)
}

/// Expands OpenSearch (`{searchTerms}`) and RFC 6570 OPDS 2.0 (`{?query,language,limit}`) templates.
pub fn expand_search_template(
    template: &str,
    query: &str,
    language: Option<&str>,
    limit: usize,
) -> String {
    let encoded_q = percent_encode_query(query.trim());

    // RFC 6570 query expansion `{?query,...}` used by OPDS 2.0 (e.g. Open Library)
    if let Some(start) = template.find("{?") {
        if let Some(rel_end) = template[start..].find('}') {
            let end = start + rel_end;
            let var_list = &template[start + 2..end];
            let mut params: Vec<String> = Vec::new();
            for raw_var in var_list.split(',') {
                let var = raw_var.trim();
                match var {
                    "query" | "q" | "searchTerms" => {
                        if !encoded_q.is_empty() {
                            params.push(format!("{var}={encoded_q}"));
                        }
                    }
                    "language" | "lang" => {
                        if let Some(lang) = language.map(str::trim).filter(|s| !s.is_empty()) {
                            params.push(format!("{var}={}", percent_encode_query(lang)));
                        }
                    }
                    "limit" | "count" => {
                        params.push(format!("{var}={limit}"));
                    }
                    _ => {}
                }
            }
            let prefix = &template[..start];
            let suffix = &template[end + 1..];
            let sep = if prefix.contains('?') { '&' } else { '?' };
            return if params.is_empty() {
                format!("{prefix}{suffix}")
            } else {
                format!("{prefix}{sep}{}{suffix}", params.join("&"))
            };
        }
    }

    let mut out = template
        .replace("{searchTerms}", &encoded_q)
        .replace("{searchTerms?}", &encoded_q)
        .replace("{count?}", &limit.to_string())
        .replace("{count}", &limit.to_string())
        .replace("{startIndex?}", "1")
        .replace("{startPage?}", "1");

    // Strip any remaining optional `{foo?}` tokens
    while let Some(s) = out.find('{') {
        let Some(rel_e) = out[s..].find('}') else {
            break;
        };
        out.replace_range(s..=s + rel_e, "");
    }
    out
}

/// Merges search hits from Raivo Curators, external OPDS feeds, and Nostr NIP-35 relays into
/// unified multi-source work cards deduplicated by `file_sha256` -> `bt2` / `bt1` infohash ->
/// `isbn13` -> `doi` -> normalized `(title, author)`.
pub fn merge_multi_source_hits(
    hits: Vec<FederatedSearchHit>,
    limit: usize,
    offset: usize,
) -> Vec<FederatedSearchHit> {
    merge_multi_source_hits_sorted(hits, SearchSort::Relevance, limit, offset).0
}

/// Same as [`merge_multi_source_hits`] but orders merged works according to `sort_by`
/// and returns `(paged_hits, total_unique_merged)`.
pub fn merge_multi_source_hits_sorted(
    hits: Vec<FederatedSearchHit>,
    sort_by: SearchSort,
    limit: usize,
    offset: usize,
) -> (Vec<FederatedSearchHit>, usize) {
    let mut index_by_key: HashMap<String, usize> = HashMap::new();
    let mut merged: Vec<FederatedSearchHit> = Vec::new();

    for mut hit in hits {
        if hit.sources.is_empty() {
            let inferred_kind = if hit.primary_shard_id.starts_with("opds:") {
                "opds"
            } else if hit.primary_shard_id.starts_with("nostr:") {
                "nostr"
            } else {
                "curator"
            };
            hit.sources.push(WorkMirrorSource::from_doc(
                &hit.primary_curator,
                inferred_kind,
                &hit.doc,
            ));
        }

        let keys = canonical_work_match_keys(&hit.doc);
        let existing_idx = keys.iter().find_map(|k| index_by_key.get(k).copied());

        if let Some(pos) = existing_idx {
            let entry = &mut merged[pos];
            let before_sources = entry.sources.len();

            for v in hit.curators_vouching {
                if !entry.curators_vouching.iter().any(|x| x == &v) {
                    entry.curators_vouching.push(v);
                }
            }
            for src in hit.sources {
                if let Some(existing) = entry.sources.iter_mut().find(|existing| same_mirror(existing, &src)) {
                    for tr in src.trackers {
                        if !existing.trackers.iter().any(|t| t == &tr) {
                            existing.trackers.push(tr);
                        }
                    }
                    if existing.nostr_event_id.is_none() && src.nostr_event_id.is_some() {
                        existing.nostr_event_id = src.nostr_event_id;
                    }
                } else {
                    entry.sources.push(src);
                }
            }
            if hit.score > entry.score {
                entry.score = hit.score;
            }
            // Small corroboration boost when multiple independent sources offer the same work
            if entry.sources.len() > before_sources {
                entry.score += 0.35 * ((entry.sources.len() - before_sources) as f64);
            }

            let prefer_incoming_meta = hit.primary_trust_priority > entry.primary_trust_priority
                || (hit.primary_trust_priority == entry.primary_trust_priority
                    && metadata_richness(&hit.doc) > metadata_richness(&entry.doc));

            if prefer_incoming_meta {
                let old_doc = std::mem::replace(&mut entry.doc, hit.doc);
                enrich_merged_doc(&mut entry.doc, &old_doc);
                entry.primary_curator = hit.primary_curator;
                entry.primary_shard_id = hit.primary_shard_id;
                entry.primary_trust_priority = hit.primary_trust_priority;
            } else {
                enrich_merged_doc(&mut entry.doc, &hit.doc);
            }

            // Register any newly discovered keys (e.g. an OPDS hit added an ISBN-13 or Nostr added a BTIH)
            for k in canonical_work_match_keys(&entry.doc) {
                index_by_key.entry(k).or_insert(pos);
            }
        } else {
            let pos = merged.len();
            for k in keys {
                index_by_key.entry(k).or_insert(pos);
            }
            merged.push(hit);
        }
    }

    for hit in &mut merged {
        hit.sources.sort_by_key(WorkMirrorSource::transport_rank);
    }

    merged.sort_by(|a, b| match sort_by {
        SearchSort::Relevance => b
            .score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.sources.len().cmp(&a.sources.len()))
            .then_with(|| b.primary_trust_priority.cmp(&a.primary_trust_priority))
            .then_with(|| a.doc.work_cluster_id.cmp(&b.doc.work_cluster_id)),
        other => compare_catalog_docs(&a.doc, a.score, &b.doc, b.score, other)
            .then_with(|| b.sources.len().cmp(&a.sources.len())),
    });

    let total_unique = merged.len();
    let paged = merged.into_iter().skip(offset).take(limit).collect();
    (paged, total_unique)
}

/// Computes canonical match keys used to deduplicate works across Raivo Curators, OPDS libraries,
/// and Nostr NIP-35 torrent feeds.
pub fn canonical_work_match_keys(doc: &CatalogDocument) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(sha) = doc
        .file_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        keys.push(format!("sha256:{}", sha.to_ascii_lowercase()));
    }
    if let Some(v2) = doc
        .v2_infohash
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let normalized = v2
            .strip_prefix("urn:btmh:1220")
            .or_else(|| v2.strip_prefix("btmh:1220"))
            .unwrap_or(v2)
            .to_ascii_lowercase();
        if normalized.len() == 64 && normalized.bytes().all(|b| b.is_ascii_hexdigit()) {
            keys.push(format!("bt2:{normalized}"));
        }
    }
    if let Some(v1) = doc
        .v1_infohash
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let normalized = v1
            .strip_prefix("urn:btih:")
            .or_else(|| v1.strip_prefix("btih:"))
            .unwrap_or(v1)
            .to_ascii_lowercase();
        if normalized.len() == 40 && normalized.bytes().all(|b| b.is_ascii_hexdigit()) {
            keys.push(format!("bt1:{normalized}"));
        }
    }
    if let Some(isbn) = doc
        .isbn13
        .as_deref()
        .map(|s| s.chars().filter(char::is_ascii_digit).collect::<String>())
        .filter(|s| s.len() == 13)
    {
        keys.push(format!("isbn13:{isbn}"));
    }
    if let Some(doi) = doc
        .doi
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        keys.push(format!("doi:{}", doi.to_ascii_lowercase()));
    }
    let norm_title = normalize_work_title(&doc.title);
    let norm_surname = doc
        .author
        .as_deref()
        .map(extract_author_surname)
        .unwrap_or_default();
    if !norm_title.is_empty() && !norm_surname.is_empty() {
        keys.push(format!("ta:{norm_title}|{norm_surname}"));
    }
    if keys.is_empty() {
        keys.push(format!("work:{}", doc.work_cluster_id));
    }
    keys
}

fn normalize_work_title(raw: &str) -> String {
    // Strip subtitles after `:`, `;`, or ` (` so "Frankenstein; or, The Modern Prometheus" merges with "Frankenstein"
    let primary = raw
        .split([':', ';'])
        .next()
        .unwrap_or(raw)
        .split(" (")
        .next()
        .unwrap_or(raw);
    let cleaned: String = primary
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect();
    let mut words: Vec<&str> = cleaned.split_whitespace().collect();
    if let Some(first) = words.first() {
        if matches!(*first, "the" | "a" | "an") && words.len() > 1 {
            words.remove(0);
        }
    }
    words.join(" ")
}

fn extract_author_surname(raw: &str) -> String {
    // Handle multi-author strings separated by `;`, ` & `, ` and `, or `||`
    let first_author = raw
        .split("||")
        .next()
        .unwrap_or(raw)
        .split(';')
        .next()
        .unwrap_or(raw)
        .split(" and ")
        .next()
        .unwrap_or(raw)
        .split("::")
        .next()
        .unwrap_or(raw)
        .trim();

    let candidate = if let Some((surname, _rest)) = first_author.split_once(',') {
        // "Shelley, Mary Wollstonecraft, 1797-1851" -> "Shelley"
        surname.trim()
    } else {
        // "Mary Wollstonecraft Shelley" -> last alpha token (skipping trailing years / "et al.")
        first_author
            .split_whitespace()
            .rev()
            .find(|tok| {
                let clean: String = tok.chars().filter(|c| c.is_alphabetic()).collect();
                clean.len() >= 2 && !matches!(clean.to_ascii_lowercase().as_str(), "et" | "al" | "jr" | "sr" | "ed")
            })
            .unwrap_or("")
    };

    candidate
        .chars()
        .filter(|c| c.is_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn same_mirror(a: &WorkMirrorSource, b: &WorkMirrorSource) -> bool {
    a.source_label == b.source_label
        && a.format.eq_ignore_ascii_case(&b.format)
        && a.v2_infohash == b.v2_infohash
        && a.v1_infohash == b.v1_infohash
        && a.oa_pdf_url == b.oa_pdf_url
        && a.opds_entry_url == b.opds_entry_url
}

fn metadata_richness(doc: &CatalogDocument) -> u8 {
    let mut score = 0u8;
    if doc.author.is_some() {
        score += 2;
    }
    if doc.year.is_some() {
        score += 1;
    }
    if doc.isbn13.is_some() {
        score += 2;
    }
    if doc.doi.is_some() {
        score += 2;
    }
    if doc.file_sha256.is_some() {
        score += 2;
    }
    if doc.v2_infohash.is_some() || doc.v1_infohash.is_some() {
        score += 2;
    }
    score
}

fn enrich_merged_doc(dst: &mut CatalogDocument, src: &CatalogDocument) {
    if dst.author.is_none() && src.author.is_some() {
        dst.author = src.author.clone();
    }
    if dst.year.is_none() && src.year.is_some() {
        dst.year = src.year;
    }
    if dst.language.is_none() && src.language.is_some() {
        dst.language = src.language.clone();
    }
    if dst.isbn13.is_none() && src.isbn13.is_some() {
        dst.isbn13 = src.isbn13.clone();
    }
    if dst.doi.is_none() && src.doi.is_some() {
        dst.doi = src.doi.clone();
    }
    if dst.file_sha256.is_none() && src.file_sha256.is_some() {
        dst.file_sha256 = src.file_sha256.clone();
    }
    if dst.v2_infohash.is_none() && src.v2_infohash.is_some() {
        dst.v2_infohash = src.v2_infohash.clone();
    }
    if dst.bt2_merkle_root.is_none() && src.bt2_merkle_root.is_some() {
        dst.bt2_merkle_root = src.bt2_merkle_root.clone();
    }
    if dst.v1_infohash.is_none() && src.v1_infohash.is_some() {
        dst.v1_infohash = src.v1_infohash.clone();
    }
    if dst.retrieval_json.is_none() && src.retrieval_json.is_some() {
        dst.retrieval_json = src.retrieval_json.clone();
    }
    if dst.oa_pdf_url.is_none() && src.oa_pdf_url.is_some() {
        dst.oa_pdf_url = src.oa_pdf_url.clone();
    }
    if dst.filesize == 0 && src.filesize > 0 {
        dst.filesize = src.filesize;
    }
}

fn matches_query_filters(
    doc: &CatalogDocument,
    query: &SearchQuery,
    tokens: &[String],
    check_text: bool,
) -> bool {
    if let Some(ref fmt) = query.format {
        if !fmt.trim().is_empty() && !doc.format.eq_ignore_ascii_case(fmt.trim()) {
            return false;
        }
    }
    if let Some(ref lang) = query.language {
        if !lang.trim().is_empty() {
            let doc_lang = doc.language.as_deref().unwrap_or("");
            if !doc_lang.eq_ignore_ascii_case(lang.trim()) {
                return false;
            }
        }
    }
    if let Some(ymin) = query.year_min {
        if doc.year.map(|y| y < ymin).unwrap_or(true) {
            return false;
        }
    }
    if let Some(ymax) = query.year_max {
        if doc.year.map(|y| y > ymax).unwrap_or(true) {
            return false;
        }
    }
    if let Some(stem) = query.is_stem {
        if doc.is_stem != stem {
            return false;
        }
    }
    if let Some(ref isbn) = query.isbn13 {
        if !isbn.trim().is_empty() {
            let want: String = isbn.chars().filter(char::is_ascii_digit).collect();
            let got: String = doc
                .isbn13
                .as_deref()
                .unwrap_or("")
                .chars()
                .filter(char::is_ascii_digit)
                .collect();
            if got != want {
                return false;
            }
        }
    }
    if let Some(ref doi) = query.doi {
        let want = doi.trim().to_ascii_lowercase();
        if !want.is_empty() {
            let got = doc.doi.as_deref().unwrap_or("").trim().to_ascii_lowercase();
            if got != want {
                return false;
            }
        }
    }
    if let Some(min_sz) = query.min_filesize {
        if doc.filesize > 0 && doc.filesize < min_sz {
            return false;
        }
    }
    if let Some(max_sz) = query.max_filesize {
        if doc.filesize > 0 && doc.filesize > max_sz {
            return false;
        }
    }
    if query.p2p_only == Some(true) && !doc.has_p2p_swarm() {
        return false;
    }
    if check_text && !tokens.is_empty() {
        let hay = format!(
            "{} {} {} {}",
            doc.title,
            doc.author.as_deref().unwrap_or(""),
            doc.isbn13.as_deref().unwrap_or(""),
            doc.doi.as_deref().unwrap_or("")
        )
        .to_ascii_lowercase();
        if !tokens.iter().all(|t| hay.contains(t.as_str())) {
            return false;
        }
    }
    true
}

fn validate_opds_url(url: &str) -> Result<(), ReaderCoreError> {
    let trimmed = url.trim();
    if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
        return Err(ReaderCoreError::InvalidRequest(
            "OPDS catalog URL must start with http:// or https://".into(),
        ));
    }
    Ok(())
}

fn make_basic_auth<'a>(
    username: Option<&'a str>,
    password: Option<&'a str>,
) -> Option<(&'a str, Option<&'a str>)> {
    let u = username.map(str::trim).filter(|s| !s.is_empty())?;
    let p = password.filter(|s| !s.is_empty());
    Some((u, p))
}

/// Returns `true` only when `target_url` shares the exact host (case-insensitive) as
/// `catalog_url` and either matches scheme + effective port or upgrades `http:80` to `https:443`.
/// HTTPS-to-HTTP downgrades and cross-origin targets are always rejected.
pub fn opds_auth_allowed_for_url(catalog_url: &str, target_url: &str) -> bool {
    let Ok(cat) = reqwest::Url::parse(catalog_url.trim()) else {
        return false;
    };
    let Ok(tgt) = reqwest::Url::parse(target_url.trim()) else {
        return false;
    };
    if !matches!(cat.scheme(), "http" | "https") || !matches!(tgt.scheme(), "http" | "https") {
        return false;
    }
    let Some(cat_host) = cat.host_str() else {
        return false;
    };
    let Some(tgt_host) = tgt.host_str() else {
        return false;
    };
    if !cat_host.eq_ignore_ascii_case(tgt_host) {
        return false;
    }
    if cat.scheme().eq_ignore_ascii_case(tgt.scheme()) {
        return cat.port_or_known_default() == tgt.port_or_known_default();
    }
    // Permit only default-port HTTP -> HTTPS upgrade; reject HTTPS -> HTTP downgrade.
    cat.scheme().eq_ignore_ascii_case("http")
        && tgt.scheme().eq_ignore_ascii_case("https")
        && cat.port_or_known_default() == Some(80)
        && tgt.port_or_known_default() == Some(443)
}

fn build_opds_work_id(catalog_id: &str, raw_id: Option<&str>, title: &str, idx: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(catalog_id.as_bytes());
    hasher.update(b":");
    if let Some(rid) = raw_id.map(str::trim).filter(|s| !s.is_empty()) {
        hasher.update(rid.as_bytes());
    } else {
        hasher.update(title.as_bytes());
        hasher.update(format!(":{idx}").as_bytes());
    }
    let hex_str = hex::encode(hasher.finalize());
    format!("opds:{catalog_id}:{}", &hex_str[..16])
}

/// Resolves relative URLs (`//host/x`, `/path`, `sub/path`) against `base_url`.
pub fn resolve_url(base_url: &str, href: &str) -> String {
    let h = href.trim();
    if h.starts_with("http://") || h.starts_with("https://") {
        return h.to_owned();
    }
    let (scheme, after_scheme) = match base_url.split_once("://") {
        Some((s, rest)) => (s, rest),
        None => return h.to_owned(),
    };
    if h.starts_with("//") {
        return format!("{scheme}:{h}");
    }
    let (authority, path_and_query) = match after_scheme.find('/') {
        Some(pos) => (&after_scheme[..pos], &after_scheme[pos..]),
        None => (after_scheme, "/"),
    };
    if h.starts_with('/') {
        return format!("{scheme}://{authority}{h}");
    }
    let path_only = path_and_query.split(['?', '#']).next().unwrap_or("/");
    let dir = match path_only.rfind('/') {
        Some(pos) => &path_only[..=pos],
        None => "/",
    };
    format!("{scheme}://{authority}{dir}{h}")
}

fn percent_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            other => {
                out.push('%');
                out.push_str(&format!("{other:02X}"));
            }
        }
    }
    out
}

fn extract_opds2_localized_str(val: Option<&serde_json::Value>) -> Option<String> {
    match val? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Object(map) => map
            .get("en")
            .and_then(|v| v.as_str())
            .or_else(|| map.values().find_map(|v| v.as_str()))
            .map(ToOwned::to_owned),
        _ => None,
    }
}

fn extract_opds2_authors(val: Option<&serde_json::Value>) -> Option<String> {
    let mut names = Vec::new();
    match val? {
        serde_json::Value::String(s) => names.push(s.trim().to_owned()),
        serde_json::Value::Object(map) => {
            if let Some(n) = extract_opds2_localized_str(map.get("name")) {
                names.push(n);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                match item {
                    serde_json::Value::String(s) => names.push(s.trim().to_owned()),
                    serde_json::Value::Object(map) => {
                        if let Some(n) = extract_opds2_localized_str(map.get("name")) {
                            names.push(n);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    names.retain(|n| !n.is_empty());
    if names.is_empty() {
        None
    } else {
        Some(names.join(", "))
    }
}

fn extract_opds2_language(val: Option<&serde_json::Value>) -> Option<String> {
    let raw = match val? {
        serde_json::Value::String(s) => s.as_str(),
        serde_json::Value::Array(arr) => arr.first()?.as_str()?,
        _ => return None,
    };
    let norm = normalize_language_code(raw);
    if norm.is_empty() {
        None
    } else {
        Some(norm)
    }
}

fn normalize_language_code(raw: &str) -> String {
    let lower = raw
        .trim()
        .split(['-', '_', ';', '[', ' '])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match lower.as_str() {
        "eng" | "english" => "en".to_owned(),
        "ger" | "deu" | "german" => "de".to_owned(),
        "fre" | "fra" | "french" => "fr".to_owned(),
        "spa" | "spanish" => "es".to_owned(),
        "ita" | "italian" => "it".to_owned(),
        "por" | "portuguese" => "pt".to_owned(),
        "rus" | "russian" => "ru".to_owned(),
        "zho" | "chi" | "chinese" => "zh".to_owned(),
        "jpn" | "japanese" => "ja".to_owned(),
        other if other.chars().count() <= 8 => other.to_owned(),
        other => other.chars().take(8).collect(),
    }
}

fn parse_year_prefix(raw: &str) -> Option<i64> {
    let digits: String = raw
        .trim()
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take(4)
        .collect();
    if digits.len() == 4 {
        let y = digits.parse::<i64>().ok()?;
        if (1400..=2100).contains(&y) {
            return Some(y);
        }
    }
    None
}

fn extract_ids_from_text(raw: &str) -> (Option<String>, Option<String>) {
    let mut isbn13 = None;
    let mut doi = None;
    for token in raw.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
        let t = token.trim();
        let lower = t.to_ascii_lowercase();
        if isbn13.is_none() && (lower.contains("isbn:") || lower.starts_with("978") || lower.starts_with("979")) {
            let digits: String = t.chars().filter(char::is_ascii_digit).collect();
            if digits.len() == 13 && (digits.starts_with("978") || digits.starts_with("979")) {
                isbn13 = Some(digits);
            }
        }
        if doi.is_none() {
            if let Some(pos) = lower.find("10.") {
                let cand = &lower[pos..];
                if let Some((prefix, suffix)) = cand.split_once('/') {
                    if prefix.len() >= 7 && !suffix.is_empty() {
                        doi = Some(cand.trim_end_matches('.').to_owned());
                    }
                }
            }
        }
    }
    (isbn13, doi)
}

fn find_xml_tags(xml: &str, tag_name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let needle = format!("<{tag_name}");
    let mut rest = xml;
    while let Some(pos) = rest.find(&needle) {
        let after = &rest[pos..];
        let next_char = after.as_bytes().get(needle.len()).copied();
        if !matches!(next_char, Some(b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')) {
            rest = &after[needle.len()..];
            continue;
        }
        let Some(end) = after.find('>') else {
            break;
        };
        out.push(after[..=end].to_owned());
        rest = &after[end + 1..];
    }
    out
}

fn extract_xml_attr(tag: &str, attr_name: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let pattern = format!("{attr_name}={quote}");
        if let Some(idx) = tag.find(&pattern) {
            let val_start = idx + pattern.len();
            if let Some(val_end) = tag[val_start..].find(quote) {
                return Some(tag[val_start..val_start + val_end].to_owned());
            }
        }
    }
    None
}

fn extract_xml_tag_text(xml: &str, tag_name: &str) -> Option<String> {
    let open = format!("<{tag_name}");
    let close = format!("</{tag_name}>");
    let mut rest = xml;
    while let Some(pos) = rest.find(&open) {
        let after = &rest[pos..];
        let next_char = after.as_bytes().get(open.len()).copied();
        if !matches!(next_char, Some(b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/')) {
            rest = &after[open.len()..];
            continue;
        }
        let gt = after.find('>')?;
        if after[..gt].ends_with('/') {
            rest = &after[gt + 1..];
            continue;
        }
        let inner = &after[gt + 1..];
        let end = inner.find(&close)?;
        return Some(inner[..end].trim().to_owned());
    }
    None
}

fn decode_xml_entities(input: &str) -> String {
    crate::epub::decode_xml_entities(input)
}

/// Helper to create a configured [`OpdsCatalogSubscription`] with current timestamp.
pub fn make_opds_subscription(
    id: Option<String>,
    alias: String,
    url: String,
    search_template: Option<String>,
    feed_format: String,
    username: Option<String>,
    password: Option<String>,
) -> OpdsCatalogSubscription {
    let trimmed_url = url.trim().to_owned();
    let final_id = id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| derive_opds_id(&trimmed_url));
    OpdsCatalogSubscription {
        id: final_id,
        alias: alias.trim().to_owned(),
        url: trimmed_url,
        search_template,
        feed_format,
        enabled: true,
        trust_priority: default_opds_priority(),
        username: username.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()),
        password: password.filter(|s| !s.is_empty()),
        last_checked_at: Some(now_unix_secs()),
        last_error: None,
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    fn spawn_mock_opds_server() -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}");
        let handle = thread::spawn(move || {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut req_buf = [0u8; 4096];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");

                let (status, ct, body): (&str, &str, String) = match path {
                    "/opds1" => (
                        "200 OK",
                        "application/atom+xml",
                        r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Mock Community OPDS 1.2</title>
  <link rel="search" type="application/opensearchdescription+xml" href="/osd.xml"/>
</feed>"#
                            .to_owned(),
                    ),
                    "/osd.xml" => (
                        "200 OK",
                        "application/opensearchdescription+xml",
                        r#"<?xml version="1.0" encoding="UTF-8"?>
<OpenSearchDescription xmlns="http://a9.com/-/spec/opensearch/1.1/">
  <Url type="application/atom+xml;profile=opds-catalog" template="/search.opds?q={searchTerms}"/>
</OpenSearchDescription>"#
                            .to_owned(),
                    ),
                    p if p.starts_with("/search.opds") => (
                        "200 OK",
                        "application/atom+xml",
                        r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:dc="http://purl.org/dc/terms/">
  <title>Search Results</title>
  <entry>
    <id>urn:book:frankenstein-84</id>
    <title>Frankenstein; or, The Modern Prometheus</title>
    <author><name>Mary Wollstonecraft Shelley</name></author>
    <dc:language>en</dc:language>
    <dc:issued>1818</dc:issued>
    <link rel="subsection" type="application/atom+xml;profile=opds-catalog" href="/ebooks/84.opds"/>
  </entry>
</feed>"#
                            .to_owned(),
                    ),
                    "/ebooks/84.opds" => (
                        "200 OK",
                        "application/atom+xml",
                        r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Frankenstein</title>
  <link rel="http://opds-spec.org/acquisition/open-access" type="application/epub+zip" href="/files/frankenstein.epub"/>
</feed>"#
                            .to_owned(),
                    ),
                    "/opds2" => (
                        "200 OK",
                        "application/opds+json",
                        r#"{"metadata":{"title":"Mock Open Library OPDS 2.0"},"links":[{"rel":"search","href":"/opds2/search{?query,language,limit}","type":"application/opds+json","templated":true}]}"#
                            .to_owned(),
                    ),
                    p if p.starts_with("/opds2/search") => (
                        "200 OK",
                        "application/opds+json",
                        r#"{"metadata":{"title":"OPDS 2.0 Search"},"publications":[{"metadata":{"title":"Frankenstein","author":{"name":"Shelley, Mary"},"language":"eng","published":"1818-01-01","identifier":"urn:isbn:9780486282114"},"links":[{"rel":"http://opds-spec.org/acquisition/open-access","href":"/files/frankenstein-ol.epub","type":"application/epub+zip"}]}]}"#
                            .to_owned(),
                    ),
                    "/protected-opds" => {
                        let authed = req.lines().any(|l| {
                            l.split_once(':')
                                .map(|(k, v)| {
                                    k.eq_ignore_ascii_case("authorization")
                                        && v.trim() == "Basic cmVhZGVyOnNlY3JldA=="
                                })
                                .unwrap_or(false)
                        });
                        if authed {
                            (
                                "200 OK",
                                "application/atom+xml",
                                r#"<?xml version="1.0"?><feed><title>Private Calibre-Web</title><entry><id>1</id><title>Private Book</title><author><name>Ada Lovelace</name></author><link rel="http://opds-spec.org/acquisition" type="application/epub+zip" href="/private.epub"/></entry></feed>"#.to_owned(),
                            )
                        } else {
                            ("401 Unauthorized", "text/plain", "auth required".to_owned())
                        }
                    }
                    _ => ("404 Not Found", "text/plain", "not found".to_owned()),
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (base, handle)
    }

    #[test]
    fn opds1_opensearch_opds2_basic_auth_and_multi_source_work_merging() {
        let (base, server) = spawn_mock_opds_server();

        // 1. Probe OPDS 1.2 + auto-discover OpenSearch template
        let probed1 = probe_opds_catalog(
            &format!("{base}/opds1"),
            None,
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(probed1.feed_format, "opds-1.2");
        assert_eq!(
            probed1.detected_title.as_deref(),
            Some("Mock Community OPDS 1.2")
        );
        assert_eq!(
            probed1.search_template.as_deref(),
            Some(format!("{base}/search.opds?q={{searchTerms}}").as_str())
        );

        let sub1 = make_opds_subscription(
            Some("mock-opds1".into()),
            "Mock OPDS 1.2".into(),
            format!("{base}/opds1"),
            probed1.search_template,
            probed1.feed_format,
            None,
            None,
        );
        let q = SearchQuery::text("frankenstein");
        let hits1 = search_opds_catalog(&sub1, &q, None, Duration::from_secs(5)).unwrap();
        assert_eq!(hits1.len(), 1);
        let entry_url = hits1[0].sources[0].opds_entry_url.as_deref().unwrap();
        assert_eq!(entry_url, format!("{base}/ebooks/84.opds"));

        // 2. 1-hop acquisition link resolution (Gutenberg-style entry page)
        let (dl_url, fmt) =
            resolve_opds_acquisition_url(entry_url, "epub", None, None, None, Duration::from_secs(5))
                .unwrap();
        assert_eq!(dl_url, format!("{base}/files/frankenstein.epub"));
        assert_eq!(fmt, "epub");

        // 3. Probe & search OPDS 2.0 JSON feed with RFC 6570 template expansion
        let probed2 = probe_opds_catalog(
            &format!("{base}/opds2"),
            None,
            None,
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(probed2.feed_format, "opds-2.0");
        let sub2 = make_opds_subscription(
            Some("mock-opds2".into()),
            "Mock OPDS 2.0".into(),
            format!("{base}/opds2"),
            probed2.search_template,
            probed2.feed_format,
            None,
            None,
        );
        let hits2 = search_opds_catalog(&sub2, &q, None, Duration::from_secs(5)).unwrap();
        assert_eq!(hits2.len(), 1);
        assert_eq!(hits2[0].doc.isbn13.as_deref(), Some("9780486282114"));

        // 4. Authenticated OPDS (Calibre-Web / Standard Ebooks Patrons) enforces Basic Auth
        assert!(probe_opds_catalog(
            &format!("{base}/protected-opds"),
            None,
            None,
            None,
            Duration::from_secs(5)
        )
        .is_err());
        let authed = probe_opds_catalog(
            &format!("{base}/protected-opds"),
            Some("reader"),
            Some("secret"),
            None,
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(authed.detected_title.as_deref(), Some("Private Calibre-Web"));

        // 5. Multi-source work merging unites Curator BT swarm + OPDS 1.2 + OPDS 2.0 into ONE card!
        let curator_hit = FederatedSearchHit {
            score: 12.0,
            primary_curator: "Raivo Starter".into(),
            primary_shard_id: "starter-01".into(),
            primary_trust_priority: 75,
            curators_vouching: vec!["Raivo Starter".into()],
            doc: CatalogDocument {
                work_cluster_id: "ia:frankenstein1818".into(),
                title: "Frankenstein".into(),
                author: Some("Shelley, Mary Wollstonecraft, 1797-1851".into()),
                isbn13: None,
                doi: None,
                language: Some("en".into()),
                format: "epub".into(),
                year: Some(1818),
                is_stem: false,
                filesize: 480_000,
                demand_score: 95.0,
                file_sha256: None,
                file_md5: None,
                bt2_merkle_root: None,
                v1_infohash: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
                v2_infohash: None,
                collection_name: Some("internet-archive".into()),
                oa_pdf_url: Some("https://archive.org/download/frankenstein1818/frankenstein1818.epub".into()),
                retrieval_json: None,
            },
            sources: Vec::new(),
        };

        let mut all_hits = vec![curator_hit];
        all_hits.extend(hits1);
        all_hits.extend(hits2);

        let merged = merge_multi_source_hits(all_hits, 20, 0);
        assert_eq!(
            merged.len(),
            1,
            "all 3 Frankenstein sources must merge into a single unified work card"
        );
        assert_eq!(merged[0].sources.len(), 3);
        assert_eq!(merged[0].primary_curator, "Raivo Starter");
        assert_eq!(merged[0].doc.isbn13.as_deref(), Some("9780486282114"));
        assert!(merged[0].sources[0].v1_infohash.is_some());

        let _ = server.join();
    }

    #[test]
    fn normalize_language_code_handles_multibyte_utf8() {
        assert_eq!(normalize_language_code("Āāēīūčģķļņšž"), "Āāēīūčģķ");
        assert_eq!(normalize_language_code("русскийязык"), "русскийя");
        assert_eq!(normalize_language_code("中文测试日期一二三四"), "中文测试日期一二");
        assert_eq!(normalize_language_code("🔥📚🎉✨🚀🎯📖📕📘"), "🔥📚🎉✨🚀🎯📖📕");
        assert_eq!(normalize_language_code("latviešu"), "latviešu");
    }

    #[test]
    fn opds_auth_allowed_for_url_enforces_origin_and_blocks_downgrade() {
        assert!(opds_auth_allowed_for_url(
            "https://books.example/opds",
            "https://books.example/dl/1.epub"
        ));
        assert!(opds_auth_allowed_for_url(
            "https://books.example:443/opds",
            "https://BOOKS.EXAMPLE/dl/1.epub"
        ));
        assert!(opds_auth_allowed_for_url(
            "http://books.example/opds",
            "https://books.example/dl/1.epub"
        ));
        assert!(!opds_auth_allowed_for_url(
            "https://books.example/opds",
            "http://books.example/dl/1.epub"
        ));
        assert!(!opds_auth_allowed_for_url(
            "https://books.example/opds",
            "https://cdn.example/dl/1.epub"
        ));
        assert!(!opds_auth_allowed_for_url(
            "https://books.example:8443/opds",
            "https://books.example/dl/1.epub"
        ));
        assert!(!opds_auth_allowed_for_url(
            "http://books.example:8080/opds",
            "https://books.example/dl/1.epub"
        ));
    }
}
