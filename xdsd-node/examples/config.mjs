/**
 * 读一份配置并订阅变更。
 *
 * ```sh
 * XDSD_TOKEN=... node examples/config.mjs http://127.0.0.1:15000 app
 * ```
 */

import { Client } from "../src/index.js";

const [url = "http://127.0.0.1:15000", key = "app"] = process.argv.slice(2);

const client = await Client.connect(url);

// 一次性读取：不存在是 null，不是异常
const current = await client.getAs(key);
if (current === null) {
  console.log(`\`${key}\` 还没有生效中的配置`);
} else {
  console.log(`\`${key}\` 当前值：`, current);
}

const watcher = client.watch(key);
console.log(`开始订阅 \`${key}\`，Ctrl-C 退出`);

for await (const update of watcher) {
  if (update === null) {
    console.log("配置已被删除，清掉本地缓存");
  } else if (!update.valid) {
    // 内容读到了但不可用（密文损坏、解密失败）：别拿它覆盖还在跑的旧配置
    console.warn(`新版本 ${update.version} 不可用：${update.error}`);
  } else {
    console.log(`更新到版本 ${update.version}：`);
    console.log(update.payload);
  }
}
