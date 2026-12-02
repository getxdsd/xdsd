/**
 * 会话刷新
 *
 * 权限、偏好、头像都是随会话下发的，而它们可能被别人或别的设备改。切分组是天然的
 * 检查点：换个分组就顺手重问一次会话，把本地快照纠到最新；失败就沿用旧的，
 * 不打断操作——真正的判定在服务端，本地只是「按钮亮不亮」。
 */

import type { SessionResponse } from "#/bindings";
import { API_PREFIX } from "@/infra/env";
import { getJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

/** 把会话响应整份写进 store（账号、权限、偏好、头像）。 */
export function applySession(session: SessionResponse): void {
  if (!session.user) return;
  useRuntimeStore.getState().setSession({
    user: session.user,
    permissions: session.permissions,
    settings: session.settings,
    avatar: session.avatar,
  });
  // 会话里顺带给了一张 WS 票据：先存着，连接时直接能用了就不必再要一张
  useRuntimeStore.getState().setWsTicket(session.ws);
}

/**
 * 重新问一次「我是谁」并写进 store。失败返回 `null`，由调用方决定怎么处理：
 * 引导页拿它确认「标记已完成」，切分组拿它刷新权限，都不该因为一次失败而中断。
 */
export async function refreshSession(): Promise<SessionResponse | null> {
  try {
    const session = await getJson<SessionResponse>(`${API_PREFIX}/auth/session`);
    applySession(session);
    return session;
  } catch {
    // 401 由拦截器统一清状态；其它错误沿用旧快照
    return null;
  }
}

/** 只关心权限时也走同一条路：判定依据只有一个来源，少一份可能不一致的快照。 */
export async function refreshPermissions(): Promise<void> {
  await refreshSession();
}
