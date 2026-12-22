import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { describe, expect, it } from 'vitest';

const THIS_DIR = path.dirname(fileURLToPath(import.meta.url));
const TAURI_SRC_DIR = path.resolve(THIS_DIR, '../../../src-tauri/src');
const TAURI_LIB_RS = path.join(TAURI_SRC_DIR, 'lib.rs');

/**
 * Backend commands intentionally registered in Tauri for diagnostics or external
 * callers without a direct `invoke(...)` wrapper in `src/lib/backend/*.ts`.
 */
const BACKEND_ONLY_ALLOWLIST = new Set<string>(['get_wifi_sync_status']);

/** Extracts every command name passed to `invoke(...)` or `invoke<...>(...)` in TS source. */
function extractInvokedCommands(source: string): string[] {
  const found: string[] = [];
  let idx = 0;
  while (idx < source.length) {
    const pos = source.indexOf('invoke', idx);
    if (pos === -1) break;
    idx = pos + 6;

    // Require word boundary before/after `invoke`.
    const before = pos > 0 ? source[pos - 1] : '';
    if (/[A-Za-z0-9_$]/.test(before)) continue;
    let cursor = idx;
    while (cursor < source.length && /\s/.test(source[cursor])) cursor++;

    // Skip optional balanced TypeScript generic argument list `<...>`.
    if (source[cursor] === '<') {
      let depth = 0;
      while (cursor < source.length) {
        const ch = source[cursor];
        if (ch === '<') depth++;
        else if (ch === '>') {
          depth--;
          if (depth === 0) {
            cursor++;
            break;
          }
        }
        cursor++;
      }
      while (cursor < source.length && /\s/.test(source[cursor])) cursor++;
    }

    if (source[cursor] !== '(') continue;
    cursor++;
    while (cursor < source.length && /\s/.test(source[cursor])) cursor++;

    const quote = source[cursor];
    if (quote !== "'" && quote !== '"') continue;
    const endQuote = source.indexOf(quote, cursor + 1);
    if (endQuote === -1) continue;
    const cmd = source.slice(cursor + 1, endQuote);
    if (/^[a-z0-9_]+$/.test(cmd)) {
      found.push(cmd);
    }
    idx = endQuote + 1;
  }
  return found;
}

function collectFilesRecursive(dir: string, predicate: (filePath: string) => boolean): string[] {
  const out: string[] = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...collectFilesRecursive(full, predicate));
    } else if (predicate(full)) {
      out.push(full);
    }
  }
  return out;
}

function extractRegisteredCommands(libRs: string): string[] {
  const match = libRs.match(/tauri::generate_handler!\[([\s\S]*?)\]/);
  if (!match) {
    throw new Error('Could not locate tauri::generate_handler![...] in src-tauri/src/lib.rs');
  }
  return match[1]
    .split(',')
    .map((raw) => raw.replace(/\/\/.*$/gm, '').trim())
    .filter((entry) => entry.length > 0)
    .map((entry) => {
      const parts = entry.split('::');
      return parts[parts.length - 1].trim();
    });
}

function extractDefinedTauriCommands(rsFiles: string[]): Set<string> {
  const defined = new Set<string>();
  const re = /#\[tauri::command\]\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+([a-z0-9_]+)/g;
  for (const file of rsFiles) {
    const content = fs.readFileSync(file, 'utf8');
    let m: RegExpExecArray | null;
    while ((m = re.exec(content)) !== null) {
      defined.add(m[1]);
    }
  }
  return defined;
}

describe('Tauri IPC contract parity', () => {
  const backendTsFiles = fs
    .readdirSync(THIS_DIR)
    .filter((f) => f.endsWith('.ts') && !f.endsWith('.test.ts'))
    .map((f) => path.join(THIS_DIR, f));

  const invoked = new Set<string>();
  for (const file of backendTsFiles) {
    for (const cmd of extractInvokedCommands(fs.readFileSync(file, 'utf8'))) {
      invoked.add(cmd);
    }
  }

  const libRs = fs.readFileSync(TAURI_LIB_RS, 'utf8');
  const registeredList = extractRegisteredCommands(libRs);
  const registered = new Set<string>(registeredList);
  const rustFiles = collectFilesRecursive(TAURI_SRC_DIR, (p) => p.endsWith('.rs'));
  const defined = extractDefinedTauriCommands(rustFiles);

  it('has no duplicate entries in tauri::generate_handler![]', () => {
    expect(registered.size).toBe(registeredList.length);
  });

  it('registers every frontend invoke(...) command in Rust', () => {
    const missingInRust = [...invoked].filter((cmd) => !registered.has(cmd)).sort();
    expect(missingInRust).toEqual([]);
  });

  it('defines #[tauri::command] for every registered handler', () => {
    const missingDefs = [...registered].filter((cmd) => !defined.has(cmd)).sort();
    expect(missingDefs).toEqual([]);
  });

  it('invokes every registered handler except the documented allowlist', () => {
    const unused = [...registered]
      .filter((cmd) => !invoked.has(cmd) && !BACKEND_ONLY_ALLOWLIST.has(cmd))
      .sort();
    expect(unused).toEqual([]);
  });
});
