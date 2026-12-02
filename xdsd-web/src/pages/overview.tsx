/**
 * 概览：整合真正全局的数据，提供进入空间与排查系统活动的入口。
 *
 * 控制面状态来自一次 `/stats` 请求；空间列表复用 `useNamespaces()` 缓存。
 * 近期活动只对拥有 `audit:read` 的用户请求全局审计 API，限定最近 7 天 / 5 条，
 * 不逐空间请求，也不展示审计中的 IP 或变更内容。
 */

import { Button } from "@arco-design/web-react";
import { IconCloud, IconRight } from "@arco-design/web-react/icon";
import { useCallback, useEffect, useState } from "react";
import { useNavigate } from "react-router";

import type { AuditListResponse, AuditView, StatsView } from "#/bindings";
import NoneValue from "@/components/NoneValue";
import UserAvatar from "@/components/UserAvatar";
import { useNamespaces } from "@/hooks/useNamespaces";
import { useI18n } from "@/i18n";
import { canSystem } from "@/iam";
import { formatMicros } from "@/infra/datetime";
import { API_PREFIX } from "@/infra/env";
import { errorMessage, getJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

/** 落地页只列前几个；再多就去空间管理页 */
const VISIBLE_LIMIT = 6;
const RECENT_ACTIVITY_LIMIT = 5;
const RECENT_ACTIVITY_DAYS = 7;

/** 秒数 → 紧凑时长（`90s` / `5m` / `2h10m`）：只用于粗粒度展示 */
function formatUptime(secs: number): string {
  if (secs < 60) return `${secs}s`;
  const minutes = Math.floor(secs / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  return `${hours}h${minutes % 60}m`;
}

/** RFC3339（UTC）→ 本地时间，精确到分钟：这里只给人看个大概 */
function formatStamp(value: string): string {
  const time = new Date(value);
  if (Number.isNaN(time.getTime())) return value;
  return time.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

export default function OverviewPage() {
  const user = useRuntimeStore((state) => state.user);
  const permissions = useRuntimeStore((state) => state.permissions);
  const { t } = useI18n();
  const navigate = useNavigate();
  const { namespaces } = useNamespaces();
  const canReadAudits = canSystem(permissions, "audit", "read");

  const shown = namespaces?.slice(0, VISIBLE_LIMIT) ?? null;

  // 控制面一行数字：拿不到就不显示这一节，不影响落地页的其它内容
  const [stats, setStats] = useState<StatsView | null>(null);
  const loadStats = useCallback(async () => {
    try {
      setStats(await getJson<StatsView>(`${API_PREFIX}/stats`));
    } catch {
      setStats(null);
    }
  }, []);
  useEffect(() => {
    void loadStats();
  }, [loadStats]);

  const [activity, setActivity] = useState<AuditView[] | null>(null);
  const [activityError, setActivityError] = useState<string | null>(null);
  const loadActivity = useCallback(async () => {
    setActivityError(null);
    try {
      const to = new Date();
      const from = new Date(to.getTime() - RECENT_ACTIVITY_DAYS * 24 * 60 * 60 * 1000);
      const params = new URLSearchParams({
        limit: String(RECENT_ACTIVITY_LIMIT),
        from: from.toISOString(),
        to: to.toISOString(),
      });
      const payload = await getJson<AuditListResponse>(`${API_PREFIX}/audits?${params}`);
      setActivity(payload.audits);
    } catch (error) {
      setActivityError(errorMessage(error));
    }
  }, []);
  useEffect(() => {
    if (canReadAudits) void loadActivity();
  }, [canReadAudits, loadActivity]);

  // 5xx 是这条横条的唯一重点：把它从 HTTP 计数里挑出来
  const serverErrors = stats
    ? stats.http
        .filter((row) => row.status.startsWith("5"))
        .reduce((sum, row) => sum + row.count, 0)
    : 0;
  const errorTotal = stats ? stats.errors.reduce((sum, row) => sum + row.count, 0) : 0;
  const displayName = user?.nickname ?? user?.email ?? t("layout.unknownUser");

  const accountDetails = [
    { label: t("overview.email"), value: user?.email ?? <NoneValue /> },
    { label: t("overview.nickname"), value: user?.nickname ?? <NoneValue /> },
    {
      label: t("overview.lastLogin"),
      // 会话里带的是**上一次**登录（首次登录为空），不是本次
      value: user?.lastLoggedAt ? formatStamp(user.lastLoggedAt) : <NoneValue />,
    },
    { label: t("overview.lastLoginIp"), value: user?.lastLoggedIp ?? <NoneValue /> },
  ];

  return (
    <div className="overview-page flex flex-col gap-5">
      <section className="overview-hero">
        <div className="overview-hero__copy">
          <p className="overview-hero__eyebrow">
            <IconCloud aria-hidden />
            {t("overview.hero.kicker")}
          </p>
          <h1 tabIndex={-1} className="page-heading title-display overview-hero__title">
            {t("overview.hero.title", { name: displayName })}
          </h1>
          <p className="overview-hero__subtitle">{t("overview.hero.subtitle")}</p>
        </div>
        {stats ? (
          <div className="overview-hero__status">
            <div className="overview-hero__status-heading">
              <span>{t("overview.stats.title")}</span>
              <span className="overview-hero__uptime">
                {t("overview.stats.hint", { uptime: formatUptime(stats.uptimeSecs) })}
              </span>
            </div>
            <dl className="overview-hero__metrics">
              <div>
                <dt>{t("overview.stats.streams")}</dt>
                <dd>{stats.adsStreams}</dd>
              </div>
              <div>
                <dt>{t("overview.stats.instances")}</dt>
                <dd>{stats.instances}</dd>
              </div>
              <div>
                <dt>{t("overview.stats.5xx")}</dt>
                <dd className={serverErrors > 0 ? "is-danger" : ""}>{serverErrors}</dd>
              </div>
              <div>
                <dt>{t("overview.stats.errors")}</dt>
                <dd className={errorTotal > 0 ? "is-warning" : ""}>{errorTotal}</dd>
              </div>
            </dl>
          </div>
        ) : (
          <div aria-hidden className="overview-hero__orb">
            <span className="overview-hero__orbit" />
            <IconCloud />
          </div>
        )}
      </section>

      <div className="overview-grid">
        <section className="overview-panel overview-panel--spaces">
          <header className="overview-panel__header">
            <div>
              <p className="overview-panel__eyebrow">{t("overview.namespaces.hint")}</p>
              <h2>{t("overview.namespaces")}</h2>
            </div>
            <div className="overview-panel__actions">
              {namespaces ? (
                <span className="overview-space-count">
                  {String(namespaces.length).padStart(2, "0")}
                </span>
              ) : null}
              {namespaces && namespaces.length > VISIBLE_LIMIT ? (
                <Button size="small" type="text" onClick={() => navigate("/namespaces")}>
                  {t("overview.namespaces.all")}
                </Button>
              ) : null}
            </div>
          </header>

          {shown === null ? (
            <p className="overview-state">{t("common.loading")}</p>
          ) : shown.length === 0 ? (
            <div className="overview-state">
              <p>{t("overview.namespaces.empty")}</p>
              <span className="overview-state__hint">{t("overview.namespaces.emptyHint")}</span>
            </div>
          ) : (
            <ul className="overview-space-list">
              {shown.map((item) => (
                <li key={item.id}>
                  <button
                    type="button"
                    className="overview-space-row"
                    onClick={() => navigate(`/namespace/${item.id}/overview`)}
                  >
                    <span aria-hidden className="overview-space-mark">
                      {item.name.slice(0, 1).toUpperCase()}
                    </span>
                    <span className="overview-space-copy">
                      <span className="overview-space-name">
                        {item.name}
                        {item.isDefault ? (
                          <span className="overview-space-badge is-default">
                            {t("namespaces.default")}
                          </span>
                        ) : null}
                        {item.status === "deleting" ? (
                          <span className="overview-space-badge is-deleting">
                            {t("namespaces.deleting")}
                          </span>
                        ) : null}
                      </span>
                      <span className="overview-space-selector">
                        {item.selector ?? t("overview.namespaces.noSelector")}
                      </span>
                    </span>
                    {/* 版本是发布时刻的微秒时间戳：原始值进 title，界面给时间 */}
                    <span className="overview-space-version tnum" title={`version ${item.version}`}>
                      v{formatMicros(item.version)}
                    </span>
                    <IconRight aria-hidden className="overview-space-arrow" />
                  </button>
                </li>
              ))}
            </ul>
          )}
        </section>

        <aside className="overview-aside">
          <section className="overview-panel overview-panel--account">
            <header className="overview-account-heading">
              <UserAvatar size={42} className="overview-account-avatar" />
              <div className="min-w-0">
                <h2>{t("overview.account")}</h2>
                <p className="truncate">{displayName}</p>
              </div>
            </header>
            <dl className="overview-account-details">
              {accountDetails.map((item) => (
                <div key={item.label}>
                  <dt>{item.label}</dt>
                  <dd>{item.value}</dd>
                </div>
              ))}
            </dl>
          </section>

          {stats && stats.errors.length > 0 ? (
            <section className="overview-panel overview-panel--errors">
              <header className="overview-panel__header">
                <div>
                  <p className="overview-panel__eyebrow">{t("overview.stats.title")}</p>
                  <h2>{t("overview.stats.errors")}</h2>
                </div>
              </header>
              <ul className="overview-error-list">
                {stats.errors.slice(0, 3).map((item) => (
                  <li key={`${item.kind}:${item.code}:${item.op}`} className="overview-error-item">
                    <span className="overview-error-code">
                      {item.kind} · {item.code}
                      <small>{item.op}</small>
                    </span>
                    <span className="overview-error-time tnum">
                      {t("overview.stats.errorLine", {
                        count: item.count,
                        ago: formatUptime(item.lastSeenSecs),
                      })}
                    </span>
                  </li>
                ))}
              </ul>
            </section>
          ) : null}
        </aside>
      </div>

      {canReadAudits ? (
        <section className="overview-panel overview-panel--activity">
          <header className="overview-panel__header">
            <div>
              <p className="overview-panel__eyebrow">{t("overview.activity.window")}</p>
              <h2>{t("overview.activity.title")}</h2>
            </div>
            <Button size="small" type="text" onClick={() => navigate("/audits")}>
              {t("overview.activity.open")}
            </Button>
          </header>

          {activity === null && !activityError ? (
            <p className="overview-state">{t("common.loading")}</p>
          ) : activityError ? (
            <div className="overview-state" role="alert">
              <p>{activityError}</p>
              <Button size="small" type="text" onClick={() => void loadActivity()}>
                {t("common.retry")}
              </Button>
            </div>
          ) : activity && activity.length > 0 ? (
            <ol className="overview-activity-list">
              {activity.map((item) => (
                <li key={item.id} className="overview-activity-item">
                  <div className="overview-activity-copy">
                    <div className="overview-activity-topline">
                      <span className="overview-activity-actor">{item.actor}</span>
                      <span className="overview-activity-action">{item.action}</span>
                    </div>
                    <span className="overview-activity-resource">
                      {item.resourceType} · {item.resourceKey}
                    </span>
                  </div>
                  <div className="overview-activity-trailing">
                    <time dateTime={item.createdAt}>{formatStamp(item.createdAt)}</time>
                    <span
                      className={`overview-activity-result ${
                        item.result === "ok" ? "is-success" : "is-failed"
                      }`}
                    >
                      {t(item.result === "ok" ? "audits.result.ok" : "audits.result.failed")}
                    </span>
                  </div>
                </li>
              ))}
            </ol>
          ) : (
            <p className="overview-state">{t("overview.activity.empty")}</p>
          )}
        </section>
      ) : null}
    </div>
  );
}
