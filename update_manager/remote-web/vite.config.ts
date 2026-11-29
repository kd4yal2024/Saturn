import { defineConfig } from 'vite';

export default defineConfig({
  build: {
    target: ['es2020', 'edge88', 'firefox78', 'chrome87', 'safari14'],
    emptyOutDir: true,
    outDir: 'dist',
    sourcemap: true,
    lib: {
      entry: 'src/remote-next-entry.ts',
      name: 'SaturnRemoteNextBundle',
      formats: ['iife'],
      fileName: () => 'saturn-remote-next.js',
    },
  },
});
