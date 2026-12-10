/**
 * Vite 构建配置
 *
 * 产物 `dist/` 会在 release 编译期被内嵌进控制面二进制，因此这里不能有
 * 「运行期才去取」的外部依赖：没有 CDN、没有远程字体、没有运行时读文件。
 */

import { resolve } from "node:path";
import { fileURLToPath, URL } from "node:url";

import tailwindcss from "@tailwindcss/vite";
import react from "@vitejs/plugin-react";
import { defineConfig } from "vite";

/** 开发期后端：控制面管理口 */
const MANAGE_TARGET = process.env.XDSD_MANAGE_URL ?? "http://127.0.0.1:15001";

export default defineConfig({
  // 管理面挂在独立端口的根路径上，不做子目录部署
  base: "/",

  plugins: [react(), tailwindcss()],

  resolve: {
    alias: {
      "@": fileURLToPath(new URL("./src", import.meta.url)),
      "#": fileURLToPath(new URL("./types", import.meta.url)),
    },
  },

  server: {
    host: "127.0.0.1",
    port: 15002,
    open: false,
    proxy: {
      // `changeOrigin: false` 保留浏览器原来的 Host，服务端的同源校验才对得上
      "/api": { target: MANAGE_TARGET, changeOrigin: false, ws: true },
      "/readyz": { target: MANAGE_TARGET, changeOrigin: false },
    },
  },

  build: {
    // BigInt 字面量（`0n`）从 Safari 14 才支持，版本号是 u64，构建目标不能更低
    target: ["es2021", "chrome100", "safari14"],
    // Vite 8 基于 Rolldown，默认压缩器是 oxc；写 "esbuild" 会因未单独安装而失败
    minify: "oxc",
    sourcemap: false,
    reportCompressedSize: false,
    rollupOptions: {
      input: {
        index: resolve(import.meta.dirname, "index.html"),
      },
      output: {
        chunkFileNames: "assets/[hash].js",
        entryFileNames: "assets/[hash].js",
        assetFileNames: "assets/[hash].[ext]",
        // 框架、路由、组件库各自成块：内嵌后总字节不变，但能并行解析，
        // 且改业务代码时浏览器不必重下这几百 KB
        manualChunks(id: string) {
          if (!id.includes("node_modules")) return undefined;
          // 目录边界要带尾部斜杠：`react-router` 不该被并进 react 块
          if (/node_modules\/(react|react-dom|scheduler)\//.test(id)) return "react";
          if (id.includes("/node_modules/react-router")) return "router";
          if (id.includes("/node_modules/@arco-design/")) return "arco";
          return undefined;
        },
      },
    },
  },
});
