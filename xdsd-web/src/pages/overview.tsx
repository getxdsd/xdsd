/**
 * 概览：整合真正全局的数据，提供进入空间与排查系统活动的入口。
 *
 * 控制面状态来自一次 `/stats` 请求；空间列表复用 `useNamespaces()` 缓存。
 * 近期活动只对拥有 `audit:read` 的用户请求全局审计 API，限定最近 7 天 / 5 条，
 * 不逐空间请求，也不展示审计中的 IP 或变更内容。
 */

import { Button, Message } from "@arco-design/web-react";
import { IconCloud, IconRight } from "@arco-design/web-react/icon";
import { useCallback, useEffect, useState } from "react";
import { useNavigate } from "react-router";

import type { AuditListResponse, AuditView, DashboardSummaryResponse, StatsView } from "#/bindings";
import NoneValue from "@/components/NoneValue";
import UserAvatar from "@/components/UserAvatar";
import { useNamespaces } from "@/hooks/useNamespaces";
import { useI18n } from "@/i18n";
import { can, canSystem } from "@/iam";
import { API_PREFIX } from "@/infra/env";
import { errorMessage, getJson, postJson } from "@/infra/http";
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
  const { namespaces, error: namespacesError, refresh: refreshNamespaces } = useNamespaces();
  const canReadAudits = canSystem(permissions, "audit", "read");
  const canReadWebhookHooks = canSystem(permissions, "webhook_hook", "read");
  const canRetryWebhookHooks = canSystem(permissions, "webhook_hook", "write");
  const canReadExpiringTokens =
    namespaces?.some((item) => can(permissions, item.id, "token", "read")) ?? false;

  const shown = namespaces?.slice(0, VISIBLE_LIMIT) ?? null;

  const [readiness, setReadiness] = useState<"checking" | "ready" | "notReady" | "unavailable">(
    "checking",
  );
  const loadReadiness = useCallback(async () => {
    setReadiness("checking");
    try {
      const response = await fetch("/readyz", { cache: "no-store" });
      setReadiness(
        response.status === 200 ? "ready" : response.status === 503 ? "notReady" : "unavailable",
      );
    } catch {
      setReadiness("unavailable");
    }
  }, []);
  useEffect(() => {
    void loadReadiness();
  }, [loadReadiness]);

  // 运行指标是进程启动以来的诊断计数，不作为实时告警展示。
  const [stats, setStats] = useState<StatsView | null>(null);
  const [statsError, setStatsError] = useState<string | null>(null);
  const loadStats = useCallback(async () => {
    setStatsError(null);
    try {
      setStats(await getJson<StatsView>(`${API_PREFIX}/stats`));
    } catch (error) {
      setStats(null);
      setStatsError(errorMessage(error));
    }
  }, []);
  useEffect(() => {
    void loadStats();
  }, [loadStats]);

  const [dashboard, setDashboard] = useState<DashboardSummaryResponse | null>(null);
  const [dashboardError, setDashboardError] = useState<string | null>(null);
  const [retryingDelivery, setRetryingDelivery] = useState<string | null>(null);
  const loadDashboard = useCallback(async () => {
    setDashboardError(null);
    try {
      setDashboard(await getJson<DashboardSummaryResponse>(`${API_PREFIX}/dashboard`));
    } catch (error) {
      setDashboard(null);
      setDashboardError(errorMessage(error));
    }
  }, []);
  useEffect(() => {
    void loadDashboard();
  }, [loadDashboard]);

  const retryWebhookDelivery = async (webhookId: string, deliveryId: string) => {
    setRetryingDelivery(deliveryId);
    try {
      await postJson<null>(
        `${API_PREFIX}/webhook-hooks/${webhookId}/deliveries/${deliveryId}/retry`,
        {},
      );
      Message.success(t("overview.webhookFailures.retryDone"));
      await loadDashboard();
    } catch (error) {
      Message.error(errorMessage(error));
    } finally {
      setRetryingDelivery(null);
    }
  };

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
          tone: stats.snapshotRejected > 0 || stats.snapshotReadFailed > 0 ? "warn" : undefined,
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
  const serviceHealthStateLabels = {
    degraded: t("overview.serviceHealth.state.degraded"),
    down: t("overview.serviceHealth.state.down"),
  };
  const deletionPhaseLabels: Record<string, string> = {
    queued: t("overview.deletionJobs.phase.queued"),
    marking: t("overview.deletionJobs.phase.marking"),
    waiting_data_plane: t("overview.deletionJobs.phase.waiting_data_plane"),
    purging_redis: t("overview.deletionJobs.phase.purging_redis"),
    purging_db: t("overview.deletionJobs.phase.purging_db"),
    degraded: t("overview.deletionJobs.phase.degraded"),
  };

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
        <section className="overview-hero__status" aria-label={t("overview.status.title")}>
          <div className="overview-hero__status-heading">
            <span>{t("overview.status.title")}</span>
            <span className={`overview-readiness is-${readiness}`}>
              <span aria-hidden className="overview-readiness__dot" />
              {t(`overview.status.${readiness}`)}
            </span>
          </div>
          <dl className="overview-hero__metrics">
            <div>
              <dt>{t("overview.status.namespaces")}</dt>
              <dd>
                {namespacesError
                  ? t("overview.status.unavailable")
                  : namespaces === null
                    ? "—"
                    : formatCount(namespaces.length)}
              </dd>
            </div>
            <div>
              <dt>{t("overview.status.instances")}</dt>
              <dd>
                {dashboardError
                  ? t("overview.status.unavailable")
                  : dashboard?.onlineInstances === null
                    ? t("overview.status.unavailable")
                    : dashboard
                      ? formatCount(dashboard.onlineInstances)
                      : "—"}
              </dd>
            </div>
          </dl>
        </section>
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

          {shown === null && namespacesError ? (
            <div className="overview-state" role="alert">
              <p>{namespacesError}</p>
              <Button
                size="small"
                type="text"
                onClick={() => void refreshNamespaces().catch(() => {})}
              >
                {t("common.retry")}
              </Button>
            </div>
          ) : shown === null ? (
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

          <section className="overview-panel">
            <header className="overview-panel__header">
              <div>
                <p className="overview-panel__eyebrow">{t("overview.serviceHealth.eyebrow")}</p>
                <h2>{t("overview.serviceHealth.title")}</h2>
              </div>
            </header>
            {dashboardError ? (
              <div className="overview-state" role="alert">
                <p>{dashboardError}</p>
                <Button size="small" type="text" onClick={() => void loadDashboard()}>
                  {t("common.retry")}
                </Button>
              </div>
            ) : dashboard === null ? (
              <p className="overview-state">{t("common.loading")}</p>
            ) : (
              <>
                <div className="grid grid-cols-2 gap-2 px-5 pt-4 sm:grid-cols-4">
                  {(["up", "degraded", "down", "unknown"] as const).map((state) => (
                    <div
                      key={state}
                      className="rounded-control border border-line-faint bg-subtle px-3 py-2"
                    >
                      <div className="text-micro text-ink-3">
                        {t(`overview.serviceHealth.${state}`)}
                      </div>
                      <div
                        className={`mt-0.5 text-body font-semibold tnum ${
                          state === "down"
                            ? "text-danger"
                            : state === "degraded"
                              ? "text-warn"
                              : "text-ink-1"
                        }`}
                      >
                        {formatCount(dashboard.serviceHealth[state])}
                      </div>
                    </div>
                  ))}
                </div>
                {dashboard.serviceHealth.anomalies.length > 0 ? (
                  <ul className="overview-error-list">
                    {dashboard.serviceHealth.anomalies.slice(0, 5).map((item) => (
                      <li
                        key={`${item.namespaceId}:${item.serviceId}`}
                        className="overview-error-item"
                      >
                        <button
                          type="button"
                          className="overview-error-code text-left hover:text-brand"
                          onClick={() =>
                            navigate(`/namespace/${item.namespaceId}/services/${item.serviceId}`)
                          }
                        >
                          {item.serviceName}
                          <small>
                            {item.namespaceName} ·{" "}
                            {serviceHealthStateLabels[item.state === "down" ? "down" : "degraded"]}·{" "}
                            {t("overview.serviceHealth.instances", {
                              healthy: item.healthyInstances,
                              total: item.totalInstances,
                            })}
                          </small>
                        </button>
                      </li>
                    ))}
                  </ul>
                ) : dashboard.serviceHealth.total === 0 ? (
                  <p className="overview-state">{t("overview.serviceHealth.empty")}</p>
                ) : dashboard.serviceHealth.unknown > 0 ? (
                  <p className="overview-state">
                    {t("overview.serviceHealth.unknownHint", {
                      count: dashboard.serviceHealth.unknown,
                    })}
                  </p>
                ) : (
                  <p className="overview-state">{t("overview.serviceHealth.allHealthy")}</p>
                )}
              </>
            )}
          </section>

          {canReadExpiringTokens ? (
            <section className="overview-panel">
              <header className="overview-panel__header">
                <div>
                  <p className="overview-panel__eyebrow">{t("overview.expiringTokens.window")}</p>
                  <h2>{t("overview.expiringTokens.title")}</h2>
                </div>
              </header>
              {dashboardError ? (
                <div className="overview-state" role="alert">
                  <p>{dashboardError}</p>
                  <Button size="small" type="text" onClick={() => void loadDashboard()}>
                    {t("common.retry")}
                  </Button>
                </div>
              ) : dashboard === null ? (
                <p className="overview-state">{t("common.loading")}</p>
              ) : dashboard.expiringTokens.length === 0 ? (
                <p className="overview-state">{t("overview.expiringTokens.empty")}</p>
              ) : (
                <ul className="overview-error-list">
                  {dashboard.expiringTokens.map((token) => (
                    <li key={token.tokenId} className="overview-error-item">
                      <button
                        type="button"
                        className="overview-error-code text-left hover:text-brand"
                        onClick={() => navigate(`/namespace/${token.namespaceId}/access`)}
                      >
                        {token.name}
                        <small>{token.namespaceName}</small>
                      </button>
                      <time
                        className="overview-error-time tnum"
                        dateTime={token.expiresAt}
                        title={token.expiresAt}
                      >
                        {formatStamp(token.expiresAt)}
                      </time>
                    </li>
                  ))}
                </ul>
              )}
            </section>
          ) : null}

          <section className="overview-panel overview-panel--push-failures">
            <header className="overview-panel__header">
              <div>
                <p className="overview-panel__eyebrow">{t("overview.pushFailures.window")}</p>
                <h2>{t("overview.pushFailures.title")}</h2>
              </div>
            </header>
            {dashboardError ? (
              <div className="overview-state" role="alert">
                <p>{dashboardError}</p>
                <Button size="small" type="text" onClick={() => void loadDashboard()}>
                  {t("common.retry")}
                </Button>
              </div>
            ) : dashboard === null ? (
              <p className="overview-state">{t("common.loading")}</p>
            ) : dashboard.pushFailures.length === 0 ? (
              <p className="overview-state">{t("overview.pushFailures.empty")}</p>
            ) : (
              <ul className="overview-error-list">
                {dashboard.pushFailures.slice(0, 5).map((item) => (
                  <li key={`${item.namespaceId}:${item.version}`} className="overview-error-item">
                    <button
                      type="button"
                      className="overview-error-code text-left hover:text-brand"
                      onClick={() => navigate(`/namespace/${item.namespaceId}/activity`)}
                    >
                      {item.namespaceName}
                      <small>
                        {t("overview.pushFailures.version", { version: item.version })} ·{" "}
                        {t("overview.pushFailures.nacks", { count: item.nackCount })}
                      </small>
                    </button>
                    <time
                      className="overview-error-time tnum"
                      dateTime={item.updatedAt}
                      title={item.updatedAt}
                    >
                      {formatStamp(item.updatedAt)}
                    </time>
                  </li>
                ))}
              </ul>
            )}
          </section>

          {canReadWebhookHooks ? (
            <section className="overview-panel">
              <header className="overview-panel__header">
                <div>
                  <p className="overview-panel__eyebrow">{t("overview.webhookFailures.window")}</p>
                  <h2>{t("overview.webhookFailures.title")}</h2>
                </div>
              </header>
              {dashboardError ? (
                <div className="overview-state" role="alert">
                  <p>{dashboardError}</p>
                  <Button size="small" type="text" onClick={() => void loadDashboard()}>
                    {t("common.retry")}
                  </Button>
                </div>
              ) : dashboard === null ? (
                <p className="overview-state">{t("common.loading")}</p>
              ) : dashboard.webhookFailures.length === 0 ? (
                <p className="overview-state">{t("overview.webhookFailures.empty")}</p>
              ) : (
                <ul className="overview-error-list">
                  {dashboard.webhookFailures.slice(0, 5).map((item) => (
                    <li key={item.deliveryId} className="overview-error-item">
                      <span className="overview-error-code">
                        {item.webhookName} · {item.event}
                        <small>
                          {t("overview.webhookFailures.attempts", { count: item.attempts })}
                          {item.httpCode === null ? "" : ` · HTTP ${item.httpCode}`}
                        </small>
                      </span>
                      <span className="flex items-center gap-2">
                        <time
                          className="overview-error-time tnum"
                          dateTime={item.createdAt}
                          title={item.createdAt}
                        >
                          {formatStamp(item.createdAt)}
                        </time>
                        {canRetryWebhookHooks ? (
                          <Button
                            size="mini"
                            type="text"
                            loading={retryingDelivery === item.deliveryId}
                            disabled={retryingDelivery !== null}
                            onClick={() =>
                              void retryWebhookDelivery(item.webhookId, item.deliveryId)
                            }
                          >
                            {t("overview.webhookFailures.retry")}
                          </Button>
                        ) : null}
                      </span>
                    </li>
                  ))}
                </ul>
              )}
            </section>
          ) : null}

          <section className="overview-panel">
            <header className="overview-panel__header">
              <div>
                <p className="overview-panel__eyebrow">{t("overview.deletionJobs.eyebrow")}</p>
                <h2>{t("overview.deletionJobs.title")}</h2>
              </div>
              <Button size="small" type="text" onClick={() => navigate("/namespaces")}>
                {t("overview.deletionJobs.open")}
              </Button>
            </header>
            {dashboardError ? (
              <div className="overview-state" role="alert">
                <p>{dashboardError}</p>
                <Button size="small" type="text" onClick={() => void loadDashboard()}>
                  {t("common.retry")}
                </Button>
              </div>
            ) : dashboard === null ? (
              <p className="overview-state">{t("common.loading")}</p>
            ) : dashboard.deletionJobs.length === 0 ? (
              <p className="overview-state">{t("overview.deletionJobs.empty")}</p>
            ) : (
              <ul className="overview-error-list">
                {dashboard.deletionJobs.map((job) => (
                  <li key={job.jobId} className="overview-error-item">
                    <span className="overview-error-code">
                      {job.namespaceName}
                      <small>{deletionPhaseLabels[job.phase] ?? job.phase}</small>
                    </span>
                    <time
                      className="overview-error-time tnum"
                      dateTime={job.updatedAt}
                      title={job.startedAt}
                    >
                      {formatStamp(job.updatedAt)}
                    </time>
                  </li>
                ))}
              </ul>
            )}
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

      <details className="overview-panel overview-panel--metrics">
        <summary className="overview-panel__header overview-metrics-summary">
          <div>
            <p className="overview-panel__eyebrow">{t("overview.metrics.eyebrow")}</p>
            <h2>{t("overview.metrics.title")}</h2>
          </div>
          <span className="text-micro text-ink-3">
            {stats
              ? t("overview.metrics.hint", { uptime: formatUptime(stats.uptimeSecs) })
              : statsError
                ? t("overview.metrics.unavailable")
                : t("common.loading")}
          </span>
        </summary>
        {stats ? (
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
        ) : statsError ? (
          <div className="overview-state" role="alert">
            <p>{statsError}</p>
            <Button size="small" type="text" onClick={() => void loadStats()}>
              {t("common.retry")}
            </Button>
          </div>
        ) : (
          <p className="overview-state">{t("common.loading")}</p>
        )}
      </details>
    </div>
  );
}
