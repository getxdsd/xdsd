/**
 * xdsd 客户端 SDK（Node.js）。
 *
 * 两件事：注册实例（让数据面知道往哪转发）与读取配置（业务参数）。
 *
 * ```js
 * import { Client } from "@xdsd/sdk";
 *
 * const client = await Client.connect("http://127.0.0.1:15000");
 *
 * const handle = await client.register({ service: "orders", endpoint: "10.0.0.1:8080" });
 * handle.close();     // 等 TTL 过期；要立刻摘除用 await handle.deregister()
 *
 * const app = await client.getAs("app");       // null = 还没建
 * for await (const update of client.watch("app")) {
 *   if (update === null) console.log("已删除"); else apply(update);
 * }
 * ```
 *
 * 「组 / 空间」这个概念不往业务侧暴露：请求里不填空间，归属由令牌决定。连上之后
 * `client.namespaceId` / `namespaceName` 能看到自己落在哪——排障第一问是这个，
 * 但不该让业务代码为它写分支。
 */

import { grpc, configClient, registryClient } from "./proto.js";
import { readToken } from "./token.js";
import { get, getAs, watch, invoke } from "./config.js";
import { register } from "./registry.js";
import { XdsdError, translateGrpcError } from "./errors.js";

/** 包名。 */
export const name = "@xdsd/sdk";
/** 版本号，与 package.json 保持一致。 */
export const version = "0.1.0";

export { XdsdError };
export { Watcher } from "./config.js";
export { RegistrationHandle } from "./registry.js";

/**
 * @typedef {object} ClientOptions
 * @property {string} [token] 数据面令牌；默认读 `XDSD_TOKEN`
 * @property {string} [tokenFile] 令牌文件；默认读 `XDSD_TOKEN_FILE`
 * @property {boolean} [tls] 是否走 TLS；默认按 URL 的 scheme 判断
 * @property {string} [ca] PEM 内容，校验服务端证书
 */

/** 客户端。一个进程通常只需要一个。 */
export class Client {
  /** 空间 ID：注册、心跳、注销都凭它。 */
  namespaceId = "";
  /** 空间名称，仅用于展示与日志。 */
  namespaceName = "";

  #address;
  #metadata;
  #config;
  #registry;

  /**
   * 连接控制面并完成「入网」。
   *
   * 连接时就调一次 `Join`：凭证不对、空间不存在这类问题在这里暴露，而不是等到
   * 第一次注册时业务代码才发现。
   *
   * @param {string} url 形如 `http://127.0.0.1:15000`
   * @param {ClientOptions} [options]
   * @returns {Promise<Client>}
   */
  static async connect(url, options = {}) {
    const client = new Client(url, options);
    await client.#join();
    return client;
  }

  constructor(url, options = {}) {
    let parsed;
    try {
      parsed = new URL(url);
    } catch (err) {
      // 把 URL 解析异常也收成 SDK 自己的错误：调用方 catch 一种类型就够
      throw new XdsdError(`地址无法解析：\`${url}\``, {
        code: "INVALID_ARGUMENT",
        fatal: true,
        cause: err,
      });
    }
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      throw new XdsdError(`地址必须是 http(s)://，收到 \`${url}\``, {
        code: "INVALID_ARGUMENT",
        fatal: true,
      });
    }

    // gRPC 的 target 不带 scheme，只认 host:port
    this.#address = parsed.host;
    const useTls = options.tls ?? parsed.protocol === "https:";
    const credentials = useTls
      ? grpc.credentials.createSsl(options.ca ? Buffer.from(options.ca) : undefined)
      : grpc.credentials.createInsecure();

    this.#metadata = new grpc.Metadata();
    const token = readToken(options);
    if (token) this.#metadata.set("x-xdsd-token", token);

    // 客户端不做负载均衡（那是数据面的事），这里只需要一条稳定连接
    const channelOptions = {
      "grpc.keepalive_time_ms": 30_000,
      "grpc.keepalive_timeout_ms": 10_000,
    };
    this.#config = configClient(this.#address, credentials, channelOptions);
    this.#registry = registryClient(this.#address, credentials, channelOptions);
  }

  async #join() {
    try {
      const response = await invoke(
        this.#registry,
        "join",
        { namespace: "", service: "", tags: [] },
        this.#metadata,
      );
      this.namespaceId = response.namespaceId;
      this.namespaceName = response.namespaceName;
    } catch (err) {
      const translated = err instanceof XdsdError ? err : translateGrpcError(err);
      throw new XdsdError(`连接控制面失败：${translated.message}`, {
        code: translated.code,
        retryable: translated.retryable,
        fatal: translated.fatal,
        cause: err,
      });
    }
  }

  /**
   * 读一份配置。
   * @returns {Promise<import("./config.js").Config | null>} 不存在为 `null`
   */
  get(key) {
    return get(this.#config, key, this.#metadata);
  }

  /**
   * 读一份配置并解析成对象。
   * @returns {Promise<unknown | null>} 不存在为 `null`
   */
  getAs(key) {
    return getAs(this.#config, key, this.#metadata);
  }

  /**
   * 常驻订阅。返回的对象可以直接 `for await`。
   *
   * 帧为 `null` 表示该 key 被删除（清掉本地缓存），不是「没有消息」。
   */
  watch(key) {
    return watch(this.#config, key, this.#metadata);
  }

  /**
   * 注册实例并开始心跳。
   *
   * 调用前必须已经能接受流量（端口在监听）：注册成功的那一刻起，数据面就可能把
   * 请求导过来。
   *
   * @param {import("./registry.js").Registration} registration
   * @param {{ onError?: (err: Error) => void }} [options]
   */
  register(registration, options) {
    return register(this.#registry, registration, this.#metadata, options);
  }

  /** 关闭连接。不注销已注册的实例——让它们的 TTL 自然到期。 */
  close() {
    this.#config.close();
    this.#registry.close();
  }
}
