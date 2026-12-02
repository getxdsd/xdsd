/**
 * 实例注册与心跳。
 *
 * 心跳节奏是 TTL 的一半：留一拍余量，单次失败不至于让实例过期。**每轮只等一次**，
 * 不要在循环顶部等一次、失败分支再等一次——那样失败后的实际间隔是两者之和，
 * 超过余量，丢一拍就必然过期。
 *
 * 实例被判过期（`NOT_FOUND`）说明控制面那边已经没了（TTL 到期、进程被挂起很久、
 * 空间删了又重建）。原样重发注册即可恢复：同一个 instanceKey 是覆盖语义，天然幂等。
 */

import { hostname } from "node:os";

import { XdsdError, translateGrpcError } from "./errors.js";

/** 默认身份：`hostname-port`。端口取不到的退回纯 hostname。 */
function defaultInstanceKey(endpoint) {
  const host = hostname().replace(/[^A-Za-z0-9._-]/g, "-").slice(0, 64);
  if (!host) return "";
  const raw = String(endpoint ?? "").split(":").pop() ?? "";
  const port = /^\d+$/.test(raw.trim()) ? raw.trim() : "";
  if (!port) return host;
  const suffix = `-${port}`;
  const maxHost = 64 - suffix.length;
  return `${host.slice(0, maxHost)}${suffix}`;
}

import { invoke } from "./config.js";

/** 单拍失败后的重试间隔。 */
const RETRY_MS = 1_000;

/**
 * @typedef {object} Registration
 * @property {string} service 服务名
 * @property {string} endpoint `host:port`
 * @property {string} [healthCheckUrl] HTTP 健康检查地址，控制面据此主动探测
 * @property {number} [weight] 权重，0 按 1 处理
 * @property {string[]} [tags] 实例标签
 * @property {string} [instanceKey] 稳定身份；留空 = 服务端回落成 `host:port`
 */

/**
 * 注册一个实例并开始心跳。
 *
 * @param {any} client
 * @param {Registration} registration
 * @param {import("@grpc/grpc-js").Metadata} metadata
 * @param {{ onError?: (err: Error) => void }} [options]
 * @returns {Promise<RegistrationHandle>}
 */
export async function register(client, registration, metadata, options = {}) {
  const response = await invoke(client, "register", buildRequest(registration), metadata);
  const handle = new RegistrationHandle(client, registration, metadata, response, options);
  handle.start();
  return handle;
}

function buildRequest(registration) {
  return {
    namespace: "",
    service: registration.service,
    endpoint: registration.endpoint,
    healthCheckUrl: registration.healthCheckUrl ?? "",
    weight: registration.weight ?? 1,
    tags: registration.tags ?? [],
    // 身份必填（控制面不接受空）。默认 `hostname-port`：同机多实例靠端口区分，
    // 少了端口两边会抢同一个 Redis 键
    instanceKey:
      (registration.instanceKey ?? "").trim() || defaultInstanceKey(registration.endpoint),
  };
}

/** 已注册实例的句柄：持有心跳，负责注销。 */
export class RegistrationHandle {
  /** @type {string} */
  namespaceId;
  /** @type {string} */
  namespaceName;
  /** @type {string} */
  instanceKey;
  /** 这一轮的运行标识，每次注册重新生成；只用于事件追溯 */
  runtimeId;
  /** @type {number} */
  ttlSecs;
  /**
   * 心跳终局终止原因；`null` = 心跳仍在运行。
   *
   * 令牌吊销、参数非法这类「再试也一样」的错误会终止心跳，实例随后在 TTL 到期
   * 从控制面消失。调用方应周期性巡检：非 `null` 说明这个实例已经不在拓扑里。
   * @type {XdsdError | null}
   */
  terminated;

  #client;
  #registration;
  #metadata;
  #onError;
  #stopped = false;
  #timer = null;

  constructor(client, registration, metadata, response, options) {
    this.#client = client;
    this.#registration = registration;
    this.#metadata = metadata;
    this.#onError = options.onError;

    this.namespaceId = response.namespaceId;
    this.namespaceName = response.namespaceName;
    this.instanceKey = response.instanceKey;
    this.runtimeId = response.runtimeId;
    this.ttlSecs = response.ttlSecs;
    this.terminated = null;
  }

  /** 开始心跳。 */
  start() {
    if (this.#stopped || this.#timer !== null) return;
    this.#schedule();
  }

  /**
   * 立刻注销：从拓扑里摘掉，不等 TTL。
   *
   * 幂等——重复调用不会报错（控制面对已不存在的实例返回成功）。
   */
  async deregister() {
    this.#stop();
    await invoke(
      this.#client,
      "deregister",
      {
        namespaceId: this.namespaceId,
        service: this.#registration.service,
        instanceKey: this.instanceKey,
      },
      this.#metadata,
    );
  }

  /**
   * 停止心跳但**不注销**：实例会在 TTL 到期后自然消失。
   *
   * 进程正常退出时用 `deregister`（立刻摘除）；异常退出时本来就等于 `close`。
   */
  close() {
    this.#stop();
  }

  #stop() {
    this.#stopped = true;
    if (this.#timer !== null) {
      clearTimeout(this.#timer);
      this.#timer = null;
    }
  }

  /**
   * 终局终止心跳：记录原因、停表并通知 `onError`。实例在 TTL 到期后自然消失。
   *
   * @param {XdsdError} error
   */
  #terminate(error) {
    this.terminated = error;
    this.#stop();
    this.#onError?.(error);
  }

  #schedule() {
    const delay = Math.max(1, Math.floor((this.ttlSecs * 1000) / 2));
    this.#timer = setTimeout(() => {
      this.#timer = null;
      void this.#beat();
    }, delay);
    // 不让 SDK 的定时器拖住进程退出：业务活着的进程本来就不会退
    this.#timer.unref?.();
  }

  /** 测试专用：驱动一拍心跳（绕过定时器间隔）。 */
  __driveForTest() {
    return this.#beat();
  }

  /** 测试专用：心跳是否仍在运行（有表或未停）。 */
  isRunningForTest() {
    return !this.#stopped;
  }

  async #beat() {
    if (this.#stopped) return;

    try {
      const response = await invoke(
        this.#client,
        "heartbeat",
        {
          namespaceId: this.namespaceId,
          service: this.#registration.service,
          instanceKey: this.instanceKey,
        },
        this.#metadata,
      );
      this.ttlSecs = response.ttlSecs;
    } catch (err) {
      const translated = err instanceof XdsdError ? err : translateGrpcError(err);

      if (translated.code === "NOT_FOUND") {
        // 控制面那边没了：原样重发注册。同一个 id 是覆盖语义，不会产生第二个实例
        try {
          const response = await invoke(
            this.#client,
            "register",
            buildRequest({ ...this.#registration, instanceKey: this.instanceKey }),
            this.#metadata,
          );
          this.instanceKey = response.instanceKey;
          this.runtimeId = response.runtimeId;
          this.ttlSecs = response.ttlSecs;
        } catch (again) {
          const retryError =
            again instanceof XdsdError ? again : translateGrpcError(again);
          if (retryError.retryable) {
            // 控制面可能在重启：等一拍再走心跳流程（NOT_FOUND → 重新注册）
            this.#onError?.(retryError);
            await sleep(RETRY_MS);
          } else {
            // 令牌吊销、参数非法、空间不存在：重试不会好，停下并告知
            this.#terminate(retryError);
            return;
          }
        }
      } else if (translated.retryable) {
        // TTL 余量够丢一拍，等一下再试
        await sleep(RETRY_MS);
      } else {
        // 凭证错、参数错：重试不会好，停下并告知
        this.#terminate(translated);
        return;
      }
    }

    if (!this.#stopped) this.#schedule();
  }
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}
