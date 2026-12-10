/**
 * 变更推送通道（`GET /api/ws`）
 */

import type { WsTicketView } from "#/bindings";
import { API_PREFIX } from "@/infra/env";
import { getJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

/** 一条消息的外壳：`type` 决定 `data` 的形状 */
export interface Frame {
  type: string;
  data?: unknown;
}

const MIN_DELAY_MS = 1_000;
const MAX_DELAY_MS = 30_000;
/** 抖动幅度：实际等待 = 基准 × [0.7, 1.3)，避免同类客户端同时重连 */
const JITTER = 0.3;

type Listener = (frame: Frame) => void;

let socket: WebSocket | null = null;
/** 期望保持连接（用户已登录）：为 false 时任何回调都不再重连 */
let wanted = false;
let attempt = 0;
let timer: number | null = null;
// 连接代次：每次 `connect` 自增，`stopWs` 也自增。等在票据上的旧 `connect`
// 回来时对不上号就直接退出，避免登出→登录之间留下第二条连接
let generation = 0;
const listeners = new Set<Listener>();

/** 订阅服务端消息；返回取消订阅的函数。不认识的 `type` 由调用方自己筛。 */
export function onFrame(listener: Listener): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** 开始保持连接（登录后调用；重复调用无副作用）。 */
export function startWs(): void {
  if (wanted) return;
  wanted = true;
  attempt = 0;
  void connect();
}

/** 主动断开并停止重连（登出、会话失效时调用）。 */
export function stopWs(): void {
  wanted = false;
  attempt = 0;
  generation += 1;
  if (timer !== null) {
    window.clearTimeout(timer);
    timer = null;
  }
  const current = socket;
  socket = null;
  // 1000 = 正常关闭；服务端会先发关闭帧，这里只是把本地状态收干净
  current?.close(1000, "client stopped");
}

function endpoint(): string {
  const scheme = window.location.protocol === "https:" ? "wss" : "ws";
  return `${scheme}://${window.location.host}/api/ws`;
}

async function connect(): Promise<void> {
  const gen = ++generation;
  const ticket = await acquireTicket();
  // 等票的这几百毫秒里可能已经登出/主动停了，也可能又开了一轮连接
  if (gen !== generation || !wanted) return;
  if (!ticket) {
    // 拿不到票通常是会话已经失效：`schedule()` 会看 `store.user` 决定还要不要再试
    schedule();
    return;
  }

  const next = new WebSocket(`${endpoint()}?ticket=${encodeURIComponent(ticket)}`);
  socket = next;

  next.onopen = () => {
    attempt = 0;
    if (import.meta.env.DEV) console.debug("[ws] connected");
  };

  next.onmessage = (event) => {
    if (typeof event.data !== "string") return;
    let frame: Frame;
    try {
      frame = JSON.parse(event.data) as Frame;
    } catch {
      if (import.meta.env.DEV) console.warn("[ws] 收到非 JSON 消息，忽略");
      return;
    }
    if (typeof frame?.type !== "string") return;
    for (const listener of listeners) listener(frame);
  };

  // `onerror` 之后浏览器必然会调 `onclose`，重连只在 `onclose` 里安排一次
  next.onerror = () => {};
  next.onclose = () => {
    if (socket === next) socket = null;
    // 被更新的一代取代的连接关闭时不该安排重连，否则会多出一条并行的连接
    if (gen === generation) schedule();
  };
}

/** 优先用会话里带来的那张；过期或没有就现换一张。 */
async function acquireTicket(): Promise<string | null> {
  const cached = useRuntimeStore.getState().usableWsTicket();
  if (cached) return cached;
  try {
    const fresh = await getJson<WsTicketView>(`${API_PREFIX}/auth/ws-ticket`);
    useRuntimeStore.getState().setWsTicket(fresh);
    return fresh.ticket;
  } catch {
    // 401 由拦截器统一清会话；其它错误按「这次连不上」处理，交给退避重试
    return null;
  }
}

function schedule(): void {
  if (!wanted || timer !== null) return;
  // 会话已经没了（登出、被踢）：不要再拿死 Cookie 去撞 401
  if (!useRuntimeStore.getState().user) {
    wanted = false;
    return;
  }
  const base = Math.min(MAX_DELAY_MS, MIN_DELAY_MS * 2 ** attempt);
  attempt += 1;
  const delay = Math.round(base * (1 - JITTER + Math.random() * JITTER * 2));
  timer = window.setTimeout(() => {
    timer = null;
    if (wanted) void connect();
  }, delay);
}
