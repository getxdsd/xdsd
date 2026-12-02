/** 一份配置的当前值。 */
export interface Config {
  key: string;
  /** 来源：普通配置，或已展开的组合配置。 */
  kind: "config" | "combined";
  /** 空间级版本，微秒时间戳。 */
  version: number;
  /** 规范化后的 YAML 文本。 */
  payload: string;
  /** 内容是否可用；密文损坏或解密失败时为 false。 */
  valid: boolean;
  /** `valid === false` 时的原因。 */
  error: string | null;
}

export interface ClientOptions {
  /** 数据面令牌；默认读 `XDSD_TOKEN`。 */
  token?: string;
  /** 令牌文件；默认读 `XDSD_TOKEN_FILE`。 */
  tokenFile?: string;
  /** 是否走 TLS；默认按 URL 的 scheme 判断。 */
  tls?: boolean;
  /** PEM 内容，用于校验服务端证书。 */
  ca?: string;
}

export interface Registration {
  service: string;
  /** `host:port`。 */
  endpoint: string;
  /** HTTP 健康检查地址；控制面据此主动探测，结果只用于展示。 */
  healthCheckUrl?: string;
  /** 权重，0 按 1 处理。 */
  weight?: number;
  /** 实例标签，策略选择器的匹配依据。 */
  tags?: string[];
  /** 实例 ID；留空由服务端生成（推荐）。 */
  instanceId?: string;
  /** 稳定身份（Pod 名 / hostname）；留空由服务端回落成 `endpoint`。 */
  instanceKey?: string;
}

/**
 * SDK 的统一错误类型。
 *
 * `retryable` / `fatal` 由 gRPC 状态码推出：前者适合退避重试，后者重试只会浪费。
 */
export declare class XdsdError extends Error {
  code: string;
  retryable: boolean;
  fatal: boolean;
}

/** 常驻订阅。可以直接 `for await`，帧为 `null` 表示该 key 被删除。 */
export declare class Watcher implements AsyncIterable<Config | null> {
  /** 停止订阅（不删除配置）。 */
  close(): void;
  [Symbol.asyncIterator](): AsyncIterator<Config | null>;
}

/** 已注册实例的句柄。 */
export declare class RegistrationHandle {
  namespaceId: string;
  namespaceName: string;
  instanceId: string;
  ttlSecs: number;
  /** 开始心跳（`register` 返回前已自动开始）。 */
  start(): void;
  /** 立刻摘除，不等 TTL。幂等。 */
  deregister(): Promise<void>;
  /** 停止心跳但不注销：实例会在 TTL 到期后自然消失。 */
  close(): void;
}

export declare class Client {
  /** 空间 ID：注册、心跳、注销都凭它。 */
  namespaceId: string;
  /** 空间名称，仅用于展示。 */
  namespaceName: string;

  /** 连接控制面并完成入网。凭证或空间有问题会在这一步暴露。 */
  static connect(url: string, options?: ClientOptions): Promise<Client>;

  /** 读一份配置；不存在返回 `null`。 */
  get(key: string): Promise<Config | null>;

  /** 读一份配置并解析成对象；不存在返回 `null`，内容不可用则抛错。 */
  getAs<T = unknown>(key: string): Promise<T | null>;

  /** 常驻订阅。 */
  watch(key: string): Watcher;

  /** 注册实例并开始心跳。调用前应确保端口已在监听。 */
  register(
    registration: Registration,
    options?: { onError?: (err: Error) => void },
  ): Promise<RegistrationHandle>;

  /** 关闭连接。不注销已注册的实例。 */
  close(): void;
}

export declare const name: string;
export declare const version: string;
