export type Theme = "light" | "dark";

/** 界面语言。与后端 `xdsd_store::auth::LANGUAGES` 一一对应，加语言要两边一起加。 */
export type Language = "zh-CN" | "en-US";

export interface Prefs {
  theme: Theme;
  /** 没选过时不存在：界面跟浏览器语言，登录后若账号有偏好则采纳账号的 */
  language?: Language;
}
