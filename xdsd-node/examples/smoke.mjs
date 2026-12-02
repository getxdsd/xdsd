/**
 * 冒烟：连上真实控制面，走一遍「入网 → 读配置 → 注册 → 注销」。
 *
 * 不写进 `npm test`——它依赖一个已经跑着的控制面，单元测试不该有这种前提。
 *
 * ```sh
 * node examples/smoke.mjs http://127.0.0.1:15000
 * ```
 */

import { Client } from "../src/index.js";

const url = process.argv[2] ?? "http://127.0.0.1:15000";

const client = await Client.connect(url);
console.log(`入网成功：${client.namespaceName}（${client.namespaceId}）`);

// 不存在的 key 返回 null，不是异常
const missing = await client.get("definitely-not-there");
console.log(`不存在的配置：${missing === null ? "null ✓" : `意外拿到 ${JSON.stringify(missing)}`}`);

const handle = await client.register({
  service: "smoke",
  endpoint: "10.9.9.9:8080",
  instanceKey: `smoke-${process.pid}`,
  tags: ["smoke"],
});
console.log(`注册成功：${handle.instanceId}（TTL ${handle.ttlSecs}s）`);

await handle.deregister();
console.log("已注销");

client.close();
