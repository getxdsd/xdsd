/**
 * 个人中心里的「登录会话」区块
 *
 * 列的是**自己名下还开着的门**：浏览器会话与 CI 令牌。服务端按当前凭据的 `user_id`
 * 过滤，路径里没有账号参数——一个人只能看和下线自己的东西。
 *
 * 当前这条也允许下线（等于退出登录），前端随后跳登录页。其余的下线后原地刷新列表，
 * 不做乐观更新：这张表的意义就是「服务端确实认账」。
 *
 * `user_agent` 只做粗粒度识别（浏览器 + 系统），识别不出就原样截断显示——
 * 把 UA 原文整段铺开既占地方，也没人看得出区别。
 */

import { Button, Message, Modal } from "@arco-design/web-react";
import { useCallback, useEffect, useState } from "react";
import { useNavigate } from "react-router";

import type { SessionItemView, SessionListView } from "#/bindings";
import { useI18n } from "@/i18n";
import { API_PREFIX } from "@/infra/env";
import { deleteJson, errorMessage, getJson, postJson } from "@/infra/http";
import { refreshSession } from "@/infra/session";

/** 时间戳按浏览器时区渲染；解析不出来就原样显示，别显示成 NaN */
function formatStamp(value: string | null): string | null {
  if (!value) return null;
  const time = new Date(value);
  if (Number.isNaN(time.getTime())) return value;
  return time.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

/** 从 UA 里认出浏览器与系统；认不出返回 `null`，由调用方决定怎么退化 */
function deviceLabel(userAgent: string | null): { browser: string; system: string } | null {
  if (!userAgent) return null;
  const browsers: [string, string][] = [
    ["Edg/", "Edge"],
    ["OPR/", "Opera"],
    ["Firefox/", "Firefox"],
    ["Chrome/", "Chrome"],
    ["Safari/", "Safari"],
  ];
  const systems: [string, string][] = [
    ["Windows", "Windows"],
    ["Android", "Android"],
    ["iPhone", "iOS"],
    ["iPad", "iPadOS"],
    ["Mac OS X", "macOS"],
    ["Linux", "Linux"],
  ];
  const browser = browsers.find(([token]) => userAgent.includes(token))?.[1];
  const system = systems.find(([token]) => userAgent.includes(token))?.[1];
  if (!browser && !system) return null;
  return { browser: browser ?? "?", system: system ?? "?" };
}

export default function SessionList() {
  const { t } = useI18n();
  const navigate = useNavigate();
  const [items, setItems] = useState<SessionItemView[] | null>(null);
  const [busy, setBusy] = useState<string | null>(null);

  const load = useCallback(async () => {
    try {
      const data = await getJson<SessionListView>(`${API_PREFIX}/auth/sessions`);
      setItems(data.sessions);
    } catch {
      // 读不到就把这一块收起来：个人中心的其它部分还能用
      setItems([]);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const revoke = (item: SessionItemView) => {
    Modal.confirm({
      title: t("profile.sessions.revokeTitle"),
      content: item.current
        ? t("profile.sessions.revokeCurrent")
        : t("profile.sessions.revokeContent"),
      okButtonProps: { status: "danger" },
      onOk: async () => {
        setBusy(item.id);
        try {
          await deleteJson<void>(`${API_PREFIX}/auth/sessions/${item.id}`);
          if (item.current) {
            // 自己这条一撤，Cookie 随即失效；探测一次让 store 归零，再回登录页
            await refreshSession();
            navigate("/login", { replace: true });
            return;
          }
          Message.success(t("profile.sessions.revoked"));
          await load();
        } catch (err) {
          Message.error(errorMessage(err));
        } finally {
          setBusy(null);
        }
      },
    });
  };

  /**
   * 退出所有设备：把当前账号名下的会话一次吊销，包括手上这一条。
   *
   * 与逐条下线是同一个动作的批量形态，差别只在「顺便把浏览器这张废票清掉」——
   * 服务端会把 Cookie 一起清，前端随后照常回登录页。
   */
  const revokeAll = () => {
    Modal.confirm({
      title: t("profile.sessions.revokeAllTitle"),
      content: t("profile.sessions.revokeAllContent"),
      okButtonProps: { status: "danger" },
      onOk: async () => {
        setBusy("all");
        try {
          await postJson<void>(`${API_PREFIX}/auth/logout-all`, {});
          await refreshSession();
          navigate("/login", { replace: true });
        } catch (err) {
          Message.error(errorMessage(err));
        } finally {
          setBusy(null);
        }
      },
    });
  };

  // 还没有数据、或是接口不可用：不占版面（其它区块更重要）
  if (!items) return null;

  return (
    <section className="rounded-panel border border-line bg-panel shadow-panel">
      <header className="flex items-start justify-between gap-3 border-b border-line-faint px-5 py-3">
        <div>
          <h2 className="title-section text-ink-1">{t("profile.sessions.title")}</h2>
          <p className="mt-1 text-meta text-ink-3">{t("profile.sessions.hint")}</p>
        </div>
        {items.length > 1 ? (
          <Button
            size="small"
            status="danger"
            type="text"
            loading={busy === "all"}
            disabled={busy !== null}
            onClick={revokeAll}
          >
            {t("profile.sessions.revokeAll")}
          </Button>
        ) : null}
      </header>
      <div className="px-5 py-2">
        {items.length === 0 ? (
          <p className="py-3 text-meta text-ink-3">{t("profile.sessions.empty")}</p>
        ) : (
          <ul className="flex flex-col">
            {items.map((item) => {
              const device = deviceLabel(item.userAgent);
              return (
                <li
                  key={item.id}
                  className="flex flex-wrap items-center justify-between gap-3 border-b border-line-faint py-3 last:border-b-0"
                >
                  <div className="flex min-w-0 flex-col gap-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-body text-ink-1">
                        {device
                          ? `${device.browser} · ${device.system}`
                          : t("profile.sessions.unknownDevice")}
                      </span>
                      {item.current ? (
                        <span className="rounded-tag bg-subtle px-1.5 py-0.5 text-micro text-ink-2">
                          {t("profile.sessions.current")}
                        </span>
                      ) : null}
                      <span className="rounded-tag bg-subtle px-1.5 py-0.5 text-micro text-ink-3">
                        {item.kind === "ci"
                          ? t("profile.sessions.kind.ci")
                          : t("profile.sessions.kind.session")}
                      </span>
                    </div>
                    <span className="truncate text-micro text-ink-3">
                      {item.clientIp ?? t("profile.sessions.unknownIp")}
                      {" · "}
                      {t("profile.sessions.created", {
                        at: formatStamp(item.createdAt) ?? item.createdAt,
                      })}
                      {" · "}
                      {item.lastUsedAt
                        ? t("profile.sessions.lastUsed", {
                            at: formatStamp(item.lastUsedAt) ?? item.lastUsedAt,
                          })
                        : t("profile.sessions.never")}
                    </span>
                  </div>
                  <Button
                    size="small"
                    status="danger"
                    type="text"
                    loading={busy === item.id}
                    disabled={busy !== null}
                    onClick={() => revoke(item)}
                  >
                    {t("profile.sessions.revoke")}
                  </Button>
                </li>
              );
            })}
          </ul>
        )}
      </div>
    </section>
  );
}
