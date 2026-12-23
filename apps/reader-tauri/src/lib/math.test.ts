import { describe, expect, it } from 'vitest';
import {
  decodeHtmlEntities,
  renderEquationToHtml,
  renderMathInChapterHtml,
  stripOuterMathDelimiters,
  typstMathToLatex,
} from './math';

describe('offline KaTeX math renderer', () => {
  it('renders LaTeX inline and numbered display equations with XML entities and STEM macros', () => {
    const rawHtml =
      '<p>For <span class="rbook-math-inline" data-math-syntax="latex">x \\in \\R, x &gt; 0</span>, ' +
      'Shannon entropy satisfies:</p>' +
      '<div class="rbook-math-block" data-math-syntax="latex">' +
      '\\begin{aligned} H(X) &amp;= -\\sum_{i=1}^{n} p(x_i) \\log_2 p(x_i) \\\\ ' +
      '\\hat{\\theta} &amp;= \\argmax_{\\theta} \\E[\\log p(x \\mid \\theta)] \\end{aligned}' +
      '<span class="rbook-math-label">(2.14)</span></div>';

    const rendered = renderMathInChapterHtml(rawHtml, { copyLabel: 'Copy LaTeX' });

    expect(rendered).toContain('class="katex"');
    expect(rendered).toContain('class="katex-display"');
    expect(rendered).toContain('<math xmlns="http://www.w3.org/1998/Math/MathML"');
    expect(rendered).toContain('rbook-math-rendered');
    expect(rendered).toContain('dir="ltr"');
    expect(rendered).toContain('<span class="rbook-math-label">(2.14)</span>');
    expect(rendered).toContain('data-copy-math="true"');
    expect(rendered).toContain('title="Copy LaTeX"');
    expect(rendered).toContain('data-math-source="');
    expect(rendered).not.toContain('rbook-math-fallback');

    // Idempotent: re-running must not double-wrap or re-parse rendered nodes
    expect(renderMathInChapterHtml(rendered, { copyLabel: 'Copy LaTeX' })).toBe(rendered);
  });

  it('translates and renders Typst STEM equations offline via KaTeX', () => {
    const typstMatrix = typstMathToLatex('mat(a, b; c, d) dot.op vec(x) = lambda vec(x)');
    expect(typstMatrix).toContain('\\begin{pmatrix}');
    expect(typstMatrix).toContain('\\cdot');
    expect(typstMatrix).toContain('\\vec{x}');
    expect(typstMatrix).toContain('\\lambda');

    const typstSeries = renderEquationToHtml('sum_(n=1)^oo frac(1, n^2) = pi^2 / 6', 'typst', true);
    expect(typstSeries.ok).toBe(true);
    expect(typstSeries.html).toContain('class="katex-display"');

    const typstChapter =
      '<p>Given <span class="rbook-math-inline" data-math-syntax="typst">alpha &lt;= beta "for all " x in RR</span>:</p>' +
      '<div class="rbook-math-block" data-math-syntax="typst">integral.cont_(partial Omega) omega = integral_Omega d omega<span class="rbook-math-label">(Stokes)</span></div>';

    const rendered = renderMathInChapterHtml(typstChapter);
    expect(rendered).toContain('data-math-syntax="typst"');
    expect(rendered).toContain('class="katex"');
    expect(rendered).toContain('class="katex-display"');
    expect(rendered).toContain('<span class="rbook-math-label">(Stokes)</span>');
    expect(rendered).not.toContain('rbook-math-fallback');
  });

  it('strips optional outer math delimiters and decodes HTML entities cleanly', () => {
    expect(stripOuterMathDelimiters('$$E = mc^2$$')).toBe('E = mc^2');
    expect(stripOuterMathDelimiters('\\[a^2 + b^2 = c^2\\]')).toBe('a^2 + b^2 = c^2');
    expect(stripOuterMathDelimiters('\\(\\alpha + \\beta\\)')).toBe('\\alpha + \\beta');
    expect(stripOuterMathDelimiters('$x_1 + x_2$')).toBe('x_1 + x_2');
    expect(decodeHtmlEntities('a &lt; b &amp;&amp; c &gt; &#39;d&#39; &#x3C0;')).toBe("a < b && c > 'd' π");

    const res = renderEquationToHtml('$$\\int_0^1 x^2 \\dd x = \\frac{1}{3}$$', 'latex', true);
    expect(res.ok).toBe(true);
    expect(res.html).toContain('class="katex-display"');
  });

  it('sandboxes untrusted input (trust: false, maxExpand) and falls back cleanly without XSS', () => {
    // `\href{javascript:...}` must be rejected because `trust: false`
    const xssHref = renderEquationToHtml('\\href{javascript:alert(1)}{click}', 'latex', false);
    expect(xssHref.ok).toBe(false);
    expect(xssHref.html).not.toContain('javascript:alert(1)"');
    expect(xssHref.html).not.toContain('<a ');

    // Billion-laughs macro loop must terminate safely via `maxExpand`
    const macroLoop = renderEquationToHtml('\\def\\a{\\a}\\a', 'latex', false);
    expect(macroLoop.ok).toBe(false);

    // Malformed OCR equation falls back cleanly to escaped raw source without breaking surrounding HTML
    const badChapter =
      '<p>Broken OCR: <span class="rbook-math-inline" data-math-syntax="latex">\\frac{1}{&lt;script&gt;</span></p>' +
      '<div class="rbook-math-block" data-math-syntax="mathml">&lt;math&gt;&lt;mi&gt;x&lt;/mi&gt;&lt;/math&gt;</div>';
    const rendered = renderMathInChapterHtml(badChapter);
    expect(rendered).toContain('rbook-math-fallback');
    expect(rendered).toContain('data-katex-rendered="fallback"');
    expect(rendered).not.toContain('<script>');
  });

  it('leaves non-math chapter HTML (Tier 2 figures and Tier 3 banners) untouched', () => {
    const html =
      '<figure class="rbook-figure rbook-figure-lazy" data-asset-sha256="abcd"><div class="rbook-asset-placeholder">Figure 1</div></figure>' +
      '<div class="rbook-facsimile-banner" data-facsimile-page="3">Low OCR confidence</div>';
    expect(renderMathInChapterHtml(html)).toBe(html);
  });

  it('bounds deeply nested Typst expressions and oversized equations without stack overflow', () => {
    for (const expr of [
      'sqrt('.repeat(5000) + 'x' + ')'.repeat(5000),
      'frac(1, '.repeat(5000) + 'x' + ')'.repeat(5000),
      '_('.repeat(5000) + 'x' + ')'.repeat(5000),
    ]) {
      // Direct typstMathToLatex must never throw RangeError
      const tex = typstMathToLatex(expr);
      expect(typeof tex).toBe('string');

      // Short deep nesting (< 16 KiB) tests the depth guard specifically
      const deepShort = 'sqrt('.repeat(64) + 'x' + ')'.repeat(64);
      const renderedDeep = renderEquationToHtml(deepShort, 'typst', true);
      expect(renderedDeep.ok).toBe(false);
      expect(renderedDeep.error).toBe('Typst math nesting depth exceeded');

      // Check whichever guard triggers first based on input length (5000 × `_(...)` is 15,001 chars < 16 KiB)
      const renderedHuge = renderEquationToHtml(expr, 'typst', true);
      expect(renderedHuge.ok).toBe(false);
      expect(renderedHuge.error).toBe(
        expr.length > 16_384
          ? 'Math expression exceeds maximum length'
          : 'Typst math nesting depth exceeded'
      );

      const chapterHtml = `<div class="rbook-math-block" data-math-syntax="typst">${deepShort}</div>`;
      const outHtml = renderMathInChapterHtml(chapterHtml);
      expect(outHtml).toContain('rbook-math-fallback');
      expect(outHtml).toContain('Typst math nesting depth exceeded');
    }
  });
});
