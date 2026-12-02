/**
 * 把 `xdsd-proto` 里的协议文件同步到本包。
 *
 * 发布到 npm 的包必须自带 proto —— 运行时不假设调用方仓库里有 `xdsd-proto`。
 * 但两份拷贝会漂移，所以改协议之后要重跑一次这个脚本，而不是手工复制。
 */

import { copyFileSync, mkdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const source = join(here, "..", "..", "xdsd-proto", "proto");
const target = join(here, "..", "proto");

const files = ["config/v1/config.proto", "registry/v1/registry.proto"];

for (const file of files) {
  const to = join(target, file);
  mkdirSync(dirname(to), { recursive: true });
  copyFileSync(join(source, file), to);
  console.log(`synced ${file}`);
}
