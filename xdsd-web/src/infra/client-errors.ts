/**
 * 前端错误上报
 *
 * 只报「哪一类错误、在哪个页面」，**不报错误正文**：消息里经常带用户输入、
 * 配置片段甚至令牌，收进监控系统就是自己造一个泄露面。类型名（`TypeError`）
 * 加上当前路由，已经够判断「是不是这次发布把某个页面搞坏了」。
 *
 * 三条自我约束：
 * - **登录后才报**：未登录时上报只会堆一堆 401，对排障没帮助；
 * - **同一条只报一次（5 分钟窗口）**：一个坏掉的渲染循环会疯狂抛错，去重比限速更有效；
 * - **每次加载最多 20 条**：兜底，防止死循环把浏览器和服务器一起拖住。
 *
 * 服务端还有一层每分钟 60 条的限速，两层都不可省：前端可能被绕过，服务端无法分辨
 * 「真炸了」和「恶意刷」。
 */

import { API_BASE_URL } from "@/infra/env";
import { useRuntimeStore } from "@/stores/runtime";

/** 同一份错误在这个窗口内只报一次（毫秒） */
const DEDUPE_WINDOW_MS = 5 * 60 * 1000;

/** 单次页面加载最多上报多少条 */
const MAX_PER_LOAD = 20;

/** 已经报过的错误：`kind:name:route` → 上次上报时刻 */
const reported = new Map<string, number>();

let sent = 0;
let installed = false;

interface Report {
  kind: "error" | "rejection" | "boundary";
  name: string;
  route: string;
}

/**
 * 安装全局监听（应用启动调用一次；重复调用无副作用）。
 *
 * 用 `fetch` 而不是 `postJson`：上报本身失败不能再触发一次错误处理，
 * 而且这里不需要任何错误分类、重试或 UI 反馈。
 */
export function installClientErrorReporting(): void {
  if (installed) return;
  installed = true;

  window.addEventListener("error", (event) => {
    // 资源加载失败（img/script）也走 error 事件，但没有 error 对象，忽略
    const name = event.error instanceof Error ? event.error.name : "ResourceError";
    report({ kind: "error", name, route: currentRoute() });
  });

  window.addEventListener("unhandledrejection", (event) => {
    const reason = event.reason;
    const name =
      reason instanceof Error ? reason.name : typeof reason === "string" ? "rejection" : "unknown";
    report({ kind: "rejection", name, route: currentRoute() });
  });
}

/** 供 ErrorBoundary 之类主动报一次 */
export function reportClientError(name: string): void {
  report({ kind: "boundary", name, route: currentRoute() });
}

function report(input: Report): void {
  if (!installed) return;
  // 未登录不报：服务端会 401，除了浪费请求没有任何信息量
  if (useRuntimeStore.getState().user === null) return;
  if (sent >= MAX_PER_LOAD) return;

  const key = `${input.kind}:${input.name}:${input.route}`;
  const now = Date.now();
  const last = reported.get(key);
  if (last !== undefined && now - last < DEDUPE_WINDOW_MS) return;
  reported.set(key, now);
  sent += 1;

  void fetch(`${API_BASE_URL}/api/v1/client-events`, {
    method: "POST",
    credentials: "same-origin",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(input),
  }).catch(() => {
    // 上报失败就丢掉：它本身不该成为新的错误源
  });
}

/** 当前页面路径（不含查询串与 hash）：带上它们会让同一页变成几十个不同的键 */
function currentRoute(): string {
  return window.location.pathname.slice(0, 80);
}
