import assert from "node:assert/strict";
import { test } from "node:test";

import { Client, XdsdError } from "../src/index.js";
import { RegistrationHandle } from "../src/registry.js";
import { readToken } from "../src/token.js";
import { translateGrpcError } from "../src/errors.js";
import { grpc } from "../src/proto.js";

/** 令牌只从环境变量或文件读，绝不从 argv 读（`ps` 可见）。 */
test("token 从显式参数读取", () => {
  assert.equal(readToken({ token: " abc " }), "abc");
});

test("token 回落到环境变量", () => {
  const saved = process.env.XDSD_TOKEN;
  process.env.XDSD_TOKEN = "env-token";
  try {
    assert.equal(readToken({}), "env-token");
    // 显式参数优先于环境变量
    assert.equal(readToken({ token: "explicit" }), "explicit");
  } finally {
    if (saved === undefined) delete process.env.XDSD_TOKEN;
    else process.env.XDSD_TOKEN = saved;
  }
});

test("没有令牌时返回 null 而不是空串", () => {
  const saved = process.env.XDSD_TOKEN;
  delete process.env.XDSD_TOKEN;
  try {
    assert.equal(readToken({}), null);
  } finally {
    if (saved !== undefined) process.env.XDSD_TOKEN = saved;
  }
});

/** 「该不该重试」是调用方最需要知道的一件事，分类错了会写成死循环或一失败就放弃。 */
test("瞬时错误可重试", () => {
  for (const code of [grpc.status.UNAVAILABLE, grpc.status.DEADLINE_EXCEEDED]) {
    const err = translateGrpcError({ code, details: "down" });
    assert.equal(err.retryable, true, err.code);
    assert.equal(err.fatal, false, err.code);
  }
});

test("凭证与参数错误是致命的", () => {
  for (const code of [
    grpc.status.UNAUTHENTICATED,
    grpc.status.PERMISSION_DENIED,
    grpc.status.INVALID_ARGUMENT,
  ]) {
    const err = translateGrpcError({ code, details: "nope" });
    assert.equal(err.fatal, true, err.code);
    assert.equal(err.retryable, false, err.code);
  }
});

test("未知状态码不冒充分类", () => {
  const err = translateGrpcError({ code: 999, details: "weird" });
  assert.equal(err.code, "UNKNOWN");
  assert.equal(err.retryable, false);
  assert.equal(err.fatal, false);
});

/** 地址写错要在构造时就炸，而不是等第一次 RPC 才发现。 */
test("非 http(s) 地址直接拒绝", () => {
  assert.throws(() => new Client("127.0.0.1:15000"), XdsdError);
  assert.throws(() => new Client("grpc://127.0.0.1:15000"), XdsdError);
});

test("http 地址能构造客户端，且不因缺令牌而报错", () => {
  const client = new Client("http://127.0.0.1:15000");
  assert.equal(client.namespaceId, "");
  client.close();
});

test("包名与版本可用", async () => {
  const mod = await import("../src/index.js");
  assert.match(mod.name, /xdsd/);
  assert.match(mod.version, /^\d+\.\d+\.\d+/);

  const handle = new RegistrationHandle(fakeClient(), {}, {}, response(), {});
  assert.equal(handle.terminated, null);
});

/** 心跳终局处理的口径：fatal 停下并上报，暂时错误继续走自愈路径。 */
test("re-register 遇 fatal 错误时终止心跳并记录原因", async () => {
  const heartbeatErr = grpcError(grpc.status.NOT_FOUND, "gone");
  const registerErr = grpcError(grpc.status.UNAUTHENTICATED, "revoked");
  const errors = [];
  const client = fakeClient({ heartbeat: heartbeatErr, register: registerErr });

  const handle = new RegistrationHandle(client, { service: "svc" }, {}, response(), {
    onError: (err) => errors.push(err),
  });
  await driveOneBeat(handle);

  assert.equal(handle.terminated?.code, "UNAUTHENTICATED", "终止原因应可巡检");
  assert.equal(errors.length, 1, "onError 应收到一次终局通知");
  assert.equal(errors[0].fatal, true);
  // 停止后不再有定时器：调用方不处理的话，实例随 TTL 自然消失，而不是刷 RPC
  assert.equal(handle.isRunningForTest(), false);
});

test("re-register 遇暂时错误（控制面重启中）继续重试", async () => {
  const heartbeatErr = grpcError(grpc.status.NOT_FOUND, "gone");
  const registerErr = grpcError(grpc.status.UNAVAILABLE, "down");
  const client = fakeClient({ heartbeat: heartbeatErr, register: registerErr });

  const handle = new RegistrationHandle(client, { service: "svc" }, {}, response(), {});
  await driveOneBeat(handle);

  assert.equal(handle.terminated, null, "暂时错误不该终止心跳");
  assert.equal(handle.isRunningForTest(), true);
});

test("心跳 fatal 错误（非 NOT_FOUND）终止心跳", async () => {
  const heartbeatErr = grpcError(grpc.status.PERMISSION_DENIED, "denied");
  const errors = [];
  const client = fakeClient({ heartbeat: heartbeatErr });

  const handle = new RegistrationHandle(client, { service: "svc" }, {}, response(), {
    onError: (err) => errors.push(err),
  });
  await driveOneBeat(handle);

  assert.equal(handle.terminated?.code, "PERMISSION_DENIED");
  assert.equal(errors.length, 1);
});

function grpcError(code, details) {
  return { code, details };
}

function response() {
  return { namespaceId: "ns", namespaceName: "n", instanceKey: "i", runtimeId: "r", ttlSecs: 2 };
}

/**
 * 假 client：`methods` 里的错误/返回按方法名生效，未配置的方法成功。
 * 兼容 `invoke` 的回调式调用。
 */
function fakeClient(methods = {}) {
  return new Proxy(
    {},
    {
      get(_target, method) {
        return (request, _metadata, callback) => {
          const entry = methods[method];
          if (entry && typeof entry === "object" && "code" in entry) {
            callback(entry);
          } else if (typeof entry === "function") {
            callback(null, entry(request));
          } else {
            callback(null, {});
          }
        };
      },
    },
  );
}

/**
 * 驱动一拍心跳（绕过真实定时器间隔），返回该拍结束后的 Promise。
 *
 * `#beat` 是私有方法：测试里通过暴露的 `__driveForTest` 触发。
 */
async function driveOneBeat(handle) {
  return handle.__driveForTest();
}
