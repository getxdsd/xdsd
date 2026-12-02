/**
 * 配置读取与订阅。
 *
 * 「不存在」用 `null` 表达，不走异常：配置还没建是正常业务状态，不是错误。用异常
 * 表达它，调用方几乎一定会写成「catch 住所有错误然后当没配置」——那样真正的权限
 * 错误、连接错误也会被吞掉。
 *
 * 订阅里的「删除」是一条推送消息，不是「没有消息」，所以帧里用 `null` 与
 * 「流结束」区分：`for await` 结束 = 流断了，`null` = 这个 key 被删了。
 */

import { XdsdError, translateGrpcError } from "./errors.js";
import { parse } from "./yaml.js";

/** 断线后的首次重连间隔。 */
const RECONNECT_MIN_MS = 1_000;
/** 重连间隔上限。 */
const RECONNECT_MAX_MS = 30_000;

/**
 * @typedef {object} Config
 * @property {string} key
 * @property {"config" | "combined"} kind 来源：普通配置 / 组合配置（已展开）
 * @property {number} version 空间级版本（微秒时间戳）
 * @property {string} payload 规范化后的 YAML 文本
 * @property {boolean} valid 内容是否可用（密文损坏或解密失败时为 false）
 * @property {string | null} error `valid = false` 时的原因
 */

/**
 * 调一次一元 RPC 并翻译错误。
 *
 * @param {any} client
 * @param {string} method
 * @param {object} request
 * @param {import("@grpc/grpc-js").Metadata} metadata
 */
export function invoke(client, method, request, metadata) {
  return new Promise((resolve, reject) => {
    client[method](request, metadata, (err, response) => {
      if (err) reject(translateGrpcError(err));
      else resolve(response);
    });
  });
}

/**
 * 读一份配置的当前值。
 *
 * @returns {Promise<Config | null>} 不存在时为 `null`
 */
export async function get(client, key, metadata) {
  const response = await invoke(
    client,
    "get",
    { namespaceId: "", key, sinceVersion: 0 },
    metadata,
  );
  return toConfig(key, response);
}

/**
 * 读一份配置并解析成对象。
 *
 * 不存在返回 `null`；内容不可用或类型不对则抛错——这两种情况调用方必须知道，
 * 静默兜底只会让错误出现在更晚、更难查的地方。
 *
 * @returns {Promise<unknown | null>}
 */
export async function getAs(client, key, metadata) {
  const config = await get(client, key, metadata);
  if (config === null) return null;
  if (!config.valid) {
    throw new XdsdError(
      `配置 \`${key}\` 当前不可用：${config.error ?? "控制面未给出原因"}`,
      { code: "UNUSABLE" },
    );
  }
  return parse(config.payload, key);
}

/**
 * 常驻订阅。
 *
 * @returns {Watcher}
 */
export function watch(client, key, metadata) {
  return new Watcher(client, key, metadata);
}

/** 订阅句柄，实现 async iterable。 */
export class Watcher {
  /** @type {boolean} */
  #closed = false;
  /** @type {any} */
  #call = null;
  /** 上次收到的版本，断线重连时作为续传起点。 */
  #version = 0;

  constructor(client, key, metadata) {
    this.client = client;
    this.key = key;
    this.metadata = metadata;
  }

  /** 停止订阅（不注销配置，只是不再监听）。 */
  close() {
    this.#closed = true;
    this.#call?.cancel();
  }

  async *[Symbol.asyncIterator]() {
    let backoff = RECONNECT_MIN_MS;

    while (!this.#closed) {
      this.#call = this.client.watch(
        { namespaceId: "", key: this.key, sinceVersion: this.#version },
        this.metadata,
      );

      try {
        for await (const frame of this.#call) {
          const config = toConfig(this.key, frame);
          if (config !== null) this.#version = config.version;
          // 收到任何一帧都说明链路是通的，退避重置
          backoff = RECONNECT_MIN_MS;
          yield config;
        }
        // 流被对端正常关闭：当作断线，走重连
      } catch (err) {
        if (this.#closed) return;
        const translated = translateGrpcError(err);
        // 凭证错、空间没了这类错误重试不会好，直接结束，别让调用方等一个
        // 永远不会成功的循环
        if (translated.fatal) throw translated;
      }

      if (this.#closed) return;
      await sleep(backoff);
      backoff = Math.min(backoff * 2, RECONNECT_MAX_MS);
    }
  }
}

/**
 * @param {string} key
 * @param {any} response
 * @returns {Config | null}
 */
function toConfig(key, response) {
  const kind = kindOf(response.kind);
  // UNSPECIFIED = 这个 key 没有生效中的内容（从未创建，或已被删除）
  if (kind === null) return null;
  return {
    key,
    kind,
    version: response.version,
    payload: response.payload ? Buffer.from(response.payload).toString("utf8") : "",
    valid: response.valid,
    error: response.error ? response.error : null,
  };
}

/** @returns {"config" | "combined" | null} */
function kindOf(raw) {
  switch (raw) {
    case "CONFIG_KIND_CONFIG":
      return "config";
    case "CONFIG_KIND_COMBINED":
      return "combined";
    default:
      return null;
  }
}

/***
 * @param {number} ms
 */
function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}
