/**
 * 管理面 HTTP 客户端
 *
 * 1. 令牌在 httpOnly Cookie 里；
 * 2. 传输层异常统一折成 `HttpError`（status + code + message），调用方不必认识 axios；
 * 3. **401 只做一件事：清掉本地账号**。不弹窗、不跳转——轮询类请求失败时
 *    自动跳走会把用户正在填的表单冲掉，由页面自己决定去登录页。
 */

import axios, { type AxiosError } from "axios";

import { translate } from "@/i18n/messages";
import { API_BASE_URL } from "@/infra/env";
import { useRuntimeStore } from "@/stores/runtime";

const TIMEOUT_MS = 30_000;

export class HttpError extends Error {
  /** HTTP 状态码；传输层失败（断网/超时）为 0 */
  readonly status: number;
  readonly code: string;

  constructor(message: string, status: number, code: string) {
    super(message);
    this.name = "HttpError";
    this.status = status;
    this.code = code;
  }
}

const client = axios.create({
  baseURL: API_BASE_URL,
  timeout: TIMEOUT_MS,
  headers: { accept: "application/json" },
});

client.interceptors.response.use(
  (response) => response,
  (error: unknown) => {
    const httpError = normalizeError(error);
    // 服务端说「你没登录」时，本地那份 user 也不能再当真
    if (httpError.status === 401) useRuntimeStore.getState().expire();
    throw httpError;
  },
);

export async function getJson<T>(path: string): Promise<T> {
  const response = await client.get<T>(path);
  return response.data;
}

export async function postJson<T>(path: string, body: unknown): Promise<T> {
  const response = await client.post<T>(path, body);
  return response.data;
}

export async function putJson<T>(path: string, body: unknown): Promise<T> {
  const response = await client.put<T>(path, body);
  return response.data;
}

/**
 * 局部更新。与 `putJson` 的区别在语义：PUT 是「整份替换」，PATCH 是「只改这几个字段」。
 * 服务端按方法登记了不同的权限规则，用错方法会直接 404。
 */
export async function patchJson<T>(path: string, body: unknown): Promise<T> {
  const response = await client.patch<T>(path, body);
  return response.data;
}

/**
 * 二进制上传（头像）：请求体就是文件本身，类型由调用方指定。
 *
 * 不走 JSON + Base64：一张 200KB 的图转成 Base64 要多背 33% 的字节，服务端还得
 * 再解一次码，中间没有任何收益。
 */
export async function putBinary<T>(path: string, body: Blob, contentType: string): Promise<T> {
  const response = await client.put<T>(path, body, {
    headers: { "content-type": contentType },
  });
  return response.data;
}

/**
 * 取二进制响应（导出 CSV 用）。
 *
 * 单独一个函数而不是给 `getJson` 加参数：返回值类型是 `Blob`，与「解析成 JSON」
 * 是两条完全不同的消费路径，混在一起只会让调用方到处写类型断言。
 */
export async function getBlob(path: string): Promise<Blob> {
  const response = await client.get<Blob>(path, { responseType: "blob" });
  return response.data;
}

export async function deleteJson<T>(path: string): Promise<T> {
  const response = await client.delete<T>(path);
  return response.data;
}

/**
 * 带请求体的 DELETE。
 *
 * 只用于「删除/解除某个东西，但必须先证明是本人」的场景（当前是解绑两步验证：
 * 要口令 + 验证码）。这类请求用 POST 也能实现，但语义上是删掉一条记录，
 * 用 DELETE + body 更直白——axum 这边照常解析 JSON 体。
 */
export async function deleteWithBody<T>(path: string, body: unknown): Promise<T> {
  const response = await client.delete<T>(path, { data: body });
  return response.data;
}

/** 服务端错误体形状：`{ error: { code, message } }` */
interface ApiErrorBody {
  error?: { code?: unknown; message?: unknown };
}

function normalizeError(error: unknown): HttpError {
  if (error instanceof HttpError) return error;

  const axiosError = error as AxiosError<ApiErrorBody>;
  const response = axiosError.response;
  if (!response) {
    return new HttpError(describeTransport(axiosError), 0, axiosError.code ?? "network");
  }

  const { status, data } = response;
  // 代理/网关返回 HTML、或 axum 的 Json extractor 返回纯文本时，data 不是对象，
  // 取不到结构化错误。此时给用户一句人话，**状态码只进控制台**——
  // 把「HTTP 422」印在界面上对用户没有任何可执行信息，反而像系统故障。
  const body = data && typeof data === "object" ? data : null;
  const errorBody = body?.error;
  const fallback = translate(useRuntimeStore.getState().language, "common.requestFailed");
  if (typeof errorBody?.message !== "string") {
    console.warn(`[http] ${status} 响应没有结构化错误体：`, data);
  }
  const message = typeof errorBody?.message === "string" ? errorBody.message : fallback;
  const code = typeof errorBody?.code === "string" ? errorBody.code : `http_${status}`;

  return new HttpError(message, status, code);
}

function describeTransport(error: AxiosError): string {
  switch (error.code) {
    case "ECONNABORTED":
    case "ETIMEDOUT":
      return `管理面响应超时（${TIMEOUT_MS / 1000}s）`;
    case "ERR_CANCELED":
      return "请求已取消";
    default:
      return `无法连接管理面（${error.message}）`;
  }
}

/** 把任意 reject 值转成一句能展示给用户的话 */
export function errorMessage(error: unknown): string {
  if (error instanceof HttpError) return error.message;
  if (error instanceof Error) return error.message;
  return String(error);
}
