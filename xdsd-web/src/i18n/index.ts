/**
 * i18n：文案 + 当前语言
 *
 * 语言是**用户偏好**，两处存：本地 `xdsd.prefs`（立刻生效、未登录也生效）与
 * 账号的 `users.settings.language`（换设备/换浏览器跟着走）。
 *
 * 同步规则（登录时执行一次，见 `syncWithAccount`）：
 * - 本地有选择 → **本地优先**，推给服务端覆盖账号偏好（用户刚在这台设备上点过，
 *   以他的最新动作为准）；
 * - 本地没选择 → 采纳账号偏好；
 * - 两边都没有 → 跟浏览器语言。
 */

import enUS from "@arco-design/web-react/es/locale/en-US";
import zhCN from "@arco-design/web-react/es/locale/zh-CN";
import { useCallback } from "react";

import type { SessionResponse } from "#/bindings";
import { API_PREFIX, PREFS_KEY } from "@/infra/env";
import { putJson } from "@/infra/http";
import { loadJson } from "@/infra/storage";
import { useRuntimeStore } from "@/stores/runtime";
import { isLanguage, type Language, type MessageKey, translate } from "./messages";

export { detectLanguage, isLanguage, LANGUAGES, type Language, type MessageKey } from "./messages";

/** Arco 组件库自己的语言包（日期选择器、分页等文案） */
export const ARCO_LOCALE: Record<Language, typeof zhCN> = {
  "zh-CN": zhCN,
  "en-US": enUS,
};

/** 组件里用的入口：`const { t, language, setLanguage } = useI18n()` */
export function useI18n() {
  const language = useRuntimeStore((state) => state.language);
  const setLanguage = useRuntimeStore((state) => state.setLanguage);
  // 只随语言变：`t` 是很多 `useMemo` / `useEffect` 的依赖，每次渲染换新身份
  // 会让它们全部失效（BasicLayout 的导航 effect 会每帧重跑）
  const t = useCallback(
    (key: MessageKey, vars?: Record<string, string | number>) => {
      const text = translate(language, key, vars);
      // 「传了变量却没人替换」的兜底：入参反查在 translate 里，这里查残留的占位符
      if (import.meta.env.DEV && /\{\w+\}/.test(text)) {
        console.error(`[i18n] ${language} 的 ${key} 有未替换的占位符：${text}`);
      }
      return text;
    },
    [language],
  );
  return { language, setLanguage, t };
}

/**
 * 登录/会话探测后调用：把「本地」和「账号」对齐。
 *
 * 主题不参与：它是**设备级**偏好（办公室亮、家里暗，跟设备走更合理），
 * 写进账号反而会让换设备时把人拽回旧主题。
 *
 * 失败不抛：语言同步失败不该影响登录流程，下次进来再对一次即可。
 */
export async function syncWithAccount(session: SessionResponse): Promise<void> {
  const local = loadJson<{ language?: unknown }>(PREFS_KEY, {}).language;
  const store = useRuntimeStore.getState();

  if (isLanguage(local)) {
    // 本地有过选择：以它为准，覆盖账号偏好
    if (session.settings?.language === local) return;
    try {
      await putJson(`${API_PREFIX}/auth/settings/language`, { value: local });
    } catch {
      // 忽略：本地已经生效，服务端下次再同步
    }
    return;
  }

  if (isLanguage(session.settings?.language)) {
    store.setLanguage(session.settings.language);
  }
}
