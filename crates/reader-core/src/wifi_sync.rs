//! Local Wi-Fi Sync server ("Send to eReader / KOReader") exposing:
//! - `GET /opds` — Standard **OPDS 1.2 Acquisition Feed** (natively supported by KOReader,
//!   Moon+ Reader, PocketBook, FBReader, and Calibre over local Wi-Fi).
//! - `GET /` — Zero-JS, E-Ink-friendly HTML book shelf (works in Kindle / Kobo / phone browsers).
//! - `GET /books/<sha256>/<filename>` — Direct streaming download verified strictly against
//!   the local cache registry (prevents path traversal).
//! - `GET /api/books` — JSON catalog listing.
//! - Optional 6-digit pairing PIN (`?pin=...`, `X-Sync-Pin`, or HTTP Basic Auth) for shared Wi-Fi safety.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::canonical::{
    discover_adjacent_asset_pools, is_rbk_file, render_rbk_bytes_to_epub3, render_rbk_bytes_to_html,
};
use crate::error::ReaderCoreError;
use crate::seeder::CachedBookEntry;

/// Live status payload returned to the native UI so users see the exact LAN URL, OPDS URL, and PIN.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WifiSyncStatus {
    pub running: bool,
    pub bind_addr: String,
    pub lan_ip: String,
    pub port: u16,
    pub portal_url: String,
    pub opds_url: String,
    pub pin: Option<String>,
    pub books_available: usize,
}

/// Running local Wi-Fi Sync HTTP/1.1 + OPDS 1.2 server.
pub struct WifiSyncServer {
    bind_addr: String,
    lan_ip: String,
    port: u16,
    pin: Option<String>,
    books: Arc<RwLock<HashMap<String, CachedBookEntry>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl WifiSyncServer {
    /// Starts the local Wi-Fi Sync server bound to `bind_ip:port` (`0` = OS ephemeral port).
    pub fn start(
        bind_ip: &str,
        port: u16,
        require_pin: bool,
        initial_books: Vec<CachedBookEntry>,
    ) -> Result<Self, ReaderCoreError> {
        Self::start_with_assets(bind_ip, port, require_pin, initial_books, None)
    }

    /// Starts the local Wi-Fi Sync server with an optional Tier 2 [`corpus_pack::GlobalAssetPool`]
    /// directory used when synthesizing EPUB 3.3 / HTML5 on the fly from `.rbk` books.
    pub fn start_with_assets(
        bind_ip: &str,
        port: u16,
        require_pin: bool,
        initial_books: Vec<CachedBookEntry>,
        tier2_assets_dir: Option<PathBuf>,
    ) -> Result<Self, ReaderCoreError> {
        let listener = TcpListener::bind((bind_ip, port))
            .map_err(|e| ReaderCoreError::WifiSync(format!("bind {bind_ip}:{port} failed: {e}")))?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let lan_ip = if bind_ip == "127.0.0.1" {
            "127.0.0.1".to_owned()
        } else {
            detect_lan_ipv4().to_string()
        };

        let pin = if require_pin {
            Some(generate_6_digit_pin()?)
        } else {
            None
        };

        let mut map = HashMap::with_capacity(initial_books.len());
        for b in initial_books {
            map.insert(b.file_sha256.to_ascii_lowercase(), b);
        }
        let books = Arc::new(RwLock::new(map));
        let stop = Arc::new(AtomicBool::new(false));

        let books_bg = Arc::clone(&books);
        let stop_bg = Arc::clone(&stop);
        let pin_bg = pin.clone();
        let assets_bg = tier2_assets_dir.map(Arc::new);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
                        let books_req = Arc::clone(&books_bg);
                        let pin_req = pin_bg.clone();
                        let assets_req = assets_bg.clone();
                        thread::spawn(move || {
                            let _ = handle_http_request(
                                stream,
                                &books_req,
                                pin_req.as_deref(),
                                assets_req.as_deref().map(PathBuf::as_path),
                            );
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(25));
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            bind_addr: local_addr.to_string(),
            lan_ip,
            port: local_addr.port(),
            pin,
            books,
            stop,
            handle: Some(handle),
        })
    }

    /// Updates the live set of books served over `/opds`, `/`, and `/books/...`.
    pub fn update_books(&self, list: Vec<CachedBookEntry>) {
        if let Ok(mut guard) = self.books.write() {
            guard.clear();
            for b in list {
                guard.insert(b.file_sha256.to_ascii_lowercase(), b);
            }
        }
    }

    pub fn status(&self) -> WifiSyncStatus {
        let count = self.books.read().map(|g| g.len()).unwrap_or(0);
        let base = format!("http://{}:{}", self.lan_ip, self.port);
        let (portal_url, opds_url) = match &self.pin {
            Some(p) => (format!("{base}/?pin={p}"), format!("{base}/opds?pin={p}")),
            None => (format!("{base}/"), format!("{base}/opds")),
        };
        WifiSyncStatus {
            running: !self.stop.load(Ordering::SeqCst),
            bind_addr: self.bind_addr.clone(),
            lan_ip: self.lan_ip.clone(),
            port: self.port,
            portal_url,
            opds_url,
            pin: self.pin.clone(),
            books_available: count,
        }
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WifiSyncServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_http_request(
    stream: TcpStream,
    books: &RwLock<HashMap<String, CachedBookEntry>>,
    expected_pin: Option<&str>,
    tier2_assets_dir: Option<&Path>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return write_simple_response(reader.get_mut(), 400, "Bad Request", "text/plain", b"Bad Request");
    }
    let method = parts[0];
    let target = parts[1];

    let mut headers: HashMap<String, String> = HashMap::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    if method != "GET" && method != "HEAD" {
        return write_simple_response(
            reader.get_mut(),
            405,
            "Method Not Allowed",
            "text/plain",
            b"Method Not Allowed",
        );
    }

    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let query_pin = parse_query_param(query, "pin");

    // Enforce optional 6-digit pairing PIN via ?pin=, X-Sync-Pin, or HTTP Basic Auth password
    if let Some(pin) = expected_pin {
        let header_pin = headers.get("x-sync-pin").map(String::as_str);
        let basic_ok = headers
            .get("authorization")
            .and_then(|v| v.strip_prefix("Basic "))
            .and_then(|b64| base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok())
            .and_then(|raw| String::from_utf8(raw).ok())
            .map(|cred| cred.ends_with(&format!(":{pin}")) || cred == pin)
            .unwrap_or(false);

        if query_pin.as_deref() != Some(pin) && header_pin != Some(pin) && !basic_ok {
            let body = b"Pairing PIN required. Append ?pin=XXXXXX or use HTTP Basic password = PIN.";
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"Library Wi-Fi Sync (PIN)\"\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let s = reader.get_mut();
            s.write_all(resp.as_bytes())?;
            if method == "GET" {
                s.write_all(body)?;
            }
            return s.flush();
        }
    }

    let mut list: Vec<CachedBookEntry> = books
        .read()
        .map(|g| g.values().cloned().collect())
        .unwrap_or_default();
    list.sort_by(|a, b| a.title.cmp(&b.title));

    let pin_suffix = expected_pin
        .map(|p| format!("?pin={p}"))
        .unwrap_or_default();

    if path == "/opds" || path == "/opds/" || path == "/opds.xml" {
        let xml = render_opds_feed(&list, &pin_suffix);
        return write_response(
            reader.get_mut(),
            method == "HEAD",
            200,
            "OK",
            "application/atom+xml; profile=opds-catalog; kind=acquisition; charset=utf-8",
            xml.as_bytes(),
        );
    }

    if path == "/" || path == "/index.html" {
        let html = render_eink_portal(&list, &pin_suffix);
        return write_response(
            reader.get_mut(),
            method == "HEAD",
            200,
            "OK",
            "text/html; charset=utf-8",
            html.as_bytes(),
        );
    }

    if path == "/api/books" {
        let json = serde_json::to_vec_pretty(&list).unwrap_or_else(|_| b"[]".to_vec());
        return write_response(
            reader.get_mut(),
            method == "HEAD",
            200,
            "OK",
            "application/json; charset=utf-8",
            &json,
        );
    }

    if let Some(rest) = path.strip_prefix("/books/") {
        let mut segs = rest.split('/');
        let sha = segs.next().unwrap_or("").to_ascii_lowercase();
        let req_filename = segs.next().unwrap_or("").to_ascii_lowercase();
        let query_fmt = parse_query_param(query, "format").map(|f| f.to_ascii_lowercase());
        let entry = books
            .read()
            .ok()
            .and_then(|g| g.get(&sha).cloned());
        if let Some(book) = entry {
            if is_canonical_rbk_entry(&book) {
                let want_html = query_fmt.as_deref() == Some("html")
                    || req_filename.ends_with(".html")
                    || req_filename.ends_with(".htm");
                let want_raw_rbk = query_fmt.as_deref() == Some("rbk")
                    || query_fmt.as_deref() == Some("rbook")
                    || req_filename.ends_with(".rbk")
                    || req_filename.ends_with(".rbook");

                if !want_raw_rbk {
                    if let Ok(raw_rbk) = fs::read(&book.file_path) {
                        let adjacent = discover_adjacent_asset_pools(&book.file_path);
                        let mut pools: Vec<&Path> = Vec::new();
                        if let Some(d) = tier2_assets_dir {
                            pools.push(d);
                        }
                        for adj in &adjacent {
                            if !pools.contains(&adj.as_path()) {
                                pools.push(adj.as_path());
                            }
                        }

                        if want_html {
                            if let Ok((_, html)) = render_rbk_bytes_to_html(&raw_rbk, &pools) {
                                let body = html.into_bytes();
                                let safe_name = safe_download_filename(&book.title, "html");
                                let header = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nContent-Disposition: inline; filename=\"{safe_name}\"\r\nETag: \"{}-html\"\r\nConnection: close\r\n\r\n",
                                    body.len(),
                                    book.file_sha256
                                );
                                let s = reader.get_mut();
                                s.write_all(header.as_bytes())?;
                                if method == "GET" {
                                    s.write_all(&body)?;
                                }
                                return s.flush();
                            }
                        } else if let Ok((_, epub_bytes)) = render_rbk_bytes_to_epub3(&raw_rbk, &pools) {
                            let safe_name = safe_download_filename(&book.title, "epub");
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/epub+zip\r\nContent-Length: {}\r\nContent-Disposition: attachment; filename=\"{safe_name}\"\r\nETag: \"{}-epub3\"\r\nConnection: close\r\n\r\n",
                                epub_bytes.len(),
                                book.file_sha256
                            );
                            let s = reader.get_mut();
                            s.write_all(header.as_bytes())?;
                            if method == "GET" {
                                s.write_all(&epub_bytes)?;
                            }
                            return s.flush();
                        }
                    }
                }
            }

            if let Ok(mut file) = File::open(&book.file_path) {
                let len = file.metadata().map(|m| m.len()).unwrap_or(book.size_bytes);
                let mime = mime_for_format(&book.format);
                let safe_name = safe_download_filename(&book.title, &book.format);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {len}\r\nContent-Disposition: attachment; filename=\"{safe_name}\"\r\nETag: \"{}\"\r\nConnection: close\r\n\r\n",
                    book.file_sha256
                );
                let s = reader.get_mut();
                s.write_all(header.as_bytes())?;
                if method == "GET" {
                    std::io::copy(&mut file, s)?;
                }
                return s.flush();
            }
        }
        return write_simple_response(reader.get_mut(), 404, "Not Found", "text/plain", b"Book not found");
    }

    write_simple_response(reader.get_mut(), 404, "Not Found", "text/plain", b"Not Found")
}

fn is_canonical_rbk_entry(book: &CachedBookEntry) -> bool {
    let fmt = book.format.trim().to_ascii_lowercase();
    fmt == "rbk" || fmt == "rbook" || is_rbk_file(&book.file_path)
}

fn render_opds_feed(books: &[CachedBookEntry], pin_suffix: &str) -> String {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:dcterms="http://purl.org/dc/terms/" xmlns:opds="http://opds-spec.org/2010/catalog">
  <id>urn:decentralized-library:local-opds</id>
  <title>Decentralized Library — Local Wi-Fi Sync</title>
  <updated>2026-12-20T00:00:00Z</updated>
  <author><name>Local Reader Library</name></author>
  <link rel="self" href="/opds" type="application/atom+xml;profile=opds-catalog;kind=acquisition"/>
  <link rel="start" href="/opds" type="application/atom+xml;profile=opds-catalog;kind=acquisition"/>
"#,
    );

    for b in books {
        let is_rbk = is_canonical_rbk_entry(b);
        let author = b.author.as_deref().unwrap_or("Unknown Author");
        xml.push_str("  <entry>\n");
        xml.push_str(&format!("    <id>urn:sha256:{}</id>\n", b.file_sha256));
        xml.push_str(&format!("    <title>{}</title>\n", escape_xml(&b.title)));
        xml.push_str(&format!(
            "    <author><name>{}</name></author>\n",
            escape_xml(author)
        ));
        if let Some(ref lang) = b.language {
            xml.push_str(&format!(
                "    <dcterms:language>{}</dcterms:language>\n",
                escape_xml(lang)
            ));
        }
        if is_rbk {
            let epub_name = safe_download_filename(&b.title, "epub");
            let html_name = safe_download_filename(&b.title, "html");
            let rbk_name = safe_download_filename(&b.title, "rbk");
            let epub_href = format!("/books/{}/{}{}", b.file_sha256, epub_name, pin_suffix);
            let html_href = format!("/books/{}/{}{}", b.file_sha256, html_name, pin_suffix);
            let rbk_href = format!("/books/{}/{}{}", b.file_sha256, rbk_name, pin_suffix);
            xml.push_str(&format!(
                "    <summary>RBK → EPUB 3.3 (on the fly) · {} bytes canonical</summary>\n",
                b.size_bytes
            ));
            xml.push_str(&format!(
                "    <link rel=\"http://opds-spec.org/acquisition\" href=\"{}\" type=\"application/epub+zip\"/>\n",
                escape_xml(&epub_href)
            ));
            xml.push_str(&format!(
                "    <link rel=\"http://opds-spec.org/acquisition\" href=\"{}\" type=\"text/html\"/>\n",
                escape_xml(&html_href)
            ));
            xml.push_str(&format!(
                "    <link rel=\"http://opds-spec.org/acquisition\" href=\"{}\" type=\"application/vnd.raivo.rbook\" length=\"{}\"/>\n",
                escape_xml(&rbk_href),
                b.size_bytes
            ));
        } else {
            let filename = safe_download_filename(&b.title, &b.format);
            let mime = mime_for_format(&b.format);
            let href = format!("/books/{}/{}{}", b.file_sha256, filename, pin_suffix);
            xml.push_str(&format!(
                "    <summary>{} · {} bytes</summary>\n",
                escape_xml(&b.format.to_ascii_uppercase()),
                b.size_bytes
            ));
            xml.push_str(&format!(
                "    <link rel=\"http://opds-spec.org/acquisition\" href=\"{}\" type=\"{}\" length=\"{}\"/>\n",
                escape_xml(&href),
                mime,
                b.size_bytes
            ));
        }
        xml.push_str("  </entry>\n");
    }

    xml.push_str("</feed>\n");
    xml
}

fn render_eink_portal(books: &[CachedBookEntry], pin_suffix: &str) -> String {
    let mut rows = String::new();
    for b in books {
        let author = b.author.as_deref().unwrap_or("Unknown Author");
        let kb = b.size_bytes.div_ceil(1024);
        if is_canonical_rbk_entry(b) {
            let epub_href = format!(
                "/books/{}/{}{}",
                b.file_sha256,
                safe_download_filename(&b.title, "epub"),
                pin_suffix
            );
            let html_href = format!(
                "/books/{}/{}{}",
                b.file_sha256,
                safe_download_filename(&b.title, "html"),
                pin_suffix
            );
            let rbk_href = format!(
                "/books/{}/{}{}",
                b.file_sha256,
                safe_download_filename(&b.title, "rbk"),
                pin_suffix
            );
            rows.push_str(&format!(
                "<li><a href=\"{}\"><strong>{}</strong></a> — {} <span>[RBK → EPUB 3.3 · {} KiB]</span> · <a href=\"{}\">HTML</a> · <a href=\"{}\">RBK</a></li>\n",
                escape_xml(&epub_href),
                escape_xml(&b.title),
                escape_xml(author),
                kb,
                escape_xml(&html_href),
                escape_xml(&rbk_href),
            ));
        } else {
            let filename = safe_download_filename(&b.title, &b.format);
            let href = format!("/books/{}/{}{}", b.file_sha256, filename, pin_suffix);
            rows.push_str(&format!(
                "<li><a href=\"{}\"><strong>{}</strong></a> — {} <span>[{} · {} KiB]</span></li>\n",
                escape_xml(&href),
                escape_xml(&b.title),
                escape_xml(author),
                escape_xml(&b.format.to_ascii_uppercase()),
                kb
            ));
        }
    }
    if rows.is_empty() {
        rows.push_str("<li>No books downloaded locally yet.</li>");
    }
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width, initial-scale=1"/>
<title>Send to eReader — Local Wi-Fi Sync</title>
<style>
  body {{ font-family: Georgia, serif; max-width: 680px; margin: 24px auto; padding: 0 16px; color: #111; background: #fff; line-height: 1.5; }}
  h1 {{ font-size: 1.4rem; border-bottom: 2px solid #111; padding-bottom: 8px; }}
  .opds {{ padding: 10px 12px; border: 1px solid #333; margin-bottom: 20px; font-size: 0.95rem; }}
  ul {{ list-style: none; padding: 0; }}
  li {{ padding: 10px 0; border-bottom: 1px solid #ccc; }}
  a {{ color: #000; text-decoration: underline; }}
  span {{ color: #444; font-size: 0.9rem; }}
</style>
</head>
<body>
  <h1>Local Library Wi-Fi Sync</h1>
  <div class="opds">
    <strong>KOReader / OPDS Feed:</strong> <a href="/opds{pin_suffix}"><code>/opds{pin_suffix}</code></a>
  </div>
  <ul>
    {rows}
  </ul>
</body>
</html>
"#
    )
}

fn write_simple_response(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    write_response(stream, false, code, reason, content_type, body)
}

fn write_response(
    stream: &mut TcpStream,
    head_only: bool,
    code: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn parse_query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(v.to_owned());
            }
        }
    }
    None
}

pub(crate) fn mime_for_format(format: &str) -> &'static str {
    match format.trim().to_ascii_lowercase().as_str() {
        "epub" => "application/epub+zip",
        "rbk" | "rbook" => "application/vnd.raivo.rbook",
        "html" | "htm" => "text/html; charset=utf-8",
        "pdf" => "application/pdf",
        "fb2" | "fb2.zip" => "application/x-fictionbook+xml",
        "djvu" => "image/vnd.djvu",
        "cbz" => "application/vnd.comicbook+zip",
        "cbr" => "application/vnd.comicbook-rar",
        "mobi" => "application/x-mobipocket-ebook",
        "azw3" => "application/vnd.amazon.ebook",
        "txt" | "md" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn safe_download_filename(title: &str, ext: &str) -> String {
    let slug: String = title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('_')
        .chars()
        .take(64)
        .collect();
    let stem = if slug.is_empty() { "book" } else { &slug };
    let clean_ext: String = ext
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    let clean_ext = if clean_ext.is_empty() { "bin" } else { &clean_ext };
    format!("{stem}.{clean_ext}")
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn generate_6_digit_pin() -> Result<String, ReaderCoreError> {
    let mut buf = [0u8; 4];
    getrandom::fill(&mut buf)
        .map_err(|e| ReaderCoreError::WifiSync(format!("CSPRNG failed: {e}")))?;
    let num = u32::from_le_bytes(buf) % 1_000_000;
    Ok(format!("{num:06}"))
}

/// Best-effort non-sending UDP route probe to discover the local LAN IPv4 address for Wi-Fi sync.
fn detect_lan_ipv4() -> Ipv4Addr {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("192.0.2.1:80").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                if let IpAddr::V4(v4) = addr.ip() {
                    if !v4.is_unspecified() {
                        return v4;
                    }
                }
            }
        }
    }
    Ipv4Addr::LOCALHOST
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use libtorrent_bridge::{loopback_session_config, LibtorrentSession};
    use tempfile::tempdir;

    use super::*;
    use crate::epub::build_minimal_epub_bytes;
    use crate::seeder::RollingCacheManager;

    fn http_get(addr: &str, path: &str) -> (u16, Vec<u8>) {
        let mut s = TcpStream::connect(addr).unwrap();
        let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        s.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .unwrap();
        let head = String::from_utf8_lossy(&raw[..split]);
        let status = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse::<u16>()
            .unwrap();
        (status, raw[split + 4..].to_vec())
    }

    #[test]
    fn koreader_opds_wifi_sync_enforces_pin_serves_valid_feed_and_streams_epub() {
        let tmp = tempdir().unwrap();
        let session = LibtorrentSession::new(&loopback_session_config()).unwrap();
        let mut cache = RollingCacheManager::open(tmp.path(), 50_000_000, false).unwrap();

        let epub_bytes = build_minimal_epub_bytes(
            "On the Origin of Species",
            "Charles Darwin",
            &[("Chapter 1", "<p>Variation under domestication.</p>")],
        );
        let (entry, _) = cache
            .store_and_promote(
                &epub_bytes,
                None,
                "On the Origin of Species".into(),
                Some("Charles Darwin".into()),
                "epub".into(),
                Some("en".into()),
                Some(1859),
                "hot-v2".into(),
                vec![],
                &session,
            )
            .unwrap();

        let server = WifiSyncServer::start("127.0.0.1", 0, true, vec![entry.clone()]).unwrap();
        let st = server.status();
        assert!(st.running);
        let pin = st.pin.clone().expect("6-digit PIN should be generated");
        assert_eq!(pin.len(), 6);

        // 1. Missing PIN MUST return 401 Unauthorized
        let (code_unauth, _) = http_get(&st.bind_addr, "/opds");
        assert_eq!(code_unauth, 401);

        // 2. Valid PIN serves standard OPDS 1.2 Atom XML feed with acquisition link
        let (code_opds, opds_body) = http_get(&st.bind_addr, &format!("/opds?pin={pin}"));
        assert_eq!(code_opds, 200);
        let opds_str = String::from_utf8(opds_body).unwrap();
        assert!(opds_str.contains("http://opds-spec.org/acquisition"));
        assert!(opds_str.contains("On the Origin of Species"));
        assert!(opds_str.contains("application/epub+zip"));

        // 3. Direct book download returns exact byte-for-byte EPUB payload
        let dl_path = format!(
            "/books/{}/On_the_Origin_of_Species.epub?pin={pin}",
            entry.file_sha256
        );
        let (code_book, downloaded) = http_get(&st.bind_addr, &dl_path);
        assert_eq!(code_book, 200);
        assert_eq!(downloaded, epub_bytes);

        // 4. E-Ink HTML portal works with zero JS
        let (code_html, html_body) = http_get(&st.bind_addr, &format!("/?pin={pin}"));
        assert_eq!(code_html, 200);
        assert!(String::from_utf8(html_body)
            .unwrap()
            .contains("On the Origin of Species"));

        server.stop();
    }
}
