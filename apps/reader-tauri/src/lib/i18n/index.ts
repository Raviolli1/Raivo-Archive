import { ar } from './locales/ar';
import { de } from './locales/de';
import { en, type MessageKey, type Messages } from './locales/en';
import { es } from './locales/es';
import { fr } from './locales/fr';
import { ja } from './locales/ja';
import { pt } from './locales/pt';
import { ru } from './locales/ru';
import { zh } from './locales/zh';

export type { MessageKey, Messages } from './locales/en';
export {
  formatCatalogLanguage,
  formatCount,
  normalizeCatalogLanguageCode,
  shortCatalogLanguageName,
} from './languages';

export type UiLocaleCode = 'en' | 'es' | 'zh' | 'fr' | 'de' | 'ru' | 'pt' | 'ar' | 'ja';
export type UiLocalePreference = 'auto' | UiLocaleCode;
export type TextDirection = 'ltr' | 'rtl';

export interface UiLocaleMeta {
  code: UiLocaleCode;
  nativeName: string;
  englishName: string;
  dir: TextDirection;
}

export const SUPPORTED_UI_LOCALES: readonly UiLocaleMeta[] = [
  { code: 'en', nativeName: 'English', englishName: 'English', dir: 'ltr' },
  { code: 'es', nativeName: 'Español', englishName: 'Spanish', dir: 'ltr' },
  { code: 'zh', nativeName: '简体中文', englishName: 'Chinese (Simplified)', dir: 'ltr' },
  { code: 'fr', nativeName: 'Français', englishName: 'French', dir: 'ltr' },
  { code: 'de', nativeName: 'Deutsch', englishName: 'German', dir: 'ltr' },
  { code: 'ru', nativeName: 'Русский', englishName: 'Russian', dir: 'ltr' },
  { code: 'pt', nativeName: 'Português', englishName: 'Portuguese', dir: 'ltr' },
  { code: 'ar', nativeName: 'العربية', englishName: 'Arabic', dir: 'rtl' },
  { code: 'ja', nativeName: '日本語', englishName: 'Japanese', dir: 'ltr' },
] as const;

export const LOCALE_CATALOGS: Record<UiLocaleCode, Messages> = {
  en,
  es,
  zh,
  fr,
  de,
  ru,
  pt,
  ar,
  ja,
};

const SUPPORTED_SET = new Set<string>(SUPPORTED_UI_LOCALES.map((l) => l.code));

export function isSupportedUiLocale(code: string): code is UiLocaleCode {
  return SUPPORTED_SET.has(code);
}

/** Maps any BCP-47 tag (e.g. `es-MX`, `zh-Hans-CN`, `pt_BR`, `ar-EG`) to a supported locale. */
export function matchSupportedLocale(raw: string | null | undefined): UiLocaleCode | null {
  if (!raw) return null;
  const cleaned = raw.trim().toLowerCase().replace(/_/g, '-');
  if (!cleaned || cleaned === 'auto') return null;
  if (isSupportedUiLocale(cleaned)) return cleaned;
  const primary = cleaned.split('-')[0] ?? '';
  if (isSupportedUiLocale(primary)) return primary;
  return null;
}

/** Detects the best matching built-in UI locale from browser/OS `navigator.languages`. */
export function detectSystemUiLocale(browserLanguages?: readonly string[]): UiLocaleCode {
  const langs: readonly string[] =
    browserLanguages ??
    (typeof navigator !== 'undefined'
      ? navigator.languages && navigator.languages.length > 0
        ? navigator.languages
        : navigator.language
          ? [navigator.language]
          : []
      : []);

  for (const tag of langs) {
    const matched = matchSupportedLocale(tag);
    if (matched) return matched;
  }
  return 'en';
}

/** Resolves a persisted preference (`"auto"` or explicit locale tag) to an active [`UiLocaleCode`]. */
export function resolveUiLocale(
  preference: string | null | undefined,
  browserLanguages?: readonly string[]
): UiLocaleCode {
  const cleaned = (preference ?? 'auto').trim().toLowerCase();
  if (!cleaned || cleaned === 'auto') {
    return detectSystemUiLocale(browserLanguages);
  }
  return matchSupportedLocale(cleaned) ?? detectSystemUiLocale(browserLanguages);
}

export function getLocaleMeta(code: UiLocaleCode): UiLocaleMeta {
  return SUPPORTED_UI_LOCALES.find((l) => l.code === code) ?? SUPPORTED_UI_LOCALES[0];
}

export function getLocaleDirection(code: UiLocaleCode): TextDirection {
  return getLocaleMeta(code).dir;
}

/** Translates `key` in `locale` with `{placeholder}` interpolation and safe fallback to English. */
export function translate(
  locale: UiLocaleCode,
  key: MessageKey,
  params?: Record<string, string | number>
): string {
  const table = LOCALE_CATALOGS[locale] ?? en;
  let template = table[key] ?? en[key] ?? key;
  if (params) {
    for (const [k, v] of Object.entries(params)) {
      template = template.replaceAll(`{${k}}`, String(v));
    }
  }
  return template;
}

export type Translator = (key: MessageKey, params?: Record<string, string | number>) => string;

export function createTranslator(locale: UiLocaleCode): Translator {
  return (key, params) => translate(locale, key, params);
}

/** Syncs `<html lang="..." dir="...">` so RTL languages (Arabic) mirror layout automatically. */
export function applyDocumentLocale(locale: UiLocaleCode): void {
  if (typeof document === 'undefined') return;
  const dir = getLocaleDirection(locale);
  document.documentElement.lang = locale;
  document.documentElement.dir = dir;
}
