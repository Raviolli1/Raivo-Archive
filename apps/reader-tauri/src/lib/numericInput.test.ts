import { describe, expect, it } from 'vitest';
import {
  formatNumericInput,
  hasNumericInput,
  parseOptionalFloat,
  parseOptionalInt,
} from './numericInput';

describe('numericInput helpers', () => {
  describe('hasNumericInput', () => {
    it('treats 0 as present and null/undefined/non-finite as absent', () => {
      expect(hasNumericInput(0)).toBe(true);
      expect(hasNumericInput(1984)).toBe(true);
      expect(hasNumericInput(-5)).toBe(true);
      expect(hasNumericInput(1.5)).toBe(true);
      expect(hasNumericInput(null)).toBe(false);
      expect(hasNumericInput(undefined)).toBe(false);
      expect(hasNumericInput(Number.NaN)).toBe(false);
      expect(hasNumericInput(Number.POSITIVE_INFINITY)).toBe(false);
      expect(hasNumericInput(Number.NEGATIVE_INFINITY)).toBe(false);
    });

    it('handles string values including whitespace', () => {
      expect(hasNumericInput('')).toBe(false);
      expect(hasNumericInput('   ')).toBe(false);
      expect(hasNumericInput('0')).toBe(true);
      expect(hasNumericInput(' 1984 ')).toBe(true);
    });
  });

  describe('formatNumericInput', () => {
    it('formats numbers including 0 without crashing', () => {
      expect(formatNumericInput(0)).toBe('0');
      expect(formatNumericInput(2026)).toBe('2026');
      expect(formatNumericInput(2.5)).toBe('2.5');
      expect(formatNumericInput(null)).toBe('');
      expect(formatNumericInput(undefined)).toBe('');
      expect(formatNumericInput(Number.NaN)).toBe('');
      expect(formatNumericInput(Number.POSITIVE_INFINITY)).toBe('');
    });

    it('trims strings', () => {
      expect(formatNumericInput('  42  ')).toBe('42');
      expect(formatNumericInput('   ')).toBe('');
    });
  });

  describe('parseOptionalInt', () => {
    it('parses numbers and strings safely, rejecting malformed trailing text', () => {
      expect(parseOptionalInt(0)).toBe(0);
      expect(parseOptionalInt(1984)).toBe(1984);
      expect(parseOptionalInt(12.9)).toBe(12);
      expect(parseOptionalInt(-12.9)).toBe(-12);
      expect(parseOptionalInt(-0.5)).toBe(0);
      expect(parseOptionalInt('0')).toBe(0);
      expect(parseOptionalInt(' 1984 ')).toBe(1984);
      expect(parseOptionalInt('2020abc')).toBeNull();
      expect(parseOptionalInt('abc')).toBeNull();
      expect(parseOptionalInt('')).toBeNull();
      expect(parseOptionalInt('   ')).toBeNull();
      expect(parseOptionalInt(null)).toBeNull();
      expect(parseOptionalInt(undefined)).toBeNull();
      expect(parseOptionalInt(Number.NaN)).toBeNull();
      expect(parseOptionalInt(Number.POSITIVE_INFINITY)).toBeNull();
    });

    it('enforces optional min/max bounds', () => {
      expect(parseOptionalInt(0, { min: 0 })).toBe(0);
      expect(parseOptionalInt(-1, { min: 0 })).toBeNull();
      expect(parseOptionalInt(2500, { min: 1, max: 10000 })).toBe(2500);
      expect(parseOptionalInt(10001, { min: 1, max: 10000 })).toBeNull();
    });
  });

  describe('parseOptionalFloat', () => {
    it('parses finite floats and strings safely', () => {
      expect(parseOptionalFloat(0)).toBe(0);
      expect(parseOptionalFloat(1.5)).toBe(1.5);
      expect(parseOptionalFloat(' 1.5 ')).toBe(1.5);
      expect(parseOptionalFloat('0')).toBe(0);
      expect(parseOptionalFloat('-0')).toBe(0);
      expect(parseOptionalFloat('1.5mb')).toBeNull();
      expect(parseOptionalFloat('')).toBeNull();
      expect(parseOptionalFloat(null)).toBeNull();
      expect(parseOptionalFloat(undefined)).toBeNull();
      expect(parseOptionalFloat(Number.NaN)).toBeNull();
      expect(parseOptionalFloat(Number.NEGATIVE_INFINITY)).toBeNull();
    });

    it('enforces optional min/max bounds', () => {
      expect(parseOptionalFloat(0, { min: 0 })).toBe(0);
      expect(parseOptionalFloat(-0.1, { min: 0 })).toBeNull();
      expect(parseOptionalFloat(5.5, { min: 0, max: 10 })).toBe(5.5);
      expect(parseOptionalFloat(10.1, { min: 0, max: 10 })).toBeNull();
    });
  });
});
