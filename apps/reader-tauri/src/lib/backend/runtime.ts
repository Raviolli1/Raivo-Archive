import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';

export function isTauriRuntime(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
}



export async function takePendingDeepLinks(): Promise<string[]> {
  if (isTauriRuntime()) {
    return invoke<string[]>('take_pending_deep_links');
  }
  return [];
}

export async function listenDeepLinks(
  handler: (uri: string) => void
): Promise<UnlistenFn | null> {
  if (!isTauriRuntime()) {
    return null;
  }
  return listen<string>('raivo-deep-link', (event) => {
    if (typeof event.payload === 'string' && event.payload.trim()) {
      handler(event.payload.trim());
    }
  });
}

export async function takePendingOpenFiles(): Promise<string[]> {
  if (isTauriRuntime()) {
    return invoke<string[]>('take_pending_open_files');
  }
  return [];
}

export async function listenOpenFiles(
  handler: (paths: string[]) => void
): Promise<UnlistenFn | null> {
  if (!isTauriRuntime()) {
    return null;
  }
  return listen<string[]>('raivo-open-files', (event) => {
    if (Array.isArray(event.payload)) {
      const cleaned = event.payload
        .filter((p): p is string => typeof p === 'string' && p.trim().length > 0)
        .map((p) => p.trim());
      if (cleaned.length > 0) {
        handler(cleaned);
      }
    }
  });
}

export type WindowFileDropEvent =
  | { type: 'enter'; paths: string[] }
  | { type: 'over' }
  | { type: 'drop'; paths: string[] }
  | { type: 'leave' };

export async function listenWindowFileDrop(
  handler: (ev: WindowFileDropEvent) => void
): Promise<UnlistenFn | null> {
  if (!isTauriRuntime()) {
    return null;
  }
  const win = getCurrentWebviewWindow();
  return win.onDragDropEvent((event) => {
    const payload = event.payload;
    if (payload.type === 'enter') {
      handler({ type: 'enter', paths: payload.paths ?? [] });
    } else if (payload.type === 'over') {
      handler({ type: 'over' });
    } else if (payload.type === 'drop') {
      handler({ type: 'drop', paths: payload.paths ?? [] });
    } else {
      handler({ type: 'leave' });
    }
  });
}

