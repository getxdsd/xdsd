/**
 * 运行期状态：会话 + 偏好 + 缓存
 */

import { create } from "zustand";

import type {
  AvatarView,
  Permissions,
  PublicSettings,
  UserSettings,
  UserView,
  WsTicketView,
} from "#/bindings";
import type { Language, Prefs, Theme } from "#/common";
import { detectLanguage, isLanguage } from "@/i18n/messages";
import { PREFS_KEY } from "@/infra/env";
import { loadJson, saveJson } from "@/infra/storage";

/** 带过期时间的票据（服务端只给「还能用多久」，这里换算成绝对时刻） */
interface WsTicket {
  ticket: string;
  /** 本地毫秒时间戳，到点就不再拿它去握手 */
  expiresAt: number;
}

/** 一次会话探测/登录拿到的账号侧全部信息 */
export interface SessionSnapshot {
  user: UserView;
  permissions: Permissions;
  settings: UserSettings | null;
  avatar: AvatarView | null;
}

interface RuntimeState extends Prefs {
  // === 会话 ===
  user: UserView | null;
  /** 调用者的有效权限；未登录时为 `null`。**只用于 UI 提示，不是安全边界** */
  permissions: Permissions | null;
  /** 账号级偏好（语言、邮件通知、引导是否走完）；CLI 通道与未登录为 `null` */
  settings: UserSettings | null;
  /** 头像元数据；`null` = 没设过。二进制走 `GET /auth/avatar`，不进 store */
  avatar: AvatarView | null;
  /**
   * 系统级**公开**设置（`public = true` 的那些键），应用启动就先取一次。
   * `null` = 还没拿到（或取失败）；与登录无关，未登录时也有。
   */
  publicSettings: PublicSettings["settings"] | null;
  /** 公开设置已经问过一遍（不管成功与否）：用来区分「还没取」与「就是空的」 */
  publicSettingsChecked: boolean;
  /**
   * WebSocket 连接票据（随会话下发，短寿命）。连接前由 `infra/ws.ts` 取用，
   * 过期的自动丢弃并重新换一张。
   */
  wsTicket: WsTicket | null;
  /** 是否已经问过服务端。false 时界面显示「检查中」，不要据此判断未登录 */
  checked: boolean;
  /** 上一次是因为 401 被踢下线的（用于在登录页给一句解释，而不是静默消失） */
  expired: boolean;
  /** 整份写入（会话探测、登录后补一轮） */
  setSession: (session: SessionSnapshot) => void;
  /** 只换账号本身：改了昵称之后同步，不动权限与偏好 */
  patchUser: (user: UserView) => void;
  /** 只刷新权限：切分组后重新问一次会话，把「刚被授权/撤销」的情况纠回来 */
  setPermissions: (permissions: Permissions) => void;
  /** 改完偏好后就地更新，省一轮会话请求 */
  patchSettings: (patch: Partial<UserSettings>) => void;
  /** 头像上传/删除后的结果 */
  setAvatar: (avatar: AvatarView | null) => void;
  /** 公开设置取回来了（失败传 `null`，只把「问过了」置位） */
  setPublicSettings: (settings: PublicSettings["settings"] | null) => void;
  /** 记下一张新票据；传 `null` 清空 */
  setWsTicket: (ticket: WsTicketView | null) => void;
  /** 取一张还来得及用的票据（过期的不返回），没有就 `null` */
  usableWsTicket: () => string | null;
  /** 登录响应只有账号，没有权限/偏好：先落账号，随后由会话探测补齐 */
  setUser: (user: UserView) => void;
  clear: () => void;
  /** 401：清会话并记下「是过期，不是主动登出」 */
  expire: () => void;
  markChecked: () => void;

  // === 偏好 ===
  toggleTheme: () => void;
  language: Language;
  setLanguage: (language: Language) => void;
}

/**
 * 首屏主题由 `index.html` 的内联脚本决定（它必须早于 bundle 执行，否则暗色用户会看到白闪）。
 * 这里**从 DOM 读回结果**，而不是自己再算一遍系统偏好——两处各算一次，迟早不一致。
 */
function initialTheme(): Theme {
  return document.documentElement.classList.contains("dark") ? "dark" : "light";
}

/**
 * 双轨同步：`html.dark` 驱动自绘令牌（`styles/theme.css`），`body[arco-theme]` 驱动
 * Arco 组件库的暗色变量。少设一边就会出现「页面黑了但下拉框还是白的」。
 */
function applyTheme(theme: Theme): void {
  document.documentElement.classList.toggle("dark", theme === "dark");
  document.body.setAttribute("arco-theme", theme === "dark" ? "dark" : "light");
  document.documentElement.style.colorScheme = theme;
}

function persist(prefs: Prefs): void {
  saveJson(PREFS_KEY, prefs);
}

/** `lang` 属性影响字体回退与断行，切语言时要跟着改 */
function applyLanguage(language: Language): void {
  document.documentElement.lang = language;
}

export const useRuntimeStore = create<RuntimeState>((set, get) => ({
  // === 会话 ===
  user: null,
  permissions: null,
  settings: null,
  avatar: null,
  publicSettings: null,
  publicSettingsChecked: false,
  wsTicket: null,
  checked: false,
  expired: false,

  setSession: (session) =>
    set({
      user: session.user,
      permissions: session.permissions,
      settings: session.settings,
      avatar: session.avatar,
      checked: true,
      expired: false,
    }),
  patchUser: (user) => set({ user }),
  setPermissions: (permissions) => set({ permissions }),
  patchSettings: (patch) =>
    set((state) => ({
      // 没拿到账号偏好时（CLI 通道/极端失败）不凭空造一份
      settings: state.settings ? { ...state.settings, ...patch } : state.settings,
    })),
  setAvatar: (avatar) => set({ avatar }),
  setUser: (user) => set({ user, permissions: null, checked: true, expired: false }),
  clear: () =>
    set({
      user: null,
      permissions: null,
      settings: null,
      avatar: null,
      wsTicket: null,
      checked: true,
      expired: false,
    }),
  expire: () =>
    set({
      user: null,
      permissions: null,
      settings: null,
      avatar: null,
      checked: true,
      expired: true,
    }),
  markChecked: () => set({ checked: true }),

  setPublicSettings: (publicSettings) => set({ publicSettings, publicSettingsChecked: true }),

  setWsTicket: (ticket) =>
    set({
      wsTicket: ticket
        ? { ticket: ticket.ticket, expiresAt: Date.now() + ticket.expiresIn * 1_000 }
        : null,
    }),
  // 留 5 秒余量：卡在过期边缘的票，握到手时可能已经作废了
  usableWsTicket: () => {
    const ticket = get().wsTicket;
    return ticket && ticket.expiresAt - 5_000 > Date.now() ? ticket.ticket : null;
  },

  // === 偏好 ===
  // 没存过偏好时跟随系统：内联脚本已按 `prefers-color-scheme` 决定首屏，
  // 用户第一次点切换才把选择固定下来
  theme: loadJson<Partial<Prefs>>(PREFS_KEY, {}).theme ?? initialTheme(),

  toggleTheme: () => {
    const theme: Theme = get().theme === "dark" ? "light" : "dark";
    // 过渡只用于切换这一下，否则首屏与滚动都会被拖慢
    document.documentElement.classList.add("theme-transition");
    window.setTimeout(() => document.documentElement.classList.remove("theme-transition"), 260);
    applyTheme(theme);
    set({ theme });
    persist({ theme, language: get().language });
  },

  // 没存过就跟浏览器语言；账号偏好由 `syncWithAccount` 在会话探测后覆盖
  language: (() => {
    const saved = loadJson<Partial<Prefs>>(PREFS_KEY, {}).language;
    return isLanguage(saved) ? saved : detectLanguage();
  })(),
  setLanguage: (language) => {
    applyLanguage(language);
    set({ language });
    persist({ theme: get().theme, language });
  },
}));

// 模块加载即同步 DOM：内联脚本只设得动 html（body 还不存在），
// Arco 的 arco-theme 必须在这里补上
applyTheme(useRuntimeStore.getState().theme);
applyLanguage(useRuntimeStore.getState().language);
