/**
 * 文案表：语言登记 + 查表
 */

import enUS, { type MessageKey } from "./locales/en-US";
import zhCN from "./locales/zh-CN";

export const LANGUAGES = ["zh-CN", "en-US"] as const;

export type Language = (typeof LANGUAGES)[number];

export type { MessageKey };

/**
 * 语言 → 文案表。加语言时这里必须同步，否则 `Record<Language, ...>` 编译不过。
 * 键集合以英文表为准（`MessageKey = keyof typeof enUS`），中文表漏翻一条就编译不过。
 */
const MESSAGES: Record<Language, Record<MessageKey, string>> = {
  "en-US": enUS,
  "zh-CN": zhCN,
};

export function isLanguage(value: unknown): value is Language {
  return typeof value === "string" && (LANGUAGES as readonly string[]).includes(value);
}

/**
 * 没有本地选择时的兜底：浏览器语言。
 *
 * 只区分「英文」与「其它」——现在只有两种语言，多加一种时这里要跟着扩：
 * 判断条件集中在这一处，比散布在组件里好找。
 */
export function detectLanguage(
  fallback: string | undefined = globalThis.navigator?.language,
): Language {
  return (fallback ?? "").toLowerCase().startsWith("en") ? "en-US" : "zh-CN";
}

/**
 * 取文案并替换 `{name}` 占位符。
 *
 * 两个方向都会静默失败，必须各有一条检测（只留一条必漏）：
 * - **代码没传 vars**：译文残留 `{days}` 字面量 → 由调用方（`t`）在替换后检查；
 * - **译文漏写占位符**：替换是空转，结果是「保持登录 天」——串本身是干净的，
 *   上面那条永远不触发。只能从**入参**反查：传了 `days` 就要求译文里有 `{days}`。
 *
 * 缺失时不吞掉调用：原样返回，让开发期的 `console.error` 把问题暴露出来，
 * 也比悄悄渲染半句好；生产环境不抛异常（文案问题不该让页面白屏）。
 */
export function translate(
  language: Language,
  key: MessageKey,
  vars?: Record<string, string | number>,
): string {
  let text = MESSAGES[language][key];
  for (const [name, value] of Object.entries(vars ?? {})) {
    const placeholder = `{${name}}`;
    if (!text.includes(placeholder)) {
      if (import.meta.env.DEV) {
        console.error(`[i18n] ${language} 的 ${key} 缺少占位符 ${placeholder}`);
      }
      continue;
    }
    // 同一个占位符可能出现多次，`replace` 只会换第一处
    text = text.replaceAll(placeholder, String(value));
  }
  return text;
}
