import { describe, expect, it } from 'vitest';
import {
  LOCALE_CATALOGS,
  SUPPORTED_UI_LOCALES,
  formatCatalogLanguage,
  getLocaleDirection,
  normalizeCatalogLanguageCode,
  resolveUiLocale,
  shortCatalogLanguageName,
  translate,
  type MessageKey,
} from './index';

function extractPlaceholders(str: string): string[] {
  const matches = str.match(/\{[a-zA-Z0-9_]+\}/g) ?? [];
  return [...new Set(matches)].sort();
}

describe('i18n locale bundles & RTL support', () => {
  const canonicalKeys = Object.keys(LOCALE_CATALOGS.en) as MessageKey[];

  it('provides complete, non-empty translations with identical placeholders across all 9 locales', () => {
    expect(SUPPORTED_UI_LOCALES.length).toBe(9);
    for (const meta of SUPPORTED_UI_LOCALES) {
      const bundle = LOCALE_CATALOGS[meta.code];
      expect(bundle).toBeDefined();
      for (const key of canonicalKeys) {
        const value = bundle[key];
        expect(typeof value, `${meta.code}.${key} missing`).toBe('string');
        expect(value.trim().length, `${meta.code}.${key} empty`).toBeGreaterThan(0);

        const enVars = extractPlaceholders(LOCALE_CATALOGS.en[key]);
        const locVars = extractPlaceholders(value);
        expect(locVars, `placeholder mismatch in ${meta.code}.${key}`).toEqual(enVars);
      }
    }
  });

  it('resolves auto, regional BCP-47 tags, and fallback locales cleanly', () => {
    expect(resolveUiLocale('auto', ['es-MX', 'en-US'])).toBe('es');
    expect(resolveUiLocale('auto', ['zh-Hans-CN'])).toBe('zh');
    expect(resolveUiLocale('auto', ['ar-EG'])).toBe('ar');
    expect(resolveUiLocale('auto', ['pt_BR'])).toBe('pt');
    expect(resolveUiLocale('auto', ['xx-YY'])).toBe('en');
    expect(resolveUiLocale('ja', ['en-US'])).toBe('ja');
    expect(resolveUiLocale('fr-CA', ['en-US'])).toBe('fr');
  });

  it('assigns RTL direction for Arabic and LTR for other built-in locales', () => {
    expect(getLocaleDirection('ar')).toBe('rtl');
    for (const meta of SUPPORTED_UI_LOCALES.filter((l) => l.code !== 'ar')) {
      expect(getLocaleDirection(meta.code)).toBe('ltr');
    }
  });

  it('interpolates parameters accurately across locales', () => {
    expect(translate('en', 'nav.library', { count: 12 })).toBe('Library (12)');
    expect(translate('zh', 'nav.library', { count: 12 })).toBe('书库 (12)');
    expect(translate('ar', 'nav.library', { count: 12 })).toBe('المكتبة (12)');
    expect(translate('ru', 'nav.library', { count: 12 })).toBe('Библиотека (12)');
  });

  it('formats ISO 639-1 and ISO 639-2 catalog book language codes in native scripts', () => {
    expect(normalizeCatalogLanguageCode('zh-Hans')).toBe('zh');
    expect(normalizeCatalogLanguageCode('spa')).toBe('es');
    expect(normalizeCatalogLanguageCode('fre')).toBe('fr');
    expect(formatCatalogLanguage('es')).toBe('Español (ES)');
    expect(formatCatalogLanguage('zh-Hans')).toBe('中文 (ZH)');
    expect(formatCatalogLanguage('ar')).toBe('العربية (AR)');
    expect(shortCatalogLanguageName('ru')).toBe('Русский');
    expect(shortCatalogLanguageName('ja')).toBe('日本語');
  });
});
