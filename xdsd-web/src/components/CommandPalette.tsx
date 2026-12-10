/**
 * 跳转面板（⌘K / Ctrl+K）
 *
 * **它是「跳转」不是「搜索」**：条目来自三类**已经在库里、拿得到**的东西——
 * 固定页面、空间、账号——不做全文检索。真正的全局搜索需要后端的检索接口
 * （现在只有「按游标列最近 N 条」），在没有那个接口之前做「搜一切」，
 * 只会做出一个「有时搜得到有时搜不到」的黑盒。
 *
 * 数据懒加载：第一次打开才去取空间与账号，之后复用；关掉不清空——
 * 重新打开时不该再等一次网络。取不到就只给固定页面，不阻塞跳转。
 *
 * 键盘：⌘K/Ctrl+K 开、Esc 关、↑↓ 选、Enter 跳。鼠标点同样有效。
 */

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useNavigate } from "react-router";

import type { NamespaceListResponse, UserListResponse } from "#/bindings";
import { useI18n } from "@/i18n";
import { canSeePage, canSystem } from "@/iam";
import { API_PREFIX } from "@/infra/env";
import { getJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

interface Item {
  /** 稳定 key，列表渲染与选中用 */
  key: string;
  group: "pages" | "spaces" | "users";
  label: string;
  /** 次要说明（邮箱、空间 id 之类） */
  hint?: string;
  /** 用来匹配输入的关键词，包含 label 与 hint 的可匹配形态 */
  keywords: string;
  go: () => void;
}

/**
 * 固定页面：与左侧菜单同一套路径。
 *
 * `requires` 是进入该页所需的对象/动作：列出来就必须能进去，
 * 点进去拿 404 比「这里没有它」更让人困惑。
 */
const STATIC_PAGES: {
  key: string;
  path: string;
  labelKey:
    | "nav.overview"
    | "nav.namespaces"
    | "nav.users"
    | "nav.audits"
    | "nav.settings"
    | "profile.title";
  requires?: { obj: string; act: string };
}[] = [
  { key: "page.home", path: "/", labelKey: "nav.overview" },
  { key: "page.namespaces", path: "/namespaces", labelKey: "nav.namespaces" },
  {
    key: "page.users",
    path: "/users",
    labelKey: "nav.users",
    requires: { obj: "user", act: "read" },
  },
  { key: "page.audits", path: "/audits", labelKey: "nav.audits" },
  {
    key: "page.settings",
    path: "/settings",
    labelKey: "nav.settings",
    requires: { obj: "settings", act: "read" },
  },
  { key: "page.profile", path: "/profile", labelKey: "profile.title" },
];

export default function CommandPalette() {
  const { t } = useI18n();
  const navigate = useNavigate();
  const permissions = useRuntimeStore((state) => state.permissions);

  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState("");
  const [cursor, setCursor] = useState(0);
  const [spaces, setSpaces] = useState<NamespaceListResponse["namespaces"] | null>(null);
  const [users, setUsers] = useState<UserListResponse["users"] | null>(null);
  const inputRef = useRef<HTMLInputElement>(null);

  // 全局快捷键：输入框里也生效——用户正在填表时也可能想跳走
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") {
        event.preventDefault();
        setOpen((current) => !current);
      } else if (event.key === "Escape") {
        setOpen(false);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  // 打开时补齐数据；已经取过就不再取
  useEffect(() => {
    if (!open) return;
    inputRef.current?.focus();
    void (async () => {
      if (!spaces) {
        try {
          const payload = await getJson<NamespaceListResponse>(`${API_PREFIX}/namespaces`);
          setSpaces(payload.namespaces);
        } catch {
          setSpaces([]);
        }
      }
      if (!users && canSystem(permissions, "user", "read")) {
        try {
          const payload = await getJson<UserListResponse>(`${API_PREFIX}/users`);
          setUsers(payload.users);
        } catch {
          setUsers([]);
        }
      }
    })();
  }, [open, spaces, users, permissions]);

  const close = useCallback(() => {
    setOpen(false);
    setQuery("");
    setCursor(0);
  }, []);

  const items = useMemo<Item[]>(() => {
    const list: Item[] = [];
    const go = (path: string) => () => {
      navigate(path);
      close();
    };

    for (const page of STATIC_PAGES) {
      if (page.requires && !canSystem(permissions, page.requires.obj, page.requires.act)) continue;
      const label = t(page.labelKey);
      list.push({
        key: page.key,
        group: "pages",
        label,
        keywords: `${label} ${page.path}`.toLowerCase(),
        go: go(page.path),
      });
    }

    for (const space of spaces ?? []) {
      // 看不见的空间不进面板：它的分组页点进去也是 404
      if (!canSeePage(permissions, space.id, "overview")) continue;
      // 每个空间只给一条「进空间」：分组页面进去之后从左侧菜单走，
      // 全列出来会让面板在 N 个空间时膨胀成 N×5 条
      list.push({
        key: `space.${space.id}`,
        group: "spaces",
        label: space.name,
        hint: space.id,
        keywords: `${space.name} ${space.id}`.toLowerCase(),
        go: go(`/namespace/${space.id}/overview`),
      });
    }

    for (const user of users ?? []) {
      list.push({
        key: `user.${user.id}`,
        group: "users",
        label: user.nickname ?? user.email,
        hint: user.email,
        keywords: `${user.email} ${user.nickname ?? ""}`.toLowerCase(),
        go: go("/users"),
      });
    }
    return list;
  }, [close, navigate, permissions, spaces, t, users]);

  const matched = useMemo(() => {
    const needle = query.trim().toLowerCase();
    if (!needle) return items;
    // 简单子串匹配：够用且可预测。模糊匹配会让「为什么这条排前面」无法解释
    return items.filter((item) => item.keywords.includes(needle));
  }, [items, query]);

  if (!open) return null;

  const run = (item: Item | undefined) => {
    if (!item) return;
    item.go();
  };

  return (
    <div
      className="fixed inset-0 z-50 flex items-start justify-center bg-black/30 px-4 pt-[12vh]"
      role="dialog"
      aria-modal="true"
      aria-label={t("palette.title")}
      onMouseDown={(event) => {
        // 只有点遮罩本身才关：点面板内部冒泡上来的不算
        if (event.target === event.currentTarget) close();
      }}
    >
      <div className="w-full max-w-140 overflow-hidden rounded-modal border border-line bg-panel shadow-pop">
        <input
          ref={inputRef}
          value={query}
          onChange={(event) => {
            setQuery(event.target.value);
            // 结果集变了，光标拉回第一条：否则会停在已被过滤掉的序号上
            setCursor(0);
          }}
          placeholder={t("palette.placeholder")}
          aria-label={t("palette.placeholder")}
          className="w-full border-b border-line-faint bg-transparent px-4 py-3 text-body text-ink-1 outline-none placeholder:text-ink-3"
          onKeyDown={(event) => {
            if (event.key === "ArrowDown") {
              event.preventDefault();
              setCursor((current) => Math.min(current + 1, matched.length - 1));
            } else if (event.key === "ArrowUp") {
              event.preventDefault();
              setCursor((current) => Math.max(current - 1, 0));
            } else if (event.key === "Enter") {
              event.preventDefault();
              run(matched[cursor]);
            }
          }}
        />
        <ul className="max-h-[50vh] overflow-y-auto py-1">
          {matched.length === 0 ? (
            <li className="px-4 py-6 text-center text-meta text-ink-3">{t("palette.empty")}</li>
          ) : (
            matched.map((item, index) => (
              <li key={item.key}>
                <button
                  type="button"
                  onMouseEnter={() => setCursor(index)}
                  onClick={() => run(item)}
                  className={`flex w-full items-center justify-between gap-3 px-4 py-2 text-left ${
                    index === cursor ? "bg-subtle" : ""
                  }`}
                >
                  <span className="truncate text-body text-ink-1">{item.label}</span>
                  <span className="shrink-0 text-micro text-ink-3">
                    {t(`palette.group.${item.group}`)}
                  </span>
                </button>
              </li>
            ))
          )}
        </ul>
        <div className="border-t border-line-faint px-4 py-2 text-micro text-ink-3">
          {t("palette.hint")}
        </div>
      </div>
    </div>
  );
}
