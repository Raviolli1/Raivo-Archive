/**
 * Offline KaTeX math typesetting for canonical `.rbk` / `.rpk` books and STEM HTML chapters.
 *
 * Transforms `.rbook-math-block` and `.rbook-math-inline` elements emitted by `canonical-ir`
 * into locally typeset KaTeX HTML + accessible MathML with:
 * - Zero network requests (fonts & CSS bundled locally via Vite)
 * - Strict untrusted-input sandboxing (`trust: false`, `maxExpand: 1000`, `maxSize: 500`)
 * - LaTeX (`data-math-syntax="latex"`) + Typst (`data-math-syntax="typst"`) support
 * - Graceful raw-source monospace fallback on malformed OCR or unsupported macros
 * - RTL-safe `dir="ltr"` math isolation and optional 1-click equation source copy button
 */
import katex from 'katex';

export type MathSyntax = 'latex' | 'typst' | 'mathml';

export interface MathRenderOptions {
  /** Localized tooltip / aria-label for the block-equation copy button. */
  copyLabel?: string;
}

export interface RenderedEquation {
  ok: boolean;
  html: string;
  normalizedTex: string;
  error?: string;
}

/** Common STEM / arXiv preamble macros frequently omitted from extracted equations. */
const STEM_MACROS: Record<string, string> = {
  '\\R': '\\mathbb{R}',
  '\\N': '\\mathbb{N}',
  '\\Z': '\\mathbb{Z}',
  '\\Q': '\\mathbb{Q}',
  '\\C': '\\mathbb{C}',
  '\\E': '\\mathbb{E}',
  '\\Var': '\\operatorname{Var}',
  '\\Cov': '\\operatorname{Cov}',
  '\\argmax': '\\operatorname*{arg\\,max}',
  '\\argmin': '\\operatorname*{arg\\,min}',
  '\\dd': '\\,\\mathrm{d}',
  '\\eps': '\\varepsilon',
};

const NAMED_ENTITIES: Record<string, string> = {
  amp: '&',
  lt: '<',
  gt: '>',
  quot: '"',
  apos: "'",
  nbsp: ' ',
};

export function decodeHtmlEntities(input: string): string {
  return input.replace(/&(#x[0-9a-fA-F]+|#[0-9]+|[a-zA-Z]+);/g, (full, body: string) => {
    if (body.startsWith('#x') || body.startsWith('#X')) {
      const cp = Number.parseInt(body.slice(2), 16);
      return Number.isFinite(cp) && cp >= 0 && cp <= 0x10ffff ? String.fromCodePoint(cp) : full;
    }
    if (body.startsWith('#')) {
      const cp = Number.parseInt(body.slice(1), 10);
      return Number.isFinite(cp) && cp >= 0 && cp <= 0x10ffff ? String.fromCodePoint(cp) : full;
    }
    return NAMED_ENTITIES[body.toLowerCase()] ?? full;
  });
}

export function escapeHtmlAttr(input: string): string {
  return input
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

/** Strips a single matching outer math delimiter pair (`$$..$$`, `\[..\]`, `\(..\)`, `$..$`). */
export function stripOuterMathDelimiters(raw: string): string {
  const s = raw.trim();
  if (s.length >= 4 && s.startsWith('$$') && s.endsWith('$$')) {
    return s.slice(2, -2).trim();
  }
  if (s.length >= 4 && s.startsWith('\\[') && s.endsWith('\\]')) {
    return s.slice(2, -2).trim();
  }
  if (s.length >= 4 && s.startsWith('\\(') && s.endsWith('\\)')) {
    return s.slice(2, -2).trim();
  }
  if (s.length >= 2 && s.startsWith('$') && s.endsWith('$') && !s.slice(1, -1).includes('$')) {
    return s.slice(1, -1).trim();
  }
  return s;
}

// ---------------------------------------------------------------------------
// Typst-to-LaTeX Translator (pure TypeScript, balanced-paren recursive parser)
// ---------------------------------------------------------------------------

const TYPST_DOTTED_SYMBOLS: Array<[RegExp, string]> = [
  [/\bintegral\.double\b/g, '\\iint'],
  [/\bintegral\.triple\b/g, '\\iiint'],
  [/\bintegral\.cont\b/g, '\\oint'],
  [/\bdot\.op\b/g, '\\cdot'],
  [/\bdot\.c\b/g, '\\cdot'],
  [/\bplus\.minus\b/g, '\\pm'],
  [/\bminus\.plus\b/g, '\\mp'],
  [/\bsubset\.eq\b/g, '\\subseteq'],
  [/\bsupset\.eq\b/g, '\\supseteq'],
  [/\bin\.not\b/g, '\\notin'],
  [/\barrow\.r\b/g, '\\to'],
  [/\barrow\.l\b/g, '\\leftarrow'],
  [/\barrow\.lr\b/g, '\\leftrightarrow'],
  [/\barrow\.r\.double\b/g, '\\Rightarrow'],
  [/\barrow\.l\.double\b/g, '\\Leftarrow'],
  [/\barrow\.lr\.double\b/g, '\\Leftrightarrow'],
  [/\barrow\.r\.bar\b/g, '\\mapsto'],
  [/\bgt\.eq\b/g, '\\ge'],
  [/\blt\.eq\b/g, '\\le'],
  [/\beq\.not\b/g, '\\ne'],
  [/\bspace\.quad\b/g, '\\quad'],
];

const TYPST_IDENT_TO_LATEX: Record<string, string> = {
  // Greek lowercase
  alpha: '\\alpha',
  beta: '\\beta',
  gamma: '\\gamma',
  delta: '\\delta',
  epsilon: '\\epsilon',
  varepsilon: '\\varepsilon',
  zeta: '\\zeta',
  eta: '\\eta',
  theta: '\\theta',
  vartheta: '\\vartheta',
  iota: '\\iota',
  kappa: '\\kappa',
  lambda: '\\lambda',
  mu: '\\mu',
  nu: '\\nu',
  xi: '\\xi',
  pi: '\\pi',
  varpi: '\\varpi',
  rho: '\\rho',
  varrho: '\\varrho',
  sigma: '\\sigma',
  varsigma: '\\varsigma',
  tau: '\\tau',
  upsilon: '\\upsilon',
  phi: '\\phi',
  varphi: '\\varphi',
  chi: '\\chi',
  psi: '\\psi',
  omega: '\\omega',
  // Greek uppercase
  Gamma: '\\Gamma',
  Delta: '\\Delta',
  Theta: '\\Theta',
  Lambda: '\\Lambda',
  Xi: '\\Xi',
  Pi: '\\Pi',
  Sigma: '\\Sigma',
  Upsilon: '\\Upsilon',
  Phi: '\\Phi',
  Psi: '\\Psi',
  Omega: '\\Omega',
  // Blackboard bold shorthands
  RR: '\\mathbb{R}',
  NN: '\\mathbb{N}',
  ZZ: '\\mathbb{Z}',
  QQ: '\\mathbb{Q}',
  CC: '\\mathbb{C}',
  // Calculus & operators
  integral: '\\int',
  sum: '\\sum',
  product: '\\prod',
  prod: '\\prod',
  lim: '\\lim',
  oo: '\\infty',
  infinity: '\\infty',
  partial: '\\partial',
  diff: '\\partial',
  nabla: '\\nabla',
  grad: '\\nabla',
  times: '\\times',
  cdot: '\\cdot',
  middot: '\\cdot',
  pm: '\\pm',
  mp: '\\mp',
  div: '\\div',
  approx: '\\approx',
  equiv: '\\equiv',
  prop: '\\propto',
  sim: '\\sim',
  simeq: '\\simeq',
  cong: '\\cong',
  perp: '\\perp',
  parallel: '\\parallel',
  in: '\\in',
  notin: '\\notin',
  subset: '\\subset',
  subseteq: '\\subseteq',
  supset: '\\supset',
  supseteq: '\\supseteq',
  union: '\\cup',
  sect: '\\cap',
  forall: '\\forall',
  exists: '\\exists',
  emptyset: '\\emptyset',
  hbar: '\\hbar',
  ell: '\\ell',
  Re: '\\Re',
  Im: '\\Im',
  dots: '\\dots',
  quad: '\\quad',
  qquad: '\\qquad',
  // Standard math functions
  sin: '\\sin',
  cos: '\\cos',
  tan: '\\tan',
  cot: '\\cot',
  sec: '\\sec',
  csc: '\\csc',
  arcsin: '\\arcsin',
  arccos: '\\arccos',
  arctan: '\\arctan',
  sinh: '\\sinh',
  cosh: '\\cosh',
  tanh: '\\tanh',
  log: '\\log',
  ln: '\\ln',
  exp: '\\exp',
  det: '\\det',
  dim: '\\dim',
  ker: '\\ker',
  max: '\\max',
  min: '\\min',
  sup: '\\sup',
  inf: '\\inf',
  arg: '\\arg',
  deg: '\\deg',
  gcd: '\\gcd',
  Pr: '\\Pr',
};

const TYPST_UNARY_FUNCS: Record<string, (arg: string) => string> = {
  sqrt: (a) => `\\sqrt{${a}}`,
  hat: (a) => `\\hat{${a}}`,
  tilde: (a) => `\\tilde{${a}}`,
  bar: (a) => `\\bar{${a}}`,
  vec: (a) => `\\vec{${a}}`,
  dot: (a) => `\\dot{${a}}`,
  ddot: (a) => `\\ddot{${a}}`,
  overline: (a) => `\\overline{${a}}`,
  underline: (a) => `\\underline{${a}}`,
  cancel: (a) => `\\cancel{${a}}`,
  abs: (a) => `\\left|${a}\\right|`,
  norm: (a) => `\\left\\|${a}\\right\\|`,
  floor: (a) => `\\left\\lfloor ${a}\\right\\rfloor`,
  ceil: (a) => `\\left\\lceil ${a}\\right\\rceil`,
  bold: (a) => `\\mathbf{${a}}`,
  upright: (a) => `\\mathrm{${a}}`,
  italic: (a) => `\\mathit{${a}}`,
  cal: (a) => `\\mathcal{${a}}`,
  bb: (a) => `\\mathbb{${a}}`,
  frak: (a) => `\\mathfrak{${a}}`,
  sans: (a) => `\\mathsf{${a}}`,
  mono: (a) => `\\mathtt{${a}}`,
  text: (a) => `\\text{${a}}`,
  op: (a) => `\\operatorname{${a.replace(/^"|"$/g, '')}}`,
};

function findMatchingCloseParen(s: string, openIdx: number): number {
  let depth = 0;
  let inQuotes = false;
  for (let i = openIdx; i < s.length; i++) {
    const ch = s[i];
    if (ch === '"' && s[i - 1] !== '\\') {
      inQuotes = !inQuotes;
      continue;
    }
    if (inQuotes) continue;
    if (ch === '(') depth++;
    else if (ch === ')') {
      depth--;
      if (depth === 0) return i;
    }
  }
  return -1;
}

function splitTopLevel(s: string, sep: string): string[] {
  const parts: string[] = [];
  let depthParen = 0;
  let depthBrace = 0;
  let depthBracket = 0;
  let inQuotes = false;
  let start = 0;
  for (let i = 0; i < s.length; i++) {
    const ch = s[i];
    if (ch === '"' && s[i - 1] !== '\\') {
      inQuotes = !inQuotes;
      continue;
    }
    if (inQuotes) continue;
    if (ch === '(') depthParen++;
    else if (ch === ')') depthParen = Math.max(0, depthParen - 1);
    else if (ch === '{') depthBrace++;
    else if (ch === '}') depthBrace = Math.max(0, depthBrace - 1);
    else if (ch === '[') depthBracket++;
    else if (ch === ']') depthBracket = Math.max(0, depthBracket - 1);
    else if (ch === sep && depthParen === 0 && depthBrace === 0 && depthBracket === 0) {
      parts.push(s.slice(start, i).trim());
      start = i + 1;
    }
  }
  parts.push(s.slice(start).trim());
  return parts;
}

const MAX_TYPST_DEPTH = 32;
const MAX_EQUATION_LENGTH = 16_384;

function replaceTypstCalls(
  input: string,
  depth = 0,
  throwOnDepthLimit = false
): string {
  if (depth >= MAX_TYPST_DEPTH) {
    if (throwOnDepthLimit) {
      throw new Error('Typst math nesting depth exceeded');
    }
    return input;
  }

  let out = '';
  let i = 0;
  while (i < input.length) {
    // Preserve quoted strings intact
    if (input[i] === '"') {
      let end = i + 1;
      while (end < input.length && !(input[end] === '"' && input[end - 1] !== '\\')) {
        end++;
      }
      if (end < input.length) {
        const inner = input.slice(i + 1, end);
        out += `\\text{${inner}}`;
        i = end + 1;
        continue;
      }
    }

    // Subscript / superscript parenthesized group: `_(...)` -> `_{...}`, `^(...)` -> `^{...}`
    if ((input[i] === '_' || input[i] === '^') && input[i + 1] === '(') {
      const close = findMatchingCloseParen(input, i + 1);
      if (close !== -1) {
        const inner = replaceTypstCalls(input.slice(i + 2, close), depth + 1, throwOnDepthLimit);
        out += `${input[i]}{${inner}}`;
        i = close + 1;
        continue;
      }
    }

    // Named function call `name(...)` (not preceded by `\` or identifier char)
    const prev = i > 0 ? input[i - 1] : '';
    if (/[a-zA-Z]/.test(input[i]) && prev !== '\\' && !/[a-zA-Z0-9_]/.test(prev)) {
      let endName = i;
      while (endName < input.length && /[a-zA-Z]/.test(input[endName])) {
        endName++;
      }
      const name = input.slice(i, endName);
      if (input[endName] === '(') {
        const close = findMatchingCloseParen(input, endName);
        if (close !== -1) {
          const rawArgStr = input.slice(endName + 1, close);
          if (name === 'frac') {
            const args = splitTopLevel(rawArgStr, ',');
            if (args.length === 2) {
              out += `\\frac{${replaceTypstCalls(args[0], depth + 1, throwOnDepthLimit)}}{${replaceTypstCalls(args[1], depth + 1, throwOnDepthLimit)}}`;
              i = close + 1;
              continue;
            }
          } else if (name === 'root') {
            const args = splitTopLevel(rawArgStr, ',');
            if (args.length === 2) {
              out += `\\sqrt[${replaceTypstCalls(args[0], depth + 1, throwOnDepthLimit)}]{${replaceTypstCalls(args[1], depth + 1, throwOnDepthLimit)}}`;
              i = close + 1;
              continue;
            }
          } else if (name === 'binom') {
            const args = splitTopLevel(rawArgStr, ',');
            if (args.length === 2) {
              out += `\\binom{${replaceTypstCalls(args[0], depth + 1, throwOnDepthLimit)}}{${replaceTypstCalls(args[1], depth + 1, throwOnDepthLimit)}}`;
              i = close + 1;
              continue;
            }
          } else if (name === 'mat') {
            const rows = splitTopLevel(rawArgStr, ';').map((row) =>
              splitTopLevel(row, ',')
                .map((cell) => replaceTypstCalls(cell, depth + 1, throwOnDepthLimit))
                .join(' & ')
            );
            out += `\\begin{pmatrix} ${rows.join(' \\\\ ')} \\end{pmatrix}`;
            i = close + 1;
            continue;
          } else if (name === 'cases') {
            const lines = splitTopLevel(rawArgStr, ',').map((line) =>
              replaceTypstCalls(line, depth + 1, throwOnDepthLimit)
            );
            out += `\\begin{cases} ${lines.join(' \\\\ ')} \\end{cases}`;
            i = close + 1;
            continue;
          } else if (name === 'op') {
            const trimmed = rawArgStr.trim().replace(/^"|"$/g, '');
            out += `\\operatorname{${trimmed}}`;
            i = close + 1;
            continue;
          } else if (Object.prototype.hasOwnProperty.call(TYPST_UNARY_FUNCS, name)) {
            out += TYPST_UNARY_FUNCS[name](
              replaceTypstCalls(rawArgStr, depth + 1, throwOnDepthLimit)
            );
            i = close + 1;
            continue;
          }
        }
      }
    }

    out += input[i];
    i++;
  }
  return out;
}

/**
 * Translates common Typst math notation into KaTeX-compatible LaTeX while leaving already-valid
 * LaTeX backslash commands untouched.
 */
export function typstMathToLatex(
  raw: string,
  opts?: { throwOnDepthLimit?: boolean }
): string {
  let s = stripOuterMathDelimiters(raw);
  if (!s) return s;

  // 1. Structural calls, quoted strings, and parenthesized sub/superscripts
  s = replaceTypstCalls(s, 0, opts?.throwOnDepthLimit ?? false);

  // 2. Protect `\text{...}` and `\operatorname{...}` payloads during token replacements
  const protectedChunks: string[] = [];
  const protect = (match: string) => {
    const idx = protectedChunks.length;
    protectedChunks.push(match);
    return `\uE000${idx}\uE001`;
  };
  s = s.replace(/\\(?:text|operatorname)\{[^}]*\}/g, protect);

  // 3. Dotted Typst symbols (`integral.cont`, `dot.op`, etc.)
  for (const [pattern, replacement] of TYPST_DOTTED_SYMBOLS) {
    s = s.replace(pattern, replacement);
  }

  // 4. Symbolic multi-character operators
  s = s
    .replace(/<=>/g, '\\Leftrightarrow ')
    .replace(/\|->/g, '\\mapsto ')
    .replace(/=>/g, '\\Rightarrow ')
    .replace(/->/g, '\\to ')
    .replace(/<-/g, '\\leftarrow ')
    .replace(/<=/g, '\\le ')
    .replace(/>=/g, '\\ge ')
    .replace(/!=/g, '\\ne ')
    .replace(/\.\.\./g, '\\dots ');

  // 5. Simple Typst slash fractions on parenthesized/atomic operands: `(a + b) / (c + d)`, `1 / n`
  // Only triggers when `/` is surrounded by spaces (` / `) so compact units/ratios stay predictable.
  s = s.replace(
    /(\([^()]+\)|\\[a-zA-Z]+(?:\{[^}]*\})*|[a-zA-Z0-9]+(?:[_^](?:\{[^}]*\}|[a-zA-Z0-9]))*)\s+\/\s+(\([^()]+\)|\\[a-zA-Z]+(?:\{[^}]*\})*|[a-zA-Z0-9]+(?:[_^](?:\{[^}]*\}|[a-zA-Z0-9]))*)/g,
    (_m, numRaw: string, denRaw: string) => {
      const stripP = (t: string) => (t.startsWith('(') && t.endsWith(')') ? t.slice(1, -1).trim() : t);
      return `\\frac{${stripP(numRaw)}}{${stripP(denRaw)}}`;
    }
  );

  // 6. Identifier words -> LaTeX commands (skip anything preceded by `\`)
  s = s.replace(/(^|[^\\a-zA-Z])([a-zA-Z]{2,})\b/g, (full, prefix: string, ident: string) => {
    const mapped = TYPST_IDENT_TO_LATEX[ident];
    return mapped ? `${prefix}${mapped}` : full;
  });

  // 7. Restore protected text spans
  s = s.replace(/\uE000(\d+)\uE001/g, (_m, idxStr: string) => protectedChunks[Number(idxStr)] ?? '');

  return s.trim();
}

/**
 * Renders a single raw LaTeX or Typst equation string offline using KaTeX with strict sandboxing.
 */
export function renderEquationToHtml(
  rawSource: string,
  syntax: MathSyntax,
  displayMode: boolean
): RenderedEquation {
  const cleaned = stripOuterMathDelimiters(rawSource);
  if (!cleaned) {
    return { ok: false, html: '', normalizedTex: '', error: 'Empty math expression' };
  }
  if (cleaned.length > MAX_EQUATION_LENGTH) {
    return {
      ok: false,
      html: escapeHtmlAttr(cleaned),
      normalizedTex: cleaned,
      error: 'Math expression exceeds maximum length',
    };
  }
  if (syntax === 'mathml') {
    return {
      ok: false,
      html: escapeHtmlAttr(cleaned),
      normalizedTex: cleaned,
      error: 'Raw MathML displayed as fallback',
    };
  }

  let normalizedTex = cleaned;
  try {
    normalizedTex =
      syntax === 'typst' ? typstMathToLatex(cleaned, { throwOnDepthLimit: true }) : cleaned;
    let untrustedHit = false;
    const html = katex.renderToString(normalizedTex, {
      displayMode,
      throwOnError: true,
      strict: 'ignore',
      trust: () => {
        untrustedHit = true;
        return false;
      },
      maxSize: 500,
      maxExpand: 1000,
      output: 'htmlAndMathml',
      macros: { ...STEM_MACROS },
    });
    if (untrustedHit) {
      return {
        ok: false,
        html: escapeHtmlAttr(cleaned),
        normalizedTex,
        error: 'Untrusted TeX command blocked by offline reader sandbox',
      };
    }
    return { ok: true, html, normalizedTex };
  } catch (err) {
    return {
      ok: false,
      html: escapeHtmlAttr(cleaned),
      normalizedTex,
      error: err instanceof Error ? err.message : String(err),
    };
  }
}

function parseSyntaxAttr(attrs: string): MathSyntax {
  const m = /\bdata-math-syntax\s*=\s*(?:"([^"]*)"|'([^']*)')/i.exec(attrs);
  const raw = (m?.[1] ?? m?.[2] ?? 'latex').trim().toLowerCase();
  if (raw === 'typst') return 'typst';
  if (raw === 'mathml') return 'mathml';
  return 'latex';
}

function hasRenderedFlag(attrs: string): boolean {
  return /\bdata-katex-rendered\s*=/i.test(attrs);
}

/**
 * Transforms all `.rbook-math-block` and `.rbook-math-inline` elements inside a sanitized chapter
 * HTML fragment into offline KaTeX-typeset HTML + MathML.
 *
 * - Idempotent: already-rendered elements are skipped.
 * - Zero DOM dependencies: fast pure-string transform safe for Svelte `$derived` and Node Vitest.
 * - Preserves `.rbook-math-label` equation numbering and stores raw TeX/Typst in `data-math-source`.
 */
export function renderMathInChapterHtml(
  chapterHtml: string,
  options: MathRenderOptions = {}
): string {
  if (
    !chapterHtml ||
    (!chapterHtml.includes('rbook-math-block') && !chapterHtml.includes('rbook-math-inline'))
  ) {
    return chapterHtml;
  }

  const copyLabel = options.copyLabel ?? 'Copy TeX';

  // 1. Display math blocks: `<div class="rbook-math-block" data-math-syntax="...">...</div>`
  let out = chapterHtml.replace(
    /<div\b([^>]*\bclass\s*=\s*["'][^"']*\brbook-math-block\b[^"']*["'][^>]*)>([\s\S]*?)<\/div>/gi,
    (fullMatch, attrs: string, innerHtml: string) => {
      if (hasRenderedFlag(attrs)) return fullMatch;
      const syntax = parseSyntaxAttr(attrs);

      // Extract optional `<span class="rbook-math-label">...</span>`
      let labelHtml = '';
      const sourceWithoutLabel = innerHtml.replace(
        /<span\b[^>]*\bclass\s*=\s*["'][^"']*\brbook-math-label\b[^"']*["'][^>]*>[\s\S]*?<\/span>/gi,
        (lbl) => {
          labelHtml = lbl;
          return '';
        }
      );

      const rawSource = decodeHtmlEntities(sourceWithoutLabel).trim();
      const escapedSource = escapeHtmlAttr(rawSource);
      const rendered = renderEquationToHtml(rawSource, syntax, true);

      if (!rendered.ok) {
        return `<div class="rbook-math-block rbook-math-fallback" dir="ltr" data-math-syntax="${syntax}" data-katex-rendered="fallback" data-math-source="${escapedSource}" title="${escapeHtmlAttr(rendered.error ?? rawSource)}"><code class="rbook-math-raw">${escapeHtmlAttr(rawSource)}</code>${labelHtml}</div>`;
      }

      const copyTitle = escapeHtmlAttr(copyLabel);
      return `<div class="rbook-math-block rbook-math-rendered" dir="ltr" data-math-syntax="${syntax}" data-katex-rendered="true" data-math-source="${escapedSource}"><div class="rbook-math-scroll">${rendered.html}</div>${labelHtml}<button type="button" class="rbook-math-copy-btn" data-copy-math="true" title="${copyTitle}" aria-label="${copyTitle}">TeX</button></div>`;
    }
  );

  // 2. Inline math spans: `<span class="rbook-math-inline" data-math-syntax="...">...</span>`
  out = out.replace(
    /<span\b([^>]*\bclass\s*=\s*["'][^"']*\brbook-math-inline\b[^"']*["'][^>]*)>([\s\S]*?)<\/span>/gi,
    (fullMatch, attrs: string, innerHtml: string) => {
      if (hasRenderedFlag(attrs)) return fullMatch;
      const syntax = parseSyntaxAttr(attrs);
      const rawSource = decodeHtmlEntities(innerHtml).trim();
      const escapedSource = escapeHtmlAttr(rawSource);
      const rendered = renderEquationToHtml(rawSource, syntax, false);

      if (!rendered.ok) {
        return `<span class="rbook-math-inline rbook-math-fallback" dir="ltr" data-math-syntax="${syntax}" data-katex-rendered="fallback" data-math-source="${escapedSource}" title="${escapeHtmlAttr(rendered.error ?? rawSource)}">${escapeHtmlAttr(rawSource)}</span>`;
      }

      return `<span class="rbook-math-inline rbook-math-rendered" dir="ltr" data-math-syntax="${syntax}" data-katex-rendered="true" data-math-source="${escapedSource}" title="${escapedSource}">${rendered.html}</span>`;
    }
  );

  return out;
}
