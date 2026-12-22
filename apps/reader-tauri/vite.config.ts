import { defineConfig, type Plugin } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

/**
 * Keeps only modern `.woff2` math fonts when bundling KaTeX's stylesheet so Tauri
 * installers stay compact (~296 KiB vs ~1.2 MiB) while remaining 100% offline.
 */
function katexWoff2Only(): Plugin {
  return {
    name: 'raivo-katex-woff2-only',
    enforce: 'pre',
    transform(code, id) {
      if (!id.includes('katex') || !id.endsWith('.css')) return null;
      return {
        code: code.replace(
          /,url\(fonts\/[^)]+\.(?:woff|ttf)\)\s*format\("(?:woff|truetype)"\)/g,
          ''
        ),
        map: null,
      };
    },
  };
}

export default defineConfig({
  plugins: [katexWoff2Only(), svelte()],
  clearScreen: false,
  server: {
    port: 5173,
    strictPort: true,
  },
  build: {
    target: 'es2022',
    outDir: 'dist',
    emptyOutDir: true,
    rollupOptions: {
      output: {
        manualChunks(id) {
          if (id.includes('node_modules/pdfjs-dist/')) return 'vendor-pdfjs';
          if (id.includes('node_modules/katex/')) return 'vendor-katex';
          if (id.includes('node_modules/qrcode/')) return 'vendor-qrcode';
          if (id.includes('node_modules/@tauri-apps/')) return 'vendor-tauri';
          if (id.includes('/src/lib/i18n/locales/')) return 'i18n-locales';
          return undefined;
        },
      },
    },
  },
});
