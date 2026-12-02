/**
 * 系统级公开设置（`public = true` 的那些键）
 *
 * 前端**一进页面就先取它**：品牌名这类东西与「你是谁」无关，登录页也要用，所以放在
 * 会话探测之前、且失败不影响任何流程（没有就让调用方拿默认值）。
 *
 * 不做缓存、不做重试：值随管理面改动而变，`no-cache` 已经保证每次都是新的；失败一次
 * 就等下次启动，犯不上为它加轮询。
 */

import type { PublicSettings } from "#/bindings";
import { API_PREFIX } from "@/infra/env";
import { getJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

/** 拉一次公开设置写进 store；失败只记「问过了」，不抛。 */
export async function loadPublicSettings(): Promise<void> {
  try {
    const payload = await getJson<PublicSettings>(`${API_PREFIX}/settings/public`);
    useRuntimeStore.getState().setPublicSettings(payload.settings);
  } catch (error) {
    if (import.meta.env.DEV) console.warn("[settings] 公开设置拉取失败，按默认值继续", error);
    useRuntimeStore.getState().setPublicSettings(null);
  }
}

/** 公开设置的值：布尔 / 数字 / 字符串（服务端的定义保证不会更复杂）。 */
export type PublicSettingValue = PublicSettings["settings"][string];

/** 读一个公开设置；`null` 表示还没取到，调用方自己决定默认值。 */
export function usePublicSetting(key: string): PublicSettingValue | null {
  return useRuntimeStore((state) => state.publicSettings?.[key] ?? null);
}

/**
 * 站名：优先用服务端的公开设置 `ui.title`，没取到就回落到 i18n 的 `app.name`。
 *
 * 两者默认值相同，所以「没配」和「配成 xdsd」看不出区别——这正是想要的：加了这个
 * 设置项不该让界面在某次请求失败时变个样子。
 */
export function useBrandName(fallback: string): string {
  const title = usePublicSetting("ui.title");
  return typeof title === "string" && title.trim() ? title.trim() : fallback;
}
