//! Multilingual Unicode bibliographic analyzer (`multilingual_v1`) and ISO language
//! code normalization shared across Tantivy P2P shards, index compilation, and
//! offline SQLite FTS5 search.
//!
//! Design goals:
//! - Zero heavyweight external dictionary blobs (lean native binaries & compact 128 KiB shards).
//! - Script-aware segmentation:
//!   - **Latin / European**: full Unicode case folding + combining diacritic stripping +
//!     Tantivy `AsciiFoldingFilter` (`García Márquez` ↔ `garcia marquez`, `Über` ↔ `uber`,
//!     `Lāčplēsis` ↔ `lacplesis`, `œuvre` ↔ `oeuvre`, `Große` ↔ `grosse`).
//!   - **CJK (Chinese, Japanese, Korean)**: script-boundary detection + overlapping bigrams
//!     for runs of length >= 2 with single-character unigram fallback (`量子力学入門` →
//!     `量子`, `子力`, `力学`, `学入`, `入門`; mixed `Python量子力学` cleanly splits scripts).
//!   - **Cyrillic**: full case folding + Russian `ё` → `е` normalization.
//!   - **Arabic & Hebrew**: strips vocalization/diacritics (harakat/niqqud) and tatweel,
//!     and folds Arabic Alef (`أ/إ/آ/ٱ` → `ا`), Alef Maqsura (`ى` → `ي`), Taa Marbuta
//!     (`ة` → `ه`), and Persian Yeh/Kaf (`ی` → `ي`, `ک` → `ك`).
//!   - **Greek**: full case folding + final sigma (`ς` → `σ`) + monotonic accent stripping.
//!   - **Fullwidth ASCII**: `Ａ-Ｚ`, `０-９` folded to halfwidth ASCII.

use tantivy::tokenizer::{
    AsciiFoldingFilter, RemoveLongFilter, TextAnalyzer, Token, TokenStream, Tokenizer,
};
use tantivy::Index;

/// Canonical Tantivy tokenizer name registered on every `v0.8+` catalog shard.
pub const MULTILINGUAL_TOKENIZER_NAME: &str = "multilingual_v1";

/// Maximum UTF-8 byte length for an indexed token.
const MAX_TOKEN_BYTES: usize = 64;

/// Registers the [`MULTILINGUAL_TOKENIZER_NAME`] analyzer on `index`.
///
/// Safe to call on both newly created shards and legacy `v0.7` shards (which continue
/// resolving Tantivy's built-in `"en_stem"` tokenizer transparently).
pub fn register_multilingual_tokenizer(index: &Index) {
    index
        .tokenizers()
        .register(MULTILINGUAL_TOKENIZER_NAME, build_multilingual_analyzer());
}

/// Constructs a standalone [`TextAnalyzer`] implementing the `multilingual_v1` pipeline.
pub fn build_multilingual_analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(MultilingualTokenizer)
        .filter(AsciiFoldingFilter)
        .filter(RemoveLongFilter::limit(MAX_TOKEN_BYTES))
        .build()
}

/// Tokenizes arbitrary UTF-8 bibliographic text using the exact `multilingual_v1` pipeline.
///
/// Shared by offline SQLite FTS5 indexing/querying and query-time fuzzy expansion so
/// Tantivy and SQLite FTS5 maintain 100% multilingual search parity.
pub fn tokenize_multilingual(text: &str) -> Vec<String> {
    let mut analyzer = build_multilingual_analyzer();
    let mut stream = analyzer.token_stream(text);
    let mut out = Vec::new();
    while stream.advance() {
        let tok = stream.token().text.as_str();
        if !tok.is_empty() {
            out.push(tok.to_owned());
        }
    }
    out
}

/// Script-aware Unicode tokenizer emitting normalized word tokens and CJK bigrams.
#[derive(Clone, Default)]
pub struct MultilingualTokenizer;

impl Tokenizer for MultilingualTokenizer {
    type TokenStream<'a> = MultilingualTokenStream;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        MultilingualTokenStream {
            tokens: segment_multilingual_tokens(text),
            cursor: 0,
            current: Token::default(),
        }
    }
}

/// Token stream backing [`MultilingualTokenizer`].
pub struct MultilingualTokenStream {
    tokens: Vec<Token>,
    cursor: usize,
    current: Token,
}

impl TokenStream for MultilingualTokenStream {
    fn advance(&mut self) -> bool {
        if self.cursor >= self.tokens.len() {
            return false;
        }
        self.current = self.tokens[self.cursor].clone();
        self.cursor += 1;
        true
    }

    fn token(&self) -> &Token {
        &self.current
    }

    fn token_mut(&mut self) -> &mut Token {
        &mut self.current
    }
}

fn segment_multilingual_tokens(text: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut position = 0usize;

    // Pending non-CJK alphanumeric word run.
    let mut word_buf = String::new();
    let mut word_from = 0usize;
    let mut word_to = 0usize;

    // Pending CJK character run: (char, offset_from, offset_to).
    let mut cjk_run: Vec<(char, usize, usize)> = Vec::new();

    let flush_word = |buf: &mut String, from: usize, to: usize, pos: &mut usize, out: &mut Vec<Token>| {
        if !buf.is_empty() {
            out.push(Token {
                offset_from: from,
                offset_to: to,
                position: *pos,
                text: std::mem::take(buf),
                position_length: 1,
            });
            *pos += 1;
        }
    };

    let flush_cjk = |run: &mut Vec<(char, usize, usize)>, pos: &mut usize, out: &mut Vec<Token>| {
        if run.is_empty() {
            return;
        }
        if run.len() == 1 {
            let (ch, from, to) = run[0];
            out.push(Token {
                offset_from: from,
                offset_to: to,
                position: *pos,
                text: ch.to_string(),
                position_length: 1,
            });
            *pos += 1;
        } else {
            for pair in run.windows(2) {
                let mut bigram = String::with_capacity(8);
                bigram.push(pair[0].0);
                bigram.push(pair[1].0);
                out.push(Token {
                    offset_from: pair[0].1,
                    offset_to: pair[1].2,
                    position: *pos,
                    text: bigram,
                    position_length: 1,
                });
                *pos += 1;
            }
        }
        run.clear();
    };

    for (byte_idx, raw_ch) in text.char_indices() {
        let ch_end = byte_idx + raw_ch.len_utf8();

        // Strip combining marks (NFD Latin accents, Arabic harakat, Hebrew niqqud) and tatweel
        // without breaking the active word run.
        if is_ignorable_combining_mark(raw_ch) {
            if !word_buf.is_empty() {
                word_to = ch_end;
            }
            continue;
        }

        let ch = fold_fullwidth_ascii(raw_ch);

        if is_cjk_char(ch) {
            flush_word(&mut word_buf, word_from, word_to, &mut position, &mut out);
            cjk_run.push((ch, byte_idx, ch_end));
            continue;
        }

        if ch.is_alphanumeric() {
            flush_cjk(&mut cjk_run, &mut position, &mut out);
            if word_buf.is_empty() {
                word_from = byte_idx;
            }
            word_to = ch_end;
            push_normalized_non_cjk_char(ch, &mut word_buf);
            continue;
        }

        // Delimiter / whitespace / punctuation flushes whichever run was active.
        flush_word(&mut word_buf, word_from, word_to, &mut position, &mut out);
        flush_cjk(&mut cjk_run, &mut position, &mut out);
    }

    flush_word(&mut word_buf, word_from, word_to, &mut position, &mut out);
    flush_cjk(&mut cjk_run, &mut position, &mut out);

    out
}

/// Returns true for CJK Unified Ideographs, Hiragana, Katakana, and Hangul runs.
pub fn is_cjk_char(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x3400..=0x4DBF      // CJK Unified Ideographs Extension A
        | 0x4E00..=0x9FFF    // CJK Unified Ideographs
        | 0xF900..=0xFAFF    // CJK Compatibility Ideographs
        | 0x20000..=0x2FA1F  // CJK Extensions B–G & Compatibility Supplement
        | 0x3040..=0x309F    // Hiragana
        | 0x30A0..=0x30FF    // Katakana
        | 0x31F0..=0x31FF    // Katakana Phonetic Extensions
        | 0xAC00..=0xD7AF    // Hangul Syllables
        | 0x1100..=0x11FF    // Hangul Jamo
    )
}

/// Returns true if `text` contains any CJK (Han, Kana, or Hangul) characters.
pub fn contains_cjk(text: &str) -> bool {
    text.chars().any(is_cjk_char)
}

fn is_ignorable_combining_mark(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x0300..=0x036F      // Combining Diacritical Marks (NFD Latin/Greek/Cyrillic)
        | 0x1AB0..=0x1AFF    // Combining Diacritical Marks Extended
        | 0x1DC0..=0x1DFF    // Combining Diacritical Marks Supplement
        | 0xFE20..=0xFE2F    // Combining Half Marks
        | 0x0591..=0x05C7    // Hebrew cantillation & niqqud vowel marks
        | 0x0640             // Arabic tatweel (kashida)
        | 0x064B..=0x065F    // Arabic harakat / tashkeel
        | 0x0670             // Arabic superscript alef
        | 0x06D6..=0x06ED    // Arabic Koranic annotation marks
    )
}

fn fold_fullwidth_ascii(ch: char) -> char {
    let cp = ch as u32;
    if (0xFF01..=0xFF5E).contains(&cp) {
        char::from_u32(cp - 0xFEE0).unwrap_or(ch)
    } else if cp == 0x3000 {
        ' '
    } else {
        ch
    }
}

fn push_normalized_non_cjk_char(ch: char, out: &mut String) {
    // Handle characters whose standard lowercase does not fold orthographic equivalents.
    match ch {
        'ß' | 'ẞ' => {
            out.push_str("ss");
            return;
        }
        'Ё' | 'ё' => {
            out.push('е');
            return;
        }
        // Arabic Alef / Yeh / Taa-Marbuta / Persian variants
        'أ' | 'إ' | 'آ' | 'ٱ' => {
            out.push('ا');
            return;
        }
        'ى' | 'ئ' | 'ی' => {
            out.push('ي');
            return;
        }
        'ة' => {
            out.push('ه');
            return;
        }
        'ؤ' => {
            out.push('و');
            return;
        }
        'ک' => {
            out.push('ك');
            return;
        }
        _ => {}
    }

    for lc in ch.to_lowercase() {
        let folded = match lc {
            // Greek final sigma and monotonic accents
            'ς' => 'σ',
            'ά' | 'ἀ' | 'ἁ' | 'ὰ' | 'ᾶ' => 'α',
            'έ' | 'ἐ' | 'ἑ' | 'ὲ' => 'ε',
            'ή' | 'ἠ' | 'ἡ' | 'ὴ' | 'ῆ' => 'η',
            'ί' | 'ϊ' | 'ΐ' | 'ἰ' | 'ἱ' | 'ὶ' | 'ῖ' => 'ι',
            'ό' | 'ὀ' | 'ὁ' | 'ὸ' => 'ο',
            'ύ' | 'ϋ' | 'ΰ' | 'ὐ' | 'ὑ' | 'ὺ' | 'ῦ' => 'υ',
            'ώ' | 'ὠ' | 'ὡ' | 'ὼ' | 'ῶ' => 'ω',
            other => other,
        };
        out.push(folded);
    }
}

/// Normalizes common ISO 639-1 / ISO 639-2 / BCP-47 language tags to canonical lowercase
/// ISO 639-1 codes where available (e.g. `"eng"` / `"en-US"` → `"en"`, `"zho"` / `"zh-Hans"` → `"zh"`).
pub fn normalize_language_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed == "und" || trimmed == "unknown" || trimmed == "mul" {
        return None;
    }

    let primary = trimmed
        .split(['-', '_', ' ', '/'])
        .next()
        .unwrap_or(trimmed.as_str());

    let canonical = match primary {
        "en" | "eng" | "english" => "en",
        "es" | "spa" | "spanish" | "espanol" | "español" => "es",
        "fr" | "fra" | "fre" | "french" | "francais" | "français" => "fr",
        "de" | "deu" | "ger" | "german" | "deutsch" => "de",
        "zh" | "zho" | "chi" | "chinese" => "zh",
        "ja" | "jpn" | "japanese" => "ja",
        "ko" | "kor" | "korean" => "ko",
        "ru" | "rus" | "russian" => "ru",
        "ar" | "ara" | "arabic" => "ar",
        "pt" | "por" | "portuguese" => "pt",
        "it" | "ita" | "italian" => "it",
        "nl" | "nld" | "dut" | "dutch" => "nl",
        "pl" | "pol" | "polish" => "pl",
        "uk" | "ukr" | "ukrainian" => "uk",
        "tr" | "tur" | "turkish" => "tr",
        "hi" | "hin" | "hindi" => "hi",
        "vi" | "vie" | "vietnamese" => "vi",
        "sv" | "swe" | "swedish" => "sv",
        "cs" | "ces" | "cze" | "czech" => "cs",
        "el" | "ell" | "gre" | "greek" => "el",
        "he" | "heb" | "iw" | "hebrew" => "he",
        "fa" | "fas" | "per" | "persian" | "farsi" => "fa",
        "id" | "ind" | "indonesian" => "id",
        "la" | "lat" | "latin" => "la",
        "lv" | "lav" | "latvian" => "lv",
        "lt" | "lit" | "lithuanian" => "lt",
        "et" | "est" | "estonian" => "et",
        "fi" | "fin" | "finnish" => "fi",
        "da" | "dan" | "danish" => "da",
        "no" | "nor" | "nob" | "nno" | "nb" | "nn" | "norwegian" => "no",
        "ro" | "ron" | "rum" | "romanian" => "ro",
        "hu" | "hun" | "hungarian" => "hu",
        "bg" | "bul" | "bulgarian" => "bg",
        "sr" | "srp" | "serbian" => "sr",
        "hr" | "hrv" | "croatian" => "hr",
        "sk" | "slk" | "slo" | "slovak" => "sk",
        "ca" | "cat" | "catalan" => "ca",
        "th" | "tha" | "thai" => "th",
        "bn" | "ben" | "bengali" => "bn",
        "ur" | "urd" | "urdu" => "ur",
        "eo" | "epo" | "esperanto" => "eo",
        other => other,
    };

    if canonical.is_empty() {
        None
    } else {
        Some(canonical.to_owned())
    }
}

/// Expands a requested language filter code to known ISO 639-1 / 639-2 / regional tag
/// synonyms so filters match both freshly normalized shards and legacy shards storing
/// 3-letter codes (e.g. `"eng"`, `"zho"`, `"chi"`).
pub fn language_code_variants(raw: &str) -> Vec<String> {
    let raw_lc = raw.trim().to_ascii_lowercase();
    let Some(canon) = normalize_language_code(&raw_lc) else {
        return if raw_lc.is_empty() {
            Vec::new()
        } else {
            vec![raw_lc]
        };
    };

    let extras: &[&str] = match canon.as_str() {
        "en" => &["en", "eng", "en-us", "en-gb"],
        "es" => &["es", "spa", "es-es", "es-mx", "es-419"],
        "fr" => &["fr", "fra", "fre", "fr-fr", "fr-ca"],
        "de" => &["de", "deu", "ger", "de-de", "de-at", "de-ch"],
        "zh" => &["zh", "zho", "chi", "zh-cn", "zh-tw", "zh-hans", "zh-hant"],
        "ja" => &["ja", "jpn", "ja-jp"],
        "ko" => &["ko", "kor", "ko-kr"],
        "ru" => &["ru", "rus", "ru-ru"],
        "ar" => &["ar", "ara", "ar-sa", "ar-eg"],
        "pt" => &["pt", "por", "pt-br", "pt-pt"],
        "it" => &["it", "ita", "it-it"],
        "nl" => &["nl", "nld", "dut"],
        "pl" => &["pl", "pol"],
        "uk" => &["uk", "ukr"],
        "tr" => &["tr", "tur"],
        "hi" => &["hi", "hin"],
        "vi" => &["vi", "vie"],
        "sv" => &["sv", "swe"],
        "cs" => &["cs", "ces", "cze"],
        "el" => &["el", "ell", "gre"],
        "he" => &["he", "heb", "iw"],
        "fa" => &["fa", "fas", "per"],
        "id" => &["id", "ind"],
        "la" => &["la", "lat"],
        "lv" => &["lv", "lav"],
        "lt" => &["lt", "lit"],
        "et" => &["et", "est"],
        "fi" => &["fi", "fin"],
        "da" => &["da", "dan"],
        "no" => &["no", "nor", "nb", "nn", "nob", "nno"],
        "ro" => &["ro", "ron", "rum"],
        "hu" => &["hu", "hun"],
        "bg" => &["bg", "bul"],
        "sr" => &["sr", "srp"],
        "hr" => &["hr", "hrv"],
        "sk" => &["sk", "slk", "slo"],
        "ca" => &["ca", "cat"],
        "th" => &["th", "tha"],
        "bn" => &["bn", "ben"],
        "ur" => &["ur", "urd"],
        "eo" => &["eo", "epo"],
        _ => &[],
    };

    let mut out = Vec::with_capacity(extras.len().max(2));
    if !extras.is_empty() {
        for v in extras {
            out.push((*v).to_owned());
        }
    } else {
        out.push(canon);
    }
    if !raw_lc.is_empty() && !out.iter().any(|v| v == &raw_lc) {
        out.push(raw_lc);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_latin_diacritics_and_ligatures_including_nfd() {
        assert_eq!(
            tokenize_multilingual("Cien años de soledad — Gabriel García Márquez"),
            vec!["cien", "anos", "de", "soledad", "gabriel", "garcia", "marquez"]
        );
        // NFD decomposed "e\u{0301}" must fold identically to NFC "é"
        assert_eq!(
            tokenize_multilingual("Les Mise\u{0301}rables & Œuvre"),
            vec!["les", "miserables", "oeuvre"]
        );
        assert_eq!(
            tokenize_multilingual("Über die Große Lāčplēsis Łódź"),
            vec!["uber", "die", "grosse", "lacplesis", "lodz"]
        );
    }

    #[test]
    fn segments_cjk_bigrams_and_mixed_scripts_cleanly() {
        assert_eq!(
            tokenize_multilingual("量子力学入門"),
            vec!["量子", "子力", "力学", "学入", "入門"]
        );
        assert_eq!(
            tokenize_multilingual("Python量子力学 1Q84 村上春樹"),
            vec!["python", "量子", "子力", "力学", "1q84", "村上", "上春", "春樹"]
        );
        // Single isolated CJK character emits unigram
        assert_eq!(tokenize_multilingual("道"), vec!["道"]);
        // Korean Hangul compound word emits bigrams
        assert_eq!(
            tokenize_multilingual("양자역학 입문"),
            vec!["양자", "자역", "역학", "입문"]
        );
    }

    #[test]
    fn normalizes_arabic_cyrillic_greek_and_fullwidth_ascii() {
        // Arabic vocalized vs unvocalized + Alef variants
        assert_eq!(
            tokenize_multilingual("القُرْآنُ وَأَحْمَدُ المَدِينَةُ"),
            tokenize_multilingual("القران واحمد المدينه")
        );
        // Russian ё -> е
        assert_eq!(
            tokenize_multilingual("Ёжик в тумане Фёдор Достоевский"),
            vec!["ежик", "в", "тумане", "федор", "достоевский"]
        );
        // Greek accents + final sigma
        assert_eq!(
            tokenize_multilingual("Φιλοσοφία και λόγος"),
            vec!["φιλοσοφια", "και", "λογοσ"]
        );
        // Fullwidth Latin & digits
        assert_eq!(
            tokenize_multilingual("Ｐｙｔｈｏｎ３入門"),
            vec!["python3", "入門"]
        );
    }

    #[test]
    fn normalizes_iso_language_codes_and_variants() {
        assert_eq!(normalize_language_code("eng").as_deref(), Some("en"));
        assert_eq!(normalize_language_code("en-US").as_deref(), Some("en"));
        assert_eq!(normalize_language_code("zh-Hans").as_deref(), Some("zh"));
        assert_eq!(normalize_language_code("zho").as_deref(), Some("zh"));
        assert_eq!(normalize_language_code("fre").as_deref(), Some("fr"));
        assert_eq!(normalize_language_code("und"), None);
        let zh = language_code_variants("zh");
        assert!(zh.contains(&"zh".to_string()));
        assert!(zh.contains(&"zho".to_string()));
        assert!(zh.contains(&"zh-cn".to_string()));
    }
}
