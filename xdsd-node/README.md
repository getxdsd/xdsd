# @xdsd/sdk

> **Beta（0.x）**：当前版本处于 0.x 阶段，接口、配置与资源命名可能发生不兼容变更；请勿直接用于关键生产环境，升级前请备份并阅读 release notes。

xdsd 的 Node.js 客户端：把进程注册到控制面（数据面据此转发），以及读取控制面下发的配置。

```sh
npm install @xdsd/sdk
```

需要 Node 20+。

## 注册实例

```js
import { Client } from "@xdsd/sdk";

// 端口必须先能接受流量：注册成功的那一刻起，数据面就可能把请求导过来
const client = await Client.connect("http://127.0.0.1:15000");

const handle = await client.register({
  service: "orders",
  endpoint: "10.0.0.1:8080",
  // 实例身份，必填。不写时取 `hostname-port`（容器里 hostname 就是 Pod 名，
  // 端口用来区分同机多实例）；取不到会注册失败，这时要显式给。
  // 控制面只保留它的 12 位 sha256，返回的 handle.instanceKey 是那个 hash：
  // 心跳与注销用它，原文不进任何存储
  instanceKey: "orders-7d8f9b6c4d-x2k9p",
  // 控制面据此主动探测；结果只用于展示，不参与流量判定
  healthCheckUrl: "http://10.0.0.1:8080/healthz",
  tags: ["zone=a"],
});

// 正常退出时立刻摘除
process.on("SIGTERM", async () => {
  await handle.deregister();
  client.close();
});
```

心跳由 SDK 维护（间隔为 TTL 的一半）。实例被控制面判过期时（例如进程被挂起很久），
SDK 会自动重新注册；`onError` 只在凭证错这类重试无用的错误上触发：

```js
const handle = await client.register(
  { service: "orders", endpoint: "10.0.0.1:8080" },
  { onError: (err) => console.error("注册失效", err.code, err.message) },
);
```

`handle.close()` 只停心跳**不注销**，实例会在 TTL 到期后自然消失——等价于进程崩溃时的效果。

## 准入约束

空间可以配置 selector 作为注册准入约束，例如 `version=v1`。注册时把对应标签放进 `tags`：

```js
const handle = await register(client, {
  service: "orders",
  endpoint: "10.0.0.1:8080",
  tags: ["version=v1"],
});
```

`Client.connect()` 的 `Join` 探活不带 service/tags，不触发 selector 校验；真正的 `register` 会校验。标签不满足时服务端返回 `INVALID_ARGUMENT`，SDK 视为不可重试。

> 标签由客户端自报，selector 用于防误配置/版本入错空间，不是身份鉴权；身份仍由数据面令牌保证。

## 读配置

```js
// 不存在返回 null，不抛错：配置还没建是正常状态
const config = await client.get("app");
if (config) console.log(config.version, config.payload);

// 按类型读；内容不可用（密文损坏、解密失败）抛错，而不是返回空
const app = await client.getAs("app");
if (app === null) console.log("还没建");
```

```js
// 常驻订阅：首帧是当前值，之后仅在内容变化时推送
for await (const update of client.watch("app")) {
  if (update === null) {
    clear(); // 这个 key 被删除了，清掉本地缓存
  } else if (update.valid) {
    apply(update.payload);
  }
}
```

订阅内部处理断线重连（1s → 30s 退避）与续传：重连时把上次的 `version` 带回去，
相同的首帧会被跳过。凭证错、空间不存在这类错误会直接结束迭代，不会无限重试。

## 令牌

数据面开启鉴权时，令牌从两个来源之一读取：

| 来源 | 说明 |
|---|---|
| `XDSD_TOKEN` | 环境变量，优先 |
| `XDSD_TOKEN_FILE` | 文件路径，适合从挂载的 Secret 读 |

也可以在 `Client.connect` 的 options 里显式给 `token` / `tokenFile`。令牌不会出现在
日志与错误信息里，也不通过命令行参数传（`ps` 可见）。

## 错误

所有失败都是 `XdsdError`，带两个判断位：

```js
import { XdsdError } from "@xdsd/sdk";

try {
  await client.get("app");
} catch (err) {
  if (!(err instanceof XdsdError)) throw err;
  if (err.fatal) {
    // 凭证错、参数错、资源不存在：重试没有意义
  } else if (err.retryable) {
    // 网络抖动、对端重启：退避后重试是对的
  }
}
```

## 概念说明

请求里不填「空间」：归属由令牌决定，或落到默认空间。连上之后
`client.namespaceId` / `client.namespaceName` 能看到自己落在哪——排障时第一个要问的
就是这个，但业务代码不需要为它写分支。

## 协议文件

包内自带 `proto/`，运行时不需要调用方仓库里的协议文件。在本仓库开发时改了协议要重跑：

```sh
npm run sync-proto
```

许可：MIT OR Apache-2.0
