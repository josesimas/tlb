import { defineConfig } from "vite";

// The page calls /api, and the dev server passes that on to TLB. The browser then talks to
// one origin, so TLB needs no CORS, and where TLB lives is settled here and not in the page.
const tlb = process.env.TLB_URL ?? "http://127.0.0.1:7884";

export default defineConfig({
  server: {
    port: 5173,
    proxy: {
      "/api": { target: tlb, changeOrigin: true, rewrite: (path) => path.replace(/^\/api/, "") },
    },
    // The SDK is imported from the repository, two folders up.
    fs: { allow: ["../.."] },
  },
  preview: {
    port: 5173,
    proxy: {
      "/api": { target: tlb, changeOrigin: true, rewrite: (path) => path.replace(/^\/api/, "") },
    },
  },
});
