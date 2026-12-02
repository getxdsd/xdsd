/**
 * 错误语义。
 *
 * 调用方最需要知道的一件事是「该不该重试」。把 gRPC 的 status code 原样抛出去，
 * 每个调用点都要自己写一遍映射，迟早写错——所以在这里分好类：
 *
 * - `retryable`：网络抖动、对端重启、限流。退避重试是对的。
 * - `fatal`：凭证不对、参数非法、资源不存在。重试只是浪费，还可能把账号试锁。
 *
 * 两个都不成立的（比如「内容解析失败」）既不可重试也不算致命，调用方自己判断。
 */

import { grpc } from "./proto.js";

export class XdsdError extends Error {
  /**
   * @param {string} message
   * @param {{ code?: string, retryable?: boolean, fatal?: boolean, cause?: unknown }} [details]
   */
  constructor(message, details = {}) {
    super(message, details.cause === undefined ? undefined : { cause: details.cause });
    this.name = "XdsdError";
    /** gRPC 方法名，例如 `xdsd.registry.v1.Registry/Register`。 */
    this.code = details.code ?? "UNKNOWN";
    this.retryable = details.retryable ?? false;
    this.fatal = details.fatal ?? false;
  }
}

/** 这几个重试有用：对端不可达、超时、被限流。 */
const RETRYABLE = new Set([
  "UNAVAILABLE",
  "DEADLINE_EXCEEDED",
  "RESOURCE_EXHAUSTED",
  "ABORTED",
  "INTERNAL",
]);

/** 这几个重试有害：凭证错、参数错、资源没了。 */
const FATAL = new Set([
  "UNAUTHENTICATED",
  "PERMISSION_DENIED",
  "INVALID_ARGUMENT",
  "FAILED_PRECONDITION",
  "NOT_FOUND",
]);

/**
 * 把 gRPC 调用错误翻译成 [`XdsdError`]。
 *
 * @param {unknown} err
 * @returns {XdsdError}
 */
export function translateGrpcError(err) {
  const name = grpcName(err);
  return new XdsdError(grpcMessage(err, name), {
    code: name,
    retryable: RETRYABLE.has(name),
    fatal: FATAL.has(name),
    cause: err,
  });
}

function grpcName(err) {
  const code = /** @type {{ code?: number }} */ (err ?? {}).code;
  if (typeof code === "number") {
    const entry = Object.entries(grpc.status).find(([, value]) => value === code);
    if (entry) return entry[0];
  }
  return "UNKNOWN";
}

function grpcMessage(err, name) {
  const message = /** @type {{ details?: string, message?: string }} */ (err ?? {});
  return message.details || message.message || `${name}`;
}
