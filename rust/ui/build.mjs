import { cp } from "node:fs/promises";
import { build } from "vite";
import { resolve } from "node:path";
const ui = resolve("rust/ui");
await build({
  root: ui,
  envDir: false,
  publicDir: resolve("public"),
  configFile: false,
  define: {
    __OMNIROUTE_SERVER_EDITION__: "true",
    "process.platform": JSON.stringify("browser"),
    "process.arch": JSON.stringify("unknown"),
    "process.env.NODE_ENV": JSON.stringify("production"),
    "process.env": "{}",
  },
  css: { postcss: resolve(".") },
  esbuild: { jsx: "automatic" },
  resolve: {
    alias: {
      "@": resolve("src"),
      "@omniroute/ui-kit": resolve("packages/ui-kit/src"),
      "next-intl/server": resolve(ui, "translations.ts"),
      "@omniroute/open-sse": resolve("open-sse"),
      "next/navigation": resolve(ui, "router.tsx"),
      "next/link": resolve(ui, "router.tsx"),
      "next/image": resolve(ui, "image.tsx"),
      "next/dynamic": resolve(ui, "dynamic.tsx"),
      "next-intl": "use-intl",
      os: resolve(ui, "platform.ts"),
    },
  },
  build: { outDir: resolve("target/dashboard"), emptyOutDir: true, chunkSizeWarningLimit: 3000 },
});

// Monaco resolves worker and language modules relative to vs/ at runtime.
const monaco = resolve("node_modules/monaco-editor");
const editor = resolve("target/dashboard/monaco");
await cp(resolve(monaco, "min/vs"), resolve(editor, "vs"), { recursive: true });
for (const file of ["LICENSE", "ThirdPartyNotices.txt"])
  await cp(resolve(monaco, file), resolve(editor, file));
