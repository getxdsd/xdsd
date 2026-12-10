/**
 * 实例：某个服务此刻在线的实例
 *
 * 数据来自 Redis 注册快照（`GET /namespaces/{ns}/instances`）：接口按空间一次返回全部
 * 实例，这一页只留路径里那个服务的。快照回答的是「此刻谁还活着」，过期由 TTL 判定，
 * 所以**没有注册时间与上次心跳**——注册表不维护这两个值，硬造一列只会让人以为那是准的。
 *
 * 入口只有一个：服务列表里该服务名右侧的实例数。因此这一页不提供筛选、列表也不重复
 * 显示服务名——上下文全在路径里（`/namespace/{ns}/services/{service}/instances`）。
 *
 * 进程内没有注册表连接时后端回 503，这一页要如实说「查不了」，不能显示成空列表。
 */

import { Button, Drawer } from "@arco-design/web-react";
import { IconLeft, IconRefresh } from "@arco-design/web-react/icon";
import { useCallback, useEffect, useRef, useState } from "react";
import { Link, useParams } from "react-router";

import type {
  AvailabilityListResponse,
  AvailabilityView,
  InstanceEventView,
  InstanceListResponse,
  InstanceRunView,
  InstanceSummary,
  ServiceListResponse,
  ServiceView,
} from "#/bindings";
import PageShell from "@/components/PageShell";
import { useI18n } from "@/i18n";
import { formatUptime } from "@/infra/datetime";
import { API_PREFIX } from "@/infra/env";
import { errorMessage, getJson, HttpError } from "@/infra/http";

/** 可用性窗口：与后端默认值一致，超了要显式传参 */
const AVAILABILITY_DAYS = 30;

/** 事件类型 → 文案键。写成查表而不是拼字符串：i18n 的键是字面量联合类型。 */
const EVENT_KEY = {
  registered: "instances.event.registered",
  restarted: "instances.event.restarted",
  recovered: "instances.event.recovered",
  heartbeat_lost: "instances.event.heartbeat_lost",
  deregistered: "instances.event.deregistered",
} as const;

/** 事件类型 → 圆点颜色。重启与心跳丢失是「出过问题」，要和正常生命周期区分开。 */
const EVENT_TONE: Record<string, string> = {
  registered: "var(--tone-ok)",
  recovered: "var(--tone-ok)",
  restarted: "var(--tone-warn)",
  heartbeat_lost: "var(--tone-danger)",
  deregistered: "var(--tone-idle)",
};

/** RFC3339 → 本地时间，精确到秒：事件之间常常只差几十秒，分钟精度会把它们挤在一起 */
function formatEventTime(value: string): string {
  const at = new Date(value);
  if (Number.isNaN(at.getTime())) return value;
  return at.toLocaleString(undefined, {
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

export default function InstancesPage() {
  const { nsId = "", service = "" } = useParams();
  const { t } = useI18n();

  const [instances, setInstances] = useState<InstanceSummary[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [unavailable, setUnavailable] = useState(false);
  /** 服务级数据：这一页同时是这个服务的详情页 */
  const [serviceInfo, setServiceInfo] = useState<ServiceView | null>(null);
  const [serviceUptime, setServiceUptime] = useState<AvailabilityView | null>(null);

  /** 打开的历史：`null` = 抽屉关闭 */
  const [history, setHistory] = useState<{
    key: string;
    events: InstanceEventView[];
    runs: InstanceRunView[];
  } | null>(null);
  const [historyError, setHistoryError] = useState<string | null>(null);

  /** 请求序号：切服务/空间时旧响应可能后到，不能让它覆盖新页面 */
  const loadSeq = useRef(0);
  const historySeq = useRef(0);
  /** 当前服务级面板展示的是哪个服务；只在换服务时清空，刷新按钮不该让它闪一下 */
  const infoFor = useRef<string | null>(null);

  const load = useCallback(async () => {
    const seq = ++loadSeq.current;
    setError(null);
    setUnavailable(false);
    // 换服务时先清掉上一份服务级数据：新服务若不在列表里，不能留着旧的标题
    if (infoFor.current !== service) {
      infoFor.current = service;
      setServiceInfo(null);
      setServiceUptime(null);
    }
    try {
      const payload = await getJson<InstanceListResponse>(
        `${API_PREFIX}/namespaces/${nsId}/instances`,
      );
      if (seq !== loadSeq.current) return;
      // 接口是空间级的：服务维度收在这一层，页面不再有筛选状态
      setInstances(payload.instances.filter((item) => item.service === service));

      // 服务级数据：失败不打断实例列表——列表是主体，概览是补充
      try {
        const list = await getJson<ServiceListResponse>(
          `${API_PREFIX}/namespaces/${nsId}/services`,
        );
        const found = list.services.find((item) => item.name === service) ?? null;
        if (seq !== loadSeq.current) return;
        setServiceInfo(found);
        if (found) {
          const availability = await getJson<AvailabilityListResponse>(
            `${API_PREFIX}/namespaces/${nsId}/availability?serviceIds=${found.id}&days=${AVAILABILITY_DAYS}`,
          );
          if (seq === loadSeq.current) setServiceUptime(availability.services[0] ?? null);
        }
      } catch {
        // 概览拿不到就不显示，不影响实例列表
      }
    } catch (err) {
      if (seq !== loadSeq.current) return;
      // 503 = 这个部署没接注册表，与「没有实例」是两件事
      if (err instanceof HttpError && err.status === 503) {
        setUnavailable(true);
        setInstances([]);
        return;
      }
      setError(errorMessage(err));
    }
  }, [nsId, service]);

  useEffect(() => {
    void load();
  }, [load]);

  /**
   * 打开一个实例的历史。
   *
   * 失败**不清空已有列表**：历史是附加信息，拿不到就说拿不到，不把整页打成错误态。
   */
  const openHistory = useCallback(
    async (instanceKey: string) => {
      const seq = ++historySeq.current;
      setHistoryError(null);
      setHistory({ key: instanceKey, events: [], runs: [] });
      try {
        // 两件事一起拿：事件回答「发生了什么」，可用性回答「在线了多久」
        const base = `${API_PREFIX}/namespaces/${nsId}/instances/${encodeURIComponent(instanceKey)}`;
        const [events, availability] = await Promise.all([
          getJson<{ events: InstanceEventView[] }>(`${base}/events`),
          getJson<{ runs: InstanceRunView[] }>(`${base}/availability?days=${AVAILABILITY_DAYS}`),
        ]);
        if (seq === historySeq.current) {
          setHistory({ key: instanceKey, events: events.events, runs: availability.runs });
        }
      } catch (err) {
        if (seq === historySeq.current) setHistoryError(errorMessage(err));
      }
    },
    [nsId],
  );

  return (
    <PageShell
      title={t("instances.titleOf", { service })}
      description={t("instances.description")}
      actions={
        <>
          <Link
            to={`/namespace/${nsId}/services`}
            className="inline-flex h-6 items-center gap-1 rounded-tag px-1.5 text-meta text-ink-2 hover:bg-subtle hover:text-brand"
          >
            <IconLeft />
            {t("instances.back")}
          </Link>
          <Button
            icon={<IconRefresh />}
            size="small"
            aria-label={t("common.refresh")}
            onClick={() => void load()}
          />
        </>
      }
    >
      {/* 服务级概览：这页既是实例列表，也是这个服务的详情 */}
      {serviceInfo ? (
        <div className="mb-3 flex flex-col gap-2 rounded-panel border border-line bg-panel px-5 py-3 shadow-panel">
          <div className="flex flex-wrap items-center gap-x-4 gap-y-1">
            <span className="text-body font-medium text-ink-1">{serviceInfo.name}</span>
            {Object.entries(serviceInfo.tags).length > 0 ? (
              <span className="flex flex-wrap items-center gap-1">
                {Object.entries(serviceInfo.tags).map(([key, value]) => (
                  <span
                    key={key}
                    className="inline-flex h-5 items-center rounded-tag bg-subtle px-1.5 font-mono text-micro text-ink-2"
                  >
                    {key}={value}
                  </span>
                ))}
              </span>
            ) : null}
            <span className="text-micro text-ink-3">
              {t("instances.service.registered")} {formatEventTime(serviceInfo.createdAt)}
            </span>
            <span className="ml-auto font-mono text-micro text-ink-3" title={serviceInfo.id}>
              {t("instances.ids.service")} {serviceInfo.id}
            </span>
          </div>

          <div className="flex flex-wrap items-center gap-x-5 gap-y-1 text-micro text-ink-3">
            <span>
              {t("instances.service.uptime30d")}{" "}
              <span
                className="tnum text-meta font-medium"
                style={{ color: serviceUptime?.uptime == null ? "var(--tone-idle)" : undefined }}
              >
                {serviceUptime?.uptime == null
                  ? "—"
                  : `${(serviceUptime.uptime * 100).toFixed(2)}%`}
              </span>
            </span>
            {serviceUptime && serviceUptime.peakInstances > 0 ? (
              <span>{t("services.uptime.peak", { count: serviceUptime.peakInstances })}</span>
            ) : null}
            <span>
              {t("instances.service.live")}{" "}
              <span className="tnum text-meta text-ink-2">{instances?.length ?? 0}</span>
            </span>
            {serviceInfo.description ? (
              <span className="truncate text-ink-3">{serviceInfo.description}</span>
            ) : null}
          </div>
        </div>
      ) : null}

      {unavailable ? (
        <div className="rounded-panel border border-dashed border-line-strong bg-subtle px-5 py-4">
          <p className="text-body font-medium text-ink-1">{t("instances.unavailable.title")}</p>
          <p className="mt-1 text-meta text-ink-3">{t("instances.unavailable.hint")}</p>
        </div>
      ) : (
        <div className="rounded-panel border border-line bg-panel shadow-panel">
          <div className="flex items-center border-b border-line-faint px-5 py-2.5">
            <span className="text-micro text-ink-3">
              {instances === null ? "" : t("instances.count", { count: instances.length })}
            </span>
          </div>

          {error ? (
            <div
              role="status"
              className="flex items-center justify-between gap-3 bg-subtle px-5 py-2 text-meta text-ink-1 shadow-[inset_3px_0_0_var(--tone-danger)]"
            >
              <span className="truncate">{error}</span>
              <Button className="ghost-btn" type="text" size="small" onClick={() => void load()}>
                {t("common.retry")}
              </Button>
            </div>
          ) : null}

          <div className="flex flex-col">
            {(instances ?? []).map((item) => {
              const tone =
                item.lastPush === null
                  ? "var(--tone-idle)"
                  : item.lastPush.acked
                    ? "var(--tone-ok)"
                    : "var(--tone-danger)";
              return (
                <div
                  key={item.instanceKey}
                  className="group flex items-start gap-3 border-b border-line-faint px-5 py-2.5 last:border-b-0 hover:bg-subtle"
                >
                  {/* 状态点跟的是「控制面推过去的东西它认没认」，不是实例自身的健康 */}
                  <span
                    className="mt-1.5 size-2 shrink-0 rounded-full"
                    style={{ background: tone }}
                  />

                  <div className="flex min-w-0 flex-1 flex-col gap-0.5">
                    <div className="flex items-baseline gap-2">
                      <span className="truncate font-mono text-body text-ink-1">
                        {item.endpoint}
                      </span>
                      {/* 回执紧贴地址：判断「这个地址认没认下配置」时视线不用横跨整行 */}
                      {item.lastPush === null ? (
                        <span className="shrink-0 text-micro text-ink-3">
                          {t("instances.push.none")}
                        </span>
                      ) : (
                        <span
                          className={`shrink-0 rounded-tag px-1.5 text-micro font-medium ${item.lastPush.acked ? "bg-[var(--tone-ok-soft)] text-ok" : "bg-[var(--tone-danger-soft)] text-danger"}`}
                        >
                          {item.lastPush.acked
                            ? t("instances.push.acked")
                            : t("instances.push.nacked")}
                          <span className="ml-1.5 font-normal text-ink-3 tnum">
                            {t("instances.push.detail", {
                              version: item.lastPush.version,
                              ago: formatUptime(item.lastPush.atSecs),
                            })}
                          </span>
                        </span>
                      )}
                    </div>

                    <div className="flex flex-wrap items-center gap-x-3 gap-y-0.5 text-micro text-ink-3">
                      {/* 所有 ID 都摆出来：调试时要能直接拿去搜日志、对数据 */}
                      <span>
                        <span className="text-ink-3">{t("instances.ids.instance")} </span>
                        <span className="font-mono break-all text-ink-2">{item.instanceId}</span>
                      </span>
                      <span>
                        <span className="text-ink-3">{t("instances.ids.key")} </span>
                        <span className="font-mono break-all text-ink-2">{item.instanceKey}</span>
                      </span>
                      <span className="tnum">
                        {t("instances.col.weight")} {item.weight}
                      </span>
                      <span>
                        <span className="text-ink-3">{t("instances.lifecycle.status")} </span>
                        <span className={item.status === "active" ? "text-ok" : "text-ink-3"}>
                          {item.status === "active"
                            ? t("instances.lifecycle.active")
                            : t("instances.lifecycle.offline")}
                        </span>
                      </span>
                      <span className="tnum">
                        <span className="text-ink-3">{t("instances.lifecycle.restarts")} </span>
                        {item.restartCount}
                      </span>
                      <span className="tnum">
                        <span className="text-ink-3">{t("instances.lifecycle.seen")} </span>
                        {formatEventTime(item.lastSeenAt)}
                      </span>
                      <span className="tnum">
                        <span className="text-ink-3">{t("instances.lifecycle.registered")} </span>
                        {formatEventTime(item.registeredAt)}
                      </span>
                      {item.clientAddr ? (
                        <span className="font-mono">
                          <span className="text-ink-3">{t("instances.lifecycle.client")} </span>
                          {item.clientAddr}
                        </span>
                      ) : null}
                      {item.offlineAt ? (
                        <span className="tnum">
                          <span className="text-ink-3">{t("instances.lifecycle.offlineAt")} </span>
                          {formatEventTime(item.offlineAt)}
                          {item.offlineReason ? ` · ${item.offlineReason}` : ""}
                        </span>
                      ) : null}
                      {item.tags.length > 0 ? (
                        <span className="flex flex-wrap items-center gap-1">
                          {item.tags.map((tag) => (
                            <span
                              key={tag}
                              className="inline-flex h-5 items-center rounded-tag bg-subtle px-1.5 font-mono text-micro text-ink-2"
                            >
                              {tag}
                            </span>
                          ))}
                        </span>
                      ) : null}
                      {item.healthCheckUrl ? (
                        <span
                          className="max-w-[260px] truncate font-mono"
                          title={item.healthCheckUrl}
                        >
                          {item.healthCheckUrl}
                        </span>
                      ) : null}
                    </div>
                  </div>

                  <button
                    type="button"
                    className="shrink-0 self-center text-micro text-ink-3 transition-colors hover:text-brand"
                    onClick={() => void openHistory(item.instanceKey)}
                  >
                    {t("instances.col.history")} →
                  </button>
                </div>
              );
            })}
          </div>
        </div>
      )}

      {/* 生命周期时间线：回答「这个实例为什么重启了三次」 */}
      <Drawer
        visible={history !== null}
        title={t("instances.history.title")}
        width={520}
        footer={null}
        unmountOnExit
        onCancel={() => {
          // 关掉抽屉时把在飞的请求作废，否则它回来会把抽屉重新打开
          historySeq.current += 1;
          setHistory(null);
        }}
      >
        {history ? (
          <div className="flex flex-col gap-4">
            {/* 标题就是查询键（hash）：服务端只保留 hash，认实例看 client_addr */}
            <div className="flex flex-col gap-0.5">
              <span className="text-body font-medium text-ink-1">{history.key}</span>
              <span className="font-mono text-micro break-all text-ink-3" title={history.key}>
                {history.key}
              </span>
            </div>

            {historyError ? (
              <div
                role="status"
                className="rounded-panel bg-subtle px-3 py-2 text-meta text-ink-1 shadow-[inset_3px_0_0_var(--tone-danger)]"
              >
                {historyError}
              </div>
            ) : null}

            {history.runs.length > 0 ? (
              <div className="flex flex-col gap-1.5 rounded-panel bg-subtle px-3 py-2">
                <span className="text-micro text-ink-3">
                  {t("instances.uptime.title", { days: String(AVAILABILITY_DAYS) })}
                </span>
                {history.runs.map((run) => (
                  <div key={run.instanceId} className="flex items-baseline justify-between gap-2">
                    <span className="font-mono text-micro text-ink-2" title={run.instanceId}>
                      {run.instanceId.slice(0, 8)}…
                    </span>
                    <span className="shrink-0 text-micro text-ink-2 tnum">
                      {t("instances.uptime.line", {
                        online: formatUptime(run.checkedSec),
                        uptime: run.uptime === null ? "—" : `${(run.uptime * 100).toFixed(1)}%`,
                      })}
                    </span>
                  </div>
                ))}
                <span className="text-micro text-ink-3">{t("instances.uptime.scope")}</span>
              </div>
            ) : null}

            {history.events.length === 0 ? (
              <p className="text-meta text-ink-3">
                {historyError ? "" : t("instances.history.empty")}
              </p>
            ) : (
              <ol className="flex flex-col">
                {history.events.map((event, index) => (
                  <li key={event.id} className="flex gap-3">
                    {/* 竖线 + 圆点：纯 CSS，时间线上不引图表库 */}
                    <div className="flex flex-col items-center pt-1.5">
                      <span
                        className="size-2 shrink-0 rounded-full"
                        style={{
                          background: EVENT_TONE[event.eventType] ?? "var(--tone-idle)",
                        }}
                      />
                      {index < history.events.length - 1 ? (
                        <span className="w-px flex-1 bg-line-faint" />
                      ) : null}
                    </div>
                    <div className="flex min-w-0 flex-col gap-0.5 pb-3">
                      <span className="text-meta text-ink-1">
                        {t(
                          EVENT_KEY[event.eventType as keyof typeof EVENT_KEY] ??
                            "instances.event.registered",
                        )}
                      </span>
                      <span className="text-micro text-ink-3 tnum">
                        {formatEventTime(event.createdAt)}
                      </span>
                      {Object.keys(event.detail).length > 0 ? (
                        <span className="flex flex-wrap gap-1 pt-0.5">
                          {Object.entries(event.detail).map(([k, v]) => (
                            <span
                              key={k}
                              className="inline-flex items-center rounded-tag bg-subtle px-1.5 font-mono text-micro text-ink-2"
                            >
                              {k}={String(v)}
                            </span>
                          ))}
                        </span>
                      ) : null}
                    </div>
                  </li>
                ))}
              </ol>
            )}

            <p className="text-micro text-ink-3">{t("instances.history.hint")}</p>
          </div>
        ) : null}
      </Drawer>
    </PageShell>
  );
}
