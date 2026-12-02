/**
 * 启动时问一次「我是谁」
 *
 * 只有服务端能回答，所以不能从 localStorage 里读——那里的东西可以被改，
 * 也可能早就过期。探测失败（401/网络错）一律视为未登录。
 */

import { useEffect } from "react";

import { syncWithAccount } from "@/i18n";
import { refreshSession } from "@/infra/session";
import { useRuntimeStore } from "@/stores/runtime";

export function useSessionProbe(): void {
  const checked = useRuntimeStore((state) => state.checked);
  const clear = useRuntimeStore((state) => state.clear);
  const markChecked = useRuntimeStore((state) => state.markChecked);

  useEffect(() => {
    if (checked) return;
    let cancelled = false;
    refreshSession()
      .then((session) => {
        if (cancelled) return;
        // `refreshSession` 已经把账号写进 store；这里只处理「没登录」与语言对齐。
        // 浏览器只会拿到人的会话令牌（`user` 非空）；`kind=cli` 的通道凭据
        // 不属于任何账号，浏览器里遇到就按未登录处理
        if (!session?.user) {
          clear();
          return;
        }
        // 语言偏好：本地有选择就推给服务端，没有就采纳账号里的
        void syncWithAccount(session);
      })
      .catch(() => {
        // `refreshSession` 自己吞了错误（返回 null），这条只为防御意外抛出
        if (!cancelled) clear();
      })
      .finally(() => {
        if (!cancelled) markChecked();
      });
    return () => {
      cancelled = true;
    };
  }, [checked, clear, markChecked]);
}
