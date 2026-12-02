/**
 * 登录完成后的收尾
 *
 * 两个页面会走到这里：登录页（账号没绑两步验证，一步就完事）与 `/two-factor`
 * （验过码之后）。共同的活是**同一件事**：先把账号落进 store，再问一次会话补齐
 * 权限/偏好/头像，然后决定去欢迎页还是回原来要去的页面。
 *
 * 放在这里而不是各写一遍：这两步的顺序一旦不一致，就会出现「顶栏有名字但按钮全灰」
 * 这种只有刷新才好使的怪状态。
 */

import type { UserView } from "#/bindings";
import { syncWithAccount } from "@/i18n";
import { refreshSession } from "@/infra/session";
import { useRuntimeStore } from "@/stores/runtime";

/**
 * 收尾并导航。
 *
 * `from` 是登录前想去的页面（受保护路由被弹回登录页时记下的）。
 * 「首次登录」只能在这一刻判断：会话里的 `lastLoggedAt` 是**上一次**登录，
 * 首次登录时为空。
 */
export async function finishSignIn(
  account: UserView,
  navigate: (to: string, options?: { replace?: boolean }) => void,
  from?: string,
): Promise<void> {
  const store = useRuntimeStore.getState();
  store.setUser(account);
  const session = await refreshSession();
  // 本地选过语言就以它为准，登录时覆盖账号偏好（这是「偏好跟着人走」的方向）
  if (session) void syncWithAccount(session);
  const firstLogin = session ? session.user?.lastLoggedAt == null : false;
  navigate(firstLogin ? "/welcome" : (from ?? "/"), { replace: true });
}
