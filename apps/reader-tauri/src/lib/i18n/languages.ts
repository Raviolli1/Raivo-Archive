/**
 * Native display names and formatting helpers for ISO 639-1 / 639-2 / BCP-47
 * catalog book languages surfaced by dynamic language facets.
 */

const NATIVE_LANGUAGE_NAMES: Record<string, string> = {
  en: 'English',
  es: 'Español',
  zh: '中文',
  fr: 'Français',
  de: 'Deutsch',
  ru: 'Русский',
  pt: 'Português',
  ar: 'العربية',
  ja: '日本語',
  ko: '한국어',
  it: 'Italiano',
  nl: 'Nederlands',
  pl: 'Polski',
  uk: 'Українська',
  tr: 'Türkçe',
  hi: 'हिन्दी',
  vi: 'Tiếng Việt',
  sv: 'Svenska',
  cs: 'Čeština',
  el: 'Ελληνικά',
  he: 'עברית',
  fa: 'فارسی',
  id: 'Bahasa Indonesia',
  la: 'Latina',
  lv: 'Latviešu',
  lt: 'Lietuvių',
  et: 'Eesti',
  fi: 'Suomi',
  da: 'Dansk',
  no: 'Norsk',
  ro: 'Română',
  hu: 'Magyar',
  bg: 'Български',
  sr: 'Српски',
  hr: 'Hrvatski',
  sk: 'Slovenčina',
  sl: 'Slovenščina',
  ca: 'Català',
  eu: 'Euskara',
  gl: 'Galego',
  th: 'ไทย',
  bn: 'বাংলা',
  ur: 'اردو',
  ta: 'தமிழ்',
  te: 'తెలుగు',
  ml: 'മലയാളം',
  mr: 'मराठी',
  gu: 'ગુજરાતી',
  pa: 'ਪੰਜਾਬੀ',
  sw: 'Kiswahili',
  ms: 'Bahasa Melayu',
  tl: 'Tagalog',
  is: 'Íslenska',
  ga: 'Gaeilge',
  cy: 'Cymraeg',
  ka: 'ქართული',
  hy: 'Հայերեն',
  az: 'Azərbaycan',
  kk: 'Қазақша',
  eo: 'Esperanto',
};

const ISO639_2_TO_1: Record<string, string> = {
  eng: 'en',
  spa: 'es',
  zho: 'zh',
  chi: 'zh',
  fra: 'fr',
  fre: 'fr',
  deu: 'de',
  ger: 'de',
  rus: 'ru',
  por: 'pt',
  ara: 'ar',
  jpn: 'ja',
  kor: 'ko',
  ita: 'it',
  nld: 'nl',
  dut: 'nl',
  pol: 'pl',
  ukr: 'uk',
  tur: 'tr',
  hin: 'hi',
  vie: 'vi',
  swe: 'sv',
  ces: 'cs',
  cze: 'cs',
  ell: 'el',
  gre: 'el',
  heb: 'he',
  fas: 'fa',
  per: 'fa',
  ind: 'id',
  lat: 'la',
  lav: 'lv',
  lit: 'lt',
  est: 'et',
  fin: 'fi',
  dan: 'da',
  nor: 'no',
  ron: 'ro',
  rum: 'ro',
  hun: 'hu',
  bul: 'bg',
  srp: 'sr',
  hrv: 'hr',
  slk: 'sk',
  slo: 'sk',
  cat: 'ca',
  tha: 'th',
  ben: 'bn',
  urd: 'ur',
  epo: 'eo',
};

/** Normalizes raw catalog language codes (e.g. `zh-Hans`, `spa`, `FR`) to short lowercase ISO codes. */
export function normalizeCatalogLanguageCode(raw: string): string {
  const lc = raw.trim().toLowerCase().replace(/_/g, '-');
  if (!lc) return '';
  const primary = lc.split('-')[0] ?? lc;
  return ISO639_2_TO_1[primary] ?? primary;
}

/**
 * Formats a catalog book language code in its native script + uppercase ISO tag
 * (falling back to `Intl.DisplayNames` when available for rare ISO codes).
 */
export function formatCatalogLanguage(code: string, uiLocale = 'en'): string {
  const norm = normalizeCatalogLanguageCode(code);
  if (!norm) return code;
  const native = NATIVE_LANGUAGE_NAMES[norm];
  if (native) {
    return `${native} (${norm.toUpperCase()})`;
  }
  try {
    if (typeof Intl !== 'undefined' && 'DisplayNames' in Intl) {
      const dn = new Intl.DisplayNames([uiLocale, 'en'], { type: 'language' });
      const resolved = dn.of(norm);
      if (resolved && resolved.toLowerCase() !== norm) {
        return `${resolved} (${norm.toUpperCase()})`;
      }
    }
  } catch {
    // Ignore Intl errors for non-standard tags
  }
  return norm.toUpperCase();
}

/** Short native-only label suitable for compact dynamic facet pills (e.g. `Español`, `中文`). */
export function shortCatalogLanguageName(code: string, uiLocale = 'en'): string {
  const norm = normalizeCatalogLanguageCode(code);
  if (!norm) return code;
  if (NATIVE_LANGUAGE_NAMES[norm]) return NATIVE_LANGUAGE_NAMES[norm];
  try {
    if (typeof Intl !== 'undefined' && 'DisplayNames' in Intl) {
      const dn = new Intl.DisplayNames([uiLocale, 'en'], { type: 'language' });
      const resolved = dn.of(norm);
      if (resolved) return resolved;
    }
  } catch {
    // Ignore
  }
  return norm.toUpperCase();
}

/** Formats integer facet counts using the active UI locale's digit grouping rules. */
export function formatCount(count: number, uiLocale = 'en'): string {
  try {
    return new Intl.NumberFormat(uiLocale).format(count);
  } catch {
    return String(count);
  }
}
