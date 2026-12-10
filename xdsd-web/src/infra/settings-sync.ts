/**
 * 设置变更的全局同步
 *
 * 服务端只推一句 `settings.changed`（见后端 `ws::Events::publish_debounced`），
 * 不告诉我们改了什么——各端自己重读。这件事天然是**全局**的：
 *
 * - 站名这类公开设置在任何页面都可能在显示，缓存要跟着换；
 * - 设置页要重读列表。
 *
 * 所以订阅在应用启动时注册一次（`main.tsx`），**不挂在某个页面上**：页面挂载与
 * 卸载只是「这一刻要不要显示」，不影响「这个信号有没有人听」。页面想跟着刷新，
 * 订阅 [`onSettingsChanged`] 即可，自己不必认识 ws 协议。
 */

import { loadPublicSettings } from "@/infra/public-settings";
import { onFrame } from "@/infra/ws";

type Listener = () => void;

const listeners = new Set<Listener>();
let started = false;

/** 应用启动时调用一次（幂等）：把服务端信号接到本地扇出上。 */
export function startSettingsSync(): void {
  if (started) return;
  started = true;
  onFrame((frame) => {
    if (frame.type !== "settings.changed") return;
    // 公开设置（站名）与登录无关，先无条件刷一次；页面级的重读由各自的订阅负责
    void loadPublicSettings();
    for (const listener of listeners) listener();
  });
}

/**
 * 订阅「设置变了」。返回取消订阅的函数。
 *
 * 只表示「该重读了」，不带任何变更内容——想拿最新值就自己请求。
 */
export function onSettingsChanged(listener: Listener): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}
