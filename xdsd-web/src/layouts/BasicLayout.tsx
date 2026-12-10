/**
 * 顶栏（品牌 / 空间上下文 / 偏好 / 账号）与侧栏（公共菜单 + 空间菜单）
 *
 * 分组语义（一条都不能破）：
 * - **分组只是上下文，不是菜单过滤器**：公共菜单永远在、永远一样；分组菜单结构
 *   各分组一致，点它时才用「当前选中的分组」拼出访问路径。
 * - **分组专属页面的唯一依据是路径里的 `nsId`**：刷新、分享、后退、多标签页都以它
 *   为准；选择器显示什么也从它推出来（公共页面上才退化为「上次用过的分组」）。
 * - 在分组页面切分组 → **替换**当前路径（`replace`，不堆历史）；在公共页面切分组
 *   → 只更新选择器、记住选择，**不跳转**。
 * - 路径里的分组失效或没有权限（不在可见列表里）→ 跳到第一个可用分组，没有就回
 *   空间列表，绝不出现「选择器是 A、页面是 B」。
 *
 * 可访问性：
 * - 切分组 / 改道都用视觉隐藏的 `role="status"` 播报一句结果（视觉上无变化，读屏有反馈）；
 * - 路由切换后把焦点交给新页面的 `h1`（见 PageShell），并把内容区滚回顶部。
 */

import { Button, Layout, Menu, Message } from "@arco-design/web-react";
import {
  IconApps,
  IconCloud,
  IconDashboard,
  IconHistory,
  IconHome,
  IconMenu,
  IconSafe,
  IconSettings,
  IconStorage,
  IconUserGroup,
} from "@arco-design/web-react/icon";
import { Suspense, useEffect, useMemo, useRef, useState } from "react";
import { Link, Outlet, useLocation, useNavigate } from "react-router";

import { BetaBadge } from "@/components/BetaBadge";
import CommandPalette from "@/components/CommandPalette";
import NamespaceSwitcher from "@/components/NamespaceSwitcher";
import PreferenceControls from "@/components/PreferenceControls";
import UserAvatar from "@/components/UserAvatar";
import { useNamespaces } from "@/hooks/useNamespaces";
import { useI18n } from "@/i18n";
import { canSeePage, type GroupPage, PAGE_OBJECT } from "@/iam";
import { API_PREFIX, PREFS_KEY } from "@/infra/env";
import { postJson } from "@/infra/http";
import { useBrandName } from "@/infra/public-settings";
import { refreshPermissions } from "@/infra/session";
import { loadJson, saveJson } from "@/infra/storage";
import { useRuntimeStore } from "@/stores/runtime";

const { Sider, Header, Content } = Layout;

/**
 * 分组菜单的页面与顺序：**直接取自 `PAGE_OBJECT` 的声明顺序**。
 *
 * 不在这里另写一份数组：加一个分组页面要动的地方本来就多（路由、页面、权限对象），
 * 少一处手抄就少一处漏改。
 */
const GROUP_PAGES = Object.keys(PAGE_OBJECT) as GroupPage[];

/** 从 `/namespace/<id>/<page>` 里取出分组 id 与当前页 */
function parseGroupPath(pathname: string): { nsId: string | null; page: string | null } {
  const match = /^\/namespace\/([^/]+)(?:\/([^/]+))?/.exec(pathname);
  if (!match) return { nsId: null, page: null };
  return { nsId: match[1] ?? null, page: match[2] ?? "overview" };
}

/** 当前页是不是分组专属页面；是就返回它的路由段 */
function groupPageOf(page: string | null): GroupPage {
  return GROUP_PAGES.includes(page as GroupPage) ? (page as GroupPage) : "overview";
}

interface PrefsWithGroup {
  namespaceId?: string;
}

function readLastGroup(): string | undefined {
  return loadJson<PrefsWithGroup>(PREFS_KEY, {}).namespaceId;
}

export default function BasicLayout() {
  const navigate = useNavigate();
  const location = useLocation();
  const user = useRuntimeStore((state) => state.user);
  const clear = useRuntimeStore((state) => state.clear);
  const { t } = useI18n();
  const brand = useBrandName(t("app.name"));
  const { namespaces } = useNamespaces();
  const permissions = useRuntimeStore((state) => state.permissions);
  const [signingOut, setSigningOut] = useState(false);
  const [navOpen, setNavOpen] = useState(false);
  // 公共页面上选择器显示「上次用过的分组」，跟着用户的选择走
  const [lastGroup, setLastGroup] = useState<string | undefined>(readLastGroup);

  // 视觉隐藏的播报（读屏专用）
  const [announcement, setAnnouncement] = useState("");
  const contentRef = useRef<HTMLDivElement>(null);

  const pathname = location.pathname;
  const { nsId, page } = parseGroupPath(pathname);
  const onGroupPage = nsId !== null;

  useEffect(() => {
    if (!navOpen) return;
    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key === "Escape") setNavOpen(false);
    };
    window.addEventListener("keydown", closeOnEscape);
    return () => window.removeEventListener("keydown", closeOnEscape);
  }, [navOpen]);

  // 选择器显示什么：分组页面以路径为准；公共页面优先上次选择，否则落到默认空间，
  // 避免首屏「有空间可选但下拉框是空的」。
  const fallbackGroup =
    namespaces?.find((item) => item.isDefault)?.id ?? namespaces?.[0]?.id ?? undefined;
  const selectedGroup = onGroupPage
    ? nsId
    : lastGroup && namespaces?.some((item) => item.id === lastGroup)
      ? lastGroup
      : fallbackGroup;
  const currentGroup = namespaces?.find((item) => item.id === nsId);

  // 一个空间都没有：选择器禁用、分组菜单整组置灰（不隐藏，隐藏会让人以为功能没了）
  const namespaceEmpty = namespaces !== null && namespaces.length === 0;

  // 只要进过某个分组（从列表点进来、直接粘链接、后退都算），就把它记成「上次分组」：
  // 回到公共页面时选择器还要显示它，下次点分组菜单也从它起步
  useEffect(() => {
    if (!nsId || readLastGroup() === nsId) return;
    saveJson(PREFS_KEY, {
      ...loadJson<Record<string, unknown>>(PREFS_KEY, {}),
      namespaceId: nsId,
    });
    setLastGroup(nsId);
  }, [nsId]);

  // 分组菜单：**按当前分组的权限过滤**。结构在各分组一致，但「能不能看」由该分组
  // 自己的绑定决定——切分组后立刻重算，不沿用上一个分组的结论。
  const visiblePages = useMemo(() => {
    if (!selectedGroup) return [...GROUP_PAGES];
    return GROUP_PAGES.filter((item) => canSeePage(permissions, selectedGroup, item));
  }, [selectedGroup, permissions]);

  // 权限还没到手时不下「没有可访问页面」的结论，否则首帧会闪一句错误的说明
  const noGroupAccess =
    !namespaceEmpty && selectedGroup != null && permissions !== null && visiblePages.length === 0;

  /**
   * 「这个空间的权限刷新落地了吗」。
   *
   * 进空间后要重问一次会话（绑定可能刚被改过），而那是异步的。在结果回来之前
   * 拿旧快照判定「有没有权限」，会把刚被授权的人当场踢回列表——再点一次又好了，
   * 看起来就像「随机弹回」。所以判重定向之前先等这一轮刷新完成。
   */
  const [permCheckedFor, setPermCheckedFor] = useState<string | null>(null);

  useEffect(() => {
    if (!nsId) {
      setPermCheckedFor(null);
      return;
    }
    let alive = true;
    setPermCheckedFor(null);
    void refreshPermissions().finally(() => {
      // 失败也放行：拿不到新快照时沿用旧快照判定，比一直卡住强
      if (alive) setPermCheckedFor(nsId);
    });
    return () => {
      alive = false;
    };
  }, [nsId]);

  // 当前页在该分组里没有权限：改道到第一个能看的页面，一个都不能看就回空间列表
  useEffect(() => {
    // 权限还没到手、或这一轮的刷新还没落地，都不下判断：等人踢回列表最让人莫名其妙
    if (!onGroupPage || !nsId || !page || !permissions || permCheckedFor !== nsId) return;
    const wanted = groupPageOf(page);
    if (canSeePage(permissions, nsId, wanted)) return;
    const next = GROUP_PAGES.find((item) => canSeePage(permissions, nsId, item));
    if (next) {
      navigate(`/namespace/${nsId}/${next}`, { replace: true });
      setAnnouncement(`${t("nav.switched")} ${t(`nav.page.${next}` as const)}`);
    } else {
      navigate("/namespaces", { replace: true });
    }
  }, [onGroupPage, nsId, page, permissions, permCheckedFor, navigate, t]);

  // 分组失效 / 无权限：跳到可用分组或回空间列表（`replace`，不留历史）
  useEffect(() => {
    // 空列表只是「还没拿到」：拿它当依据会把正在浏览的人踢回列表。
    // 真失效时页面自己会显示「找不到这个空间」，不需要导航来替它下结论
    if (!namespaces || namespaces.length === 0 || !nsId) return;
    if (namespaces.some((item) => item.id === nsId)) return;
    const suffix = groupPageOf(page);
    const fallback = namespaces[0]?.id;
    if (fallback) {
      navigate(`/namespace/${fallback}/${suffix}`, { replace: true });
      const name = namespaces[0]?.name ?? fallback;
      setAnnouncement(`${t("nav.switched")} ${name}`);
    } else {
      navigate("/namespaces", { replace: true });
    }
  }, [namespaces, nsId, page, navigate, t]);

  // 播报一句就够：1s 后清空，同一句话下次还能再报
  useEffect(() => {
    if (!announcement) return;
    const timer = window.setTimeout(() => setAnnouncement(""), 1000);
    return () => window.clearTimeout(timer);
  }, [announcement]);

  // 路由切换：关掉移动端抽屉 + 内容区回顶 + 焦点交给新页面标题（懒加载页面还没渲染时补一次重试）
  useEffect(() => {
    setNavOpen(false);
    const node = contentRef.current;
    // pathname 是这次聚焦的触发条件本身（同一页内 state 变化不该抢焦点）
    if (!node || !pathname) return;
    node.scrollTop = 0;
    const heading = node.querySelector<HTMLElement>("h1");
    if (heading) {
      heading.focus({ preventScroll: true });
      return;
    }
    const timer = window.setTimeout(() => {
      const late = node.querySelector<HTMLElement>("h1");
      (late ?? node).focus({ preventScroll: true });
    }, 120);
    return () => window.clearTimeout(timer);
  }, [pathname]);

  const globalItems = useMemo(
    () => [
      { key: "/", icon: <IconHome />, label: t("nav.overview") },
      { key: "/namespaces", icon: <IconApps />, label: t("nav.namespaces") },
      { key: "/users", icon: <IconUserGroup />, label: t("nav.users") },
      { key: "/audits", icon: <IconHistory />, label: t("nav.audits") },
      { key: "/settings", icon: <IconSettings />, label: t("nav.settings") },
    ],
    [t],
  );

  /**
   * 公共菜单当前项。
   *
   * 空间内页面**不点亮「空间管理」**：那是空间列表页，和空间内页面是兄弟不是父子。
   * 两边同时高亮会让人以为有两个当前页；归属已经由「空间内」这个分组标题和分隔线
   * 表达了，不需要再靠高亮父项。
   */
  const publicKey = onGroupPage ? null : pathname === "/" ? "/" : `/${pathname.split("/")[1]}`;

  /** 分组菜单的落点：当前分组 → 上次分组 → 空间列表（还没选过就先挑） */
  const groupTarget = (suffix: string) =>
    selectedGroup ? `/namespace/${selectedGroup}/${suffix}` : "/namespaces";

  const chooseGroup = (next: string) => {
    setNavOpen(false);
    saveJson(PREFS_KEY, {
      ...loadJson<Record<string, unknown>>(PREFS_KEY, {}),
      namespaceId: next,
    });
    setLastGroup(next);
    const name = namespaces?.find((item) => item.id === next)?.name ?? next;
    if (!onGroupPage) {
      // 公共页面：只记选择，不跳转、不改变内容
      setAnnouncement(`${t("nav.marked")} ${name}`);
      return;
    }
    // 用 replace：连续切分组不该在历史里堆一串
    navigate(`/namespace/${next}/${groupPageOf(page)}`, { replace: true });
    setAnnouncement(`${t("nav.switched")} ${name}`);
  };

  const logout = async () => {
    setSigningOut(true);
    try {
      // 服务端吊销该账号全部会话并清 Cookie；失败也照样清本地视图，
      // 否则用户会卡在「点了退出但还显示已登录」
      await postJson(`${API_PREFIX}/auth/logout`, {});
    } catch {
      Message.warning(t("layout.logout.failed"));
    } finally {
      clear();
      setSigningOut(false);
      navigate("/login", { replace: true });
    }
  };

  return (
    <Layout className="h-full min-h-0 flex-col">
      <div role="status" aria-live="polite" className="sr-only">
        {announcement}
      </div>

      <Header className="app-header flex items-center justify-between gap-4 px-4">
        <div className="app-header__identity flex min-w-0 items-center gap-5">
          <Button
            className="app-header__nav-toggle"
            type="text"
            aria-label={t("layout.openNavigation")}
            aria-expanded={navOpen}
            icon={<IconMenu />}
            onClick={() => setNavOpen((open) => !open)}
          />
          <div className="app-header__brand flex shrink-0 items-center gap-3">
            <span
              aria-hidden
              className="app-header__mark grid size-9 shrink-0 place-items-center rounded-control"
            >
              <IconCloud />
            </span>
            <span className="app-header__brand-copy flex min-w-0 flex-col">
              <span className="flex items-center gap-2">
                <span className="app-header__brand-name text-subtitle font-semibold tracking-tight">
                  {brand}
                </span>
                <BetaBadge />
              </span>
              <span className="app-header__caption text-micro">{t("app.subTitle")}</span>
            </span>
          </div>
        </div>

        <div className="app-header__actions flex shrink-0 items-center gap-2">
          {/* 固定顺序：主题 → 语言 → 账号 → 退出 */}
          <PreferenceControls />
          <Link
            to="/profile"
            aria-label={t("layout.openProfile")}
            title={user?.email ?? undefined}
            className="app-header__profile flex max-w-50 items-center gap-2 rounded-control px-1.5 py-1 transition-colors focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-brand"
          >
            <UserAvatar size={24} />
            <span className="app-header__profile-name truncate text-meta">
              {user?.nickname ?? user?.email ?? t("layout.unknownUser")}
            </span>
          </Link>
          <Button
            className="ghost-btn"
            size="small"
            type="text"
            loading={signingOut}
            onClick={logout}
          >
            {t("layout.logout")}
          </Button>
        </div>
      </Header>

      <Layout className="app-workspace-layout min-h-0 flex-1">
        {navOpen ? (
          <button
            type="button"
            className="app-sider__backdrop"
            aria-label={t("layout.closeNavigation")}
            onClick={() => setNavOpen(false)}
          />
        ) : null}
        <Sider width={240} className={`app-sider ${navOpen ? "app-sider--open" : ""}`}>
          <div className="flex h-full min-h-0 flex-col overflow-y-auto pt-4">
            {/* 空间选择只改上下文，不过滤菜单或改动全局页面 */}
            <div className="px-5 pb-1">
              <NamespaceSwitcher
                items={(namespaces ?? []).map((item) => ({
                  id: item.id,
                  name: item.name,
                  isDefault: item.isDefault,
                }))}
                selectedId={selectedGroup}
                label={t("nav.namespaces")}
                placeholder={namespaceEmpty ? t("nav.group.none") : t("nav.pickNamespace")}
                emptyHint={namespaceEmpty ? t("nav.group.noNamespaceHint") : undefined}
                disabled={namespaces === null || namespaceEmpty}
                onChange={chooseGroup}
              />
            </div>

            <nav aria-label={t("nav.group.public")} className="pb-2">
              <p className="app-sider__section-label px-5 pb-1 pt-2 text-micro font-semibold tracking-wide">
                {t("nav.group.public")}
              </p>
              <Menu
                selectedKeys={publicKey ? [publicKey] : []}
                onClickMenuItem={(key) => {
                  setNavOpen(false);
                  navigate(key);
                }}
              >
                {globalItems.map((item) => (
                  <Menu.Item key={item.key}>
                    <span className="app-nav-label">
                      <span aria-hidden className="app-nav-icon">
                        {item.icon}
                      </span>
                      <span>{item.label}</span>
                    </span>
                  </Menu.Item>
                ))}
              </Menu>
            </nav>

            <nav aria-label={t("nav.group.namespace")} className="mt-3 pb-2">
              <div className="flex items-baseline justify-between gap-2 px-5 pb-1 pt-1">
                <span className="app-sider__section-label text-micro font-semibold tracking-wide">
                  {t("nav.group.namespace")}
                </span>
                {onGroupPage && currentGroup ? (
                  <span className="app-sider__active-context max-w-23 truncate text-micro">
                    {currentGroup.name}
                  </span>
                ) : null}
              </div>
              <Menu
                selectedKeys={onGroupPage && page ? [page] : []}
                onClickMenuItem={(suffix) => {
                  setNavOpen(false);
                  navigate(groupTarget(suffix));
                }}
              >
                {visiblePages.map((suffix) => {
                  const selected = onGroupPage && page === suffix;
                  const GroupIcon = {
                    overview: IconDashboard,
                    instances: IconApps,
                    services: IconCloud,
                    configs: IconStorage,
                    policies: IconSafe,
                    access: IconUserGroup,
                    activity: IconHistory,
                  }[suffix];
                  return (
                    <Menu.Item key={suffix} disabled={namespaceEmpty}>
                      <span className="app-nav-label">
                        <span
                          aria-hidden
                          className={`app-nav-icon ${selected ? "is-selected" : ""}`}
                        >
                          <GroupIcon />
                        </span>
                        <span className="truncate">{t(`nav.page.${suffix}` as const)}</span>
                      </span>
                    </Menu.Item>
                  );
                })}
              </Menu>
              {noGroupAccess ? (
                <p className="px-5 pt-1 text-micro text-ink-3">{t("nav.noGroupAccess")}</p>
              ) : null}
            </nav>
          </div>
        </Sider>

        <Content className="app-content min-h-0 bg-page">
          <div
            ref={contentRef}
            tabIndex={-1}
            className="app-content__surface h-full overflow-auto p-6 outline-none"
          >
            <Suspense fallback={null}>
              <Outlet />
            </Suspense>
          </div>
        </Content>
      </Layout>
      {/* 跳转面板：全局快捷键 ⌘K / Ctrl+K，放在布局里一份就够 */}
      <CommandPalette />
    </Layout>
  );
}
