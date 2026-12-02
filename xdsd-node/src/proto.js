/**
 * gRPC 客户端的单点构造。
 *
 * 两个服务（Config / Registry）共用一条 channel：它们指向同一个控制面，开两条连接
 * 只会多一份 TCP 与 HTTP/2 握手。channel 本身支持并发多路复用。
 */

import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import * as grpc from "@grpc/grpc-js";
import * as protoLoader from "@grpc/proto-loader";

const here = dirname(fileURLToPath(import.meta.url));
const PROTO_ROOT = join(here, "..", "proto");

/**
 * `longs: Number` 而不是 String。
 *
 * 版本号是微秒时间戳（约 1.7e15），远小于 `Number.MAX_SAFE_INTEGER`（9e15），
 * 用 number 简单且不会丢精度。真到 2255 年才需要改成 BigInt。
 */
const LOADER_OPTIONS = {
  keepCase: false,
  longs: Number,
  enums: String,
  defaults: true,
  oneofs: true,
};

function load(file) {
  const definition = protoLoader.loadSync(join(PROTO_ROOT, file), LOADER_OPTIONS);
  return grpc.loadPackageDefinition(definition);
}

/** 惰性加载：没用到配置的调用方不该为它付解析成本。 */
let configCtor;
let registryCtor;

export function configClient(address, credentials, options) {
  if (!configCtor) {
    configCtor = load("config/v1/config.proto").xdsd.config.v1.Config;
  }
  return new configCtor(address, credentials, options);
}

export function registryClient(address, credentials, options) {
  if (!registryCtor) {
    registryCtor = load("registry/v1/registry.proto").xdsd.registry.v1.Registry;
  }
  return new registryCtor(address, credentials, options);
}

export { grpc };
