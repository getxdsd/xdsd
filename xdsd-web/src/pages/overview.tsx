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

/** 数字统一千分位；指标卡不追求紧凑，先保证可读 */
function formatCount(value: number): string {
  return value.toLocaleString();
}

/** 字节 → 人类可读；0 显示为 `—`，避免“没有流量”和“0 B”混淆 */
function formatBytes(bytes: number): string {
  if (bytes <= 0) return "—";
  const units = ["B", "KiB", "MiB", "GiB"];
  let value = bytes;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return `${value >= 10 || unit === 0 ? Math.round(value) : value.toFixed(1)} ${units[unit]}`;
}

/** 毫秒；没有样本时显示 `—`，小于 1ms 不假装精确 */
function formatMillis(ms: number): string {
  if (ms <= 0) return "—";
  if (ms < 1) return "<1 ms";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  return `${(ms / 1000).toFixed(1)} s`;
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
  // 指标卡只展示“有动作含义”的数字；纯 histogram 不在这里硬算分位，避免误导。
  const qualityTotal = stats ? stats.quality.reduce((sum, row) => sum + row.count, 0) : 0;
  const metricTiles = stats
    ? [
        {
          key: "adsStreams",
          label: t("overview.stats.streams"),
          value: formatCount(stats.adsStreams),
          hint: t("overview.metrics.adsStreamsHint"),
        },
        {
          key: "wsConnections",
          label: t("overview.metrics.wsConnections"),
          value: formatCount(stats.wsConnections),
          hint: t("overview.metrics.wsConnectionsHint"),
        },
        {
          key: "instances",
          label: t("overview.stats.instances"),
          value: formatCount(stats.instances),
          hint: t("overview.metrics.instancesHint"),
        },
        {
          key: "adsResponses",
          label: t("overview.metrics.adsResponses"),
          value: formatCount(stats.adsResponses),
          hint: t("overview.metrics.adsResponsesHint"),
        },
        {
          key: "ackNack",
          label: t("overview.metrics.ackNack"),
          value: `${formatCount(stats.adsAcks)} / ${formatCount(stats.adsNacks)}`,
          hint: t("overview.metrics.ackNackHint"),
          tone: stats.adsNacks > 0 ? "warn" : undefined,
        },
        {
          key: "responseBytes",
          label: t("overview.metrics.responseBytes"),
          value: formatBytes(stats.adsResponseBytes),
          hint: t("overview.metrics.responseBytesHint"),
        },
        {
          key: "snapshotRefreshed",
          label: t("overview.metrics.snapshotRefreshed"),
          value: formatCount(stats.snapshotRefreshed),
          hint: t("overview.metrics.snapshotRefreshedHint"),
        },
        {
          key: "snapshotProblems",
          label: t("overview.metrics.snapshotProblems"),
          value: `${formatCount(stats.snapshotRejected)} / ${formatCount(stats.snapshotReadFailed)}`,
          hint: t("overview.metrics.snapshotProblemsHint", {
            forced: formatCount(stats.snapshotForced),
          }),
          tone:
            stats.snapshotRejected > 0 || stats.snapshotReadFailed > 0 ? "warn" : undefined,
        },
        {
          key: "snapshotAvg",
          label: t("overview.metrics.snapshotAvg"),
          value: formatMillis(stats.snapshotAvgMs),
          hint: t("overview.metrics.snapshotAvgHint"),
        },
        {
          key: "pushSuppressed",
          label: t("overview.metrics.pushSuppressed"),
          value: formatCount(stats.pushSuppressed),
          hint: t("overview.metrics.pushSuppressedHint"),
        },
        {
          key: "pushAckAvg",
          label: t("overview.metrics.pushAckAvg"),
          value: formatMillis(stats.pushAckAvgMs),
          hint: t("overview.metrics.pushAckAvgHint"),
        },
        {
          key: "pushState",
          label: t("overview.metrics.pushState"),
          value: stats.pushPaused
            ? t("overview.metrics.pushStatePaused")
            : t("overview.metrics.pushStateRunning"),
          hint: t("overview.metrics.pushStateHint"),
          tone: stats.pushPaused ? "warn" : undefined,
        },
        {
          key: "dbPool",
          label: t("overview.metrics.dbPool"),
          value: stats.dbPoolMax > 0 ? `${stats.dbPoolSize} / ${stats.dbPoolMax}` : "—",
          hint: t("overview.metrics.dbPoolHint", { idle: stats.dbPoolIdle }),
        },
        {
          key: "rss",
          label: t("overview.metrics.rss"),
          value: formatBytes(stats.processRssBytes),
          hint: t("overview.metrics.rssHint"),
        },
        {
          key: "httpRequests",
          label: t("overview.metrics.httpRequests"),
          value: formatCount(stats.httpRequests),
          hint: t("overview.metrics.httpRequestsHint"),
        },
        {
          key: "5xx",
          label: t("overview.stats.5xx"),
          value: formatCount(serverErrors),
          hint: t("overview.metrics.5xxHint"),
          tone: serverErrors > 0 ? "danger" : undefined,
        },
        {
          key: "errors",
          label: t("overview.stats.errors"),
          value: formatCount(errorTotal),
          hint: t("overview.metrics.errorsHint"),
          tone: errorTotal > 0 ? "warn" : undefined,
        },
        {
          key: "quality",
          label: t("overview.metrics.quality"),
          value: formatCount(qualityTotal),
          hint: t("overview.metrics.qualityHint"),
          tone: qualityTotal > 0 ? "danger" : undefined,
        },
      ]
    : [];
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
        <div aria-hidden className="overview-hero__orb">
          <span className="overview-hero__orbit" />
          <IconCloud />
        </div>
      </section>

      {stats ? (
        <section className="overview-panel overview-panel--metrics">
          <header className="overview-panel__header">
            <div>
              <p className="overview-panel__eyebrow">{t("overview.metrics.eyebrow")}</p>
              <h2>{t("overview.metrics.title")}</h2>
            </div>
            <span className="text-micro text-ink-3">
              {t("overview.metrics.hint", { uptime: formatUptime(stats.uptimeSecs) })}
            </span>
          </header>
          <div className="grid grid-cols-2 gap-2 px-5 py-4 sm:grid-cols-3 lg:grid-cols-5">
            {metricTiles.map((item) => (
              <div
                key={item.key}
                className="min-w-0 rounded-control border border-line-faint bg-subtle px-3 py-2"
              >
                <div className="text-micro text-ink-3">{item.label}</div>
                <div
                  className={`mt-0.5 truncate text-body font-semibold tnum ${
                    item.tone === "danger"
                      ? "text-danger"
                      : item.tone === "warn"
                        ? "text-warn"
                        : "text-ink-1"
                  }`}
                  title={item.value}
                >
                  {item.value}
                </div>
                <div className="mt-0.5 truncate text-micro text-ink-3" title={item.hint}>
                  {item.hint}
                </div>
              </div>
            ))}
          </div>
        </section>
      ) : null}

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
                      {item.version}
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
