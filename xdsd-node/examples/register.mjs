/**
 * 注册一个实例，收到 SIGINT / SIGTERM 时优雅摘除。
 *
 * ```sh
 * XDSD_TOKEN=... node examples/register.mjs http://127.0.0.1:15000 orders 10.0.0.1:8080
 * ```
 */

import { Client } from "../src/index.js";

const [url = "http://127.0.0.1:15000", service = "orders", endpoint = "127.0.0.1:8080"] =
  process.argv.slice(2);

const client = await Client.connect(url);
console.log(`落在空间 ${client.namespaceName}（${client.namespaceId}）`);

const handle = await client.register(
  {
    service,
    endpoint,
    // 稳定身份：重启前后算同一个实例。留空则由服务端回落成 endpoint
    instanceKey: `${service}-${process.pid}`,
    tags: ["demo=1"],
  },
  {
    onError: (err) => {
      // 走到这里说明重试也不会好了（凭证错、空间被删），该让进程退出
      console.error(`注册失效：${err.code} ${err.message}`);
      process.exitCode = 1;
    },
  },
);

console.log(`已注册 ${handle.instanceId}，TTL ${handle.ttlSecs}s`);

let closing = false;
for (const signal of ["SIGINT", "SIGTERM"]) {
  process.on(signal, async () => {
    if (closing) return;
    closing = true;
    console.log(`收到 ${signal}，摘除实例`);
    await handle.deregister();
    client.close();
  });
}

// 业务主循环放这里；这里只是挂住进程
await new Promise(() => {});
