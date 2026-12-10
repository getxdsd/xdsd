/**
 * 服务：空间内的服务清单（策略目标的来源）
 *
 * 服务由实例注册时自动建行，这里不提供「新建」——手工造一个没人上报的服务只会
 * 让策略目标悬空。能做的是看、删（实例下次上报会自动重建）。
 *
 * 详情工作台带**生效回显**：这个服务当前命中哪些策略、每个字段的值来自哪条策略的
 * 哪一版、被谁覆盖。排障时第一个要问的就是这个，没有它只能翻库猜。
 */

import { Button, Form, Input, Message, Modal, Radio, Table, Tooltip } from "@arco-design/web-react";
import {
  IconCopy,
  IconDelete,
  IconEdit,
  IconRefresh,
  IconSearch,
} from "@arco-design/web-react/icon";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Link, useNavigate, useParams } from "react-router";

import type {
  AvailabilityView,
  EffectiveFieldView,
  EffectivePolicyResponse,
  InstanceListResponse,
  InstanceSummary,
  ServiceListResponse,
  ServicePushResultListResponse,
  ServiceView,
} from "#/bindings";
import PageShell from "@/components/PageShell";
import { useNamespaces } from "@/hooks/useNamespaces";
import { useI18n } from "@/i18n";
import { can } from "@/iam";
import { API_PREFIX } from "@/infra/env";
import { deleteJson, errorMessage, getJson, putJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

/** 秒数 → 紧凑时长（`48m` / `7h` / `720h`）。可用性的分母用它，一眼看到量级。 */
function formatUptime(secs: number): string {
  if (secs < 60) return `${Math.round(secs)}s`;
  const minutes = Math.floor(secs / 60);
  if (minutes < 60) return `${minutes}m`;
  return `${Math.floor(minutes / 60)}h`;
}

/** RFC3339 → 本地时间，精确到分钟 */
function formatStamp(value: string): string {
  const time = new Date(value);
  if (Number.isNaN(time.getTime())) return value;
  return time.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

/** 列表卡片窗口；详情日历单独展示近 365 天。 */
const UPTIME_DAYS = 30;
const YEAR_DAYS = 365;

/** 档位 → CSS 变量。未观测用 idle，不要用灰白以外的颜色冒充状态。 */
const TONE: Record<string, string> = {
  up: "var(--tone-ok)",
  degraded: "var(--tone-warn)",
  down: "var(--tone-danger)",
  unknown: "var(--tone-idle)",
};

/** 档位 → 文案键。写成查表而不是模板拼接：i18n 的 key 是字面量联合类型，拼不出来。 */
const GRADE_KEY = {
  up: "services.uptime.up",
  degraded: "services.uptime.degraded",
  down: "services.uptime.down",
  unknown: "services.uptime.unknown",
} as const;

const DETAIL_SECTIONS = [
  { id: "overview", label: "services.detail.section.overview" },
  { id: "instances", label: "services.detail.section.instances" },
  { id: "availability", label: "services.detail.section.availability" },
  { id: "xds", label: "services.detail.section.xds" },
  { id: "pushes", label: "services.detail.section.pushes" },
  { id: "policies", label: "services.detail.section.policies" },
] as const;

/**
 * 30 个格子，从最早到今天。
 *
 * 后端只返回**有记录的天**（没观测的那天由前端补灰），所以这里按日期对齐而不是
 * 直接遍历返回数组——否则一个刚建三天的服务，色带就只有三格，看着像「历史很短」。
 */
function uptimeBars(
  view: AvailabilityView | undefined,
  days: number,
): {
  day: string;
  state: string;
  checkedSec: number;
  healthySec: number;
  peakInstances: number;
}[] {
  const byDay = new Map((view?.days ?? []).map((row) => [row.day, row]));
  const now = new Date();
  const bars: {
    day: string;
    state: string;
    checkedSec: number;
    healthySec: number;
    peakInstances: number;
  }[] = [];
  for (let offset = days - 1; offset >= 0; offset -= 1) {
    const at = new Date(
      Date.UTC(now.getUTCFullYear(), now.getUTCMonth(), now.getUTCDate() - offset),
    );
    const day = at.toISOString().slice(0, 10);
    const row = byDay.get(day);
    bars.push({
      day,
      state: row?.state ?? "unknown",
      checkedSec: row?.checkedSec ?? 0,
      healthySec: row?.healthySec ?? 0,
      peakInstances: row?.peakInstances ?? 0,
    });
  }
  return bars;
}

function uptimeCalendar(
  view: AvailabilityView | null,
): { key: string; bar: ReturnType<typeof uptimeBars>[number] | null }[] {
  const bars = uptimeBars(view ?? undefined, YEAR_DAYS);
  const firstDay = bars[0]?.day;
  const padding = firstDay ? new Date(`${firstDay}T00:00:00Z`).getUTCDay() : 0;
  const weekdays = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
  return [
    ...weekdays.slice(0, padding).map((day) => ({ key: `padding-${day}`, bar: null })),
    ...bars.map((bar) => ({ key: bar.day, bar })),
  ];
}

/** 可用率：没有观测时给 `—`，不能显示 0%（那会被读成「全挂了」）。 */
function uptimeText(view: AvailabilityView | undefined): string {
  if (!view || view.uptime === null) return "—";
  return `${(view.uptime * 100).toFixed(2)}%`;
}

/** 标签 chips：`key=value`，等宽显示，空标签给占位 */
function Tags({ tags, empty }: { tags: Record<string, string>; empty: string }) {
  const entries = Object.entries(tags);
  if (entries.length === 0) {
    return <span className="text-meta text-ink-3">{empty}</span>;
  }
  return (
    <span className="flex flex-wrap items-center gap-1">
      {entries.map(([key, value]) => (
        <span
          key={key}
          className="inline-flex h-5 items-center rounded-tag bg-subtle px-1.5 font-mono text-micro text-ink-2"
        >
          {key}={value}
        </span>
      ))}
    </span>
  );
}

export default function ServicesPage() {
  const { nsId = "", serviceId } = useParams();
  const { t } = useI18n();
  const permissions = useRuntimeStore((state) => state.permissions);
  const canWrite = can(permissions, nsId, "policy", "write");
  const { namespaces } = useNamespaces();
  const namespace = namespaces?.find((item) => item.id === nsId);

  const [services, setServices] = useState<ServiceView[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [keyword, setKeyword] = useState("");

  /** 每个服务的在线实例数；`null` = 拿不到（注册表不可用或请求失败） */
  const [instanceCounts, setInstanceCounts] = useState<Record<string, number> | null>(null);
  const [instanceRows, setInstanceRows] = useState<InstanceSummary[] | null>(null);
  const [instanceError, setInstanceError] = useState<string | null>(null);

  /** 每个服务的窗口可用性，按服务 id 索引；`null` = 还没拿到 */
  const [availability, setAvailability] = useState<Record<string, AvailabilityView> | null>(null);
  /** 列表色带窗口（天）；年度日历在详情内单独加载。 */
  const [windowDays, setWindowDays] = useState(UPTIME_DAYS);
  const navigate = useNavigate();

  const [detail, setDetail] = useState<ServiceView | null>(null);
  const [effective, setEffective] = useState<EffectivePolicyResponse | null>(null);
  const [effectiveError, setEffectiveError] = useState<string | null>(null);
  const [effectiveLoading, setEffectiveLoading] = useState(false);
  const [servicePushResults, setServicePushResults] = useState<
    ServicePushResultListResponse["results"] | null
  >(null);
  const [servicePushError, setServicePushError] = useState<string | null>(null);
  const [servicePushLoading, setServicePushLoading] = useState(false);
  const [annualAvailability, setAnnualAvailability] = useState<AvailabilityView | null>(null);
  const [annualError, setAnnualError] = useState<string | null>(null);
  const [annualLoading, setAnnualLoading] = useState(false);
  const [selectedDay, setSelectedDay] = useState<ReturnType<typeof uptimeBars>[number] | null>(
    null,
  );
  const calendarCells = uptimeCalendar(annualAvailability);
  const annualRequestId = useRef(0);
  const servicePushRequestId = useRef(0);

  /** 编辑弹窗：`null` = 关闭 */
  const [editing, setEditing] = useState<ServiceView | null>(null);
  const [saving, setSaving] = useState(false);
  const [form] = Form.useForm<{ tags: string; description: string }>();

  /**
   * 窗口可用性：一次查完当前页所有服务，不做 N+1。
   *
   * 与实例数同样吞掉异常：这是卡片的附加信息，拿不到就显示「暂无观测」，
   * 不该把整页打成错误态。
   */
  const loadAvailability = useCallback(
    async (ids: string[], days: number) => {
      if (ids.length === 0) {
        setAvailability({});
        return;
      }
      try {
        const payload = await getJson<{ services: AvailabilityView[] }>(
          `${API_PREFIX}/namespaces/${nsId}/availability?serviceIds=${encodeURIComponent(ids.join(","))}&days=${days}`,
        );
        const byId: Record<string, AvailabilityView> = {};
        for (const item of payload.services) {
          byId[item.serviceId] = item;
        }
        setAvailability(byId);
      } catch {
        setAvailability(null);
      }
    },
    [nsId],
  );

  const load = useCallback(async () => {
    setError(null);
    try {
      const payload = await getJson<ServiceListResponse>(
        `${API_PREFIX}/namespaces/${nsId}/services`,
      );
      setServices(payload.services);
    } catch (err) {
      setError(errorMessage(err));
    }
  }, [nsId]);

  /**
   * 实例数的单独一次查询。
   *
   * 失败**不进页面错误条**：服务清单本身是好的，只是「谁在线」这个附加信息暂时没有，
   * 为它把整张表打成错误态反而更糟。所以这里自己吞掉异常，只把数字置空。
   */
  const loadCounts = useCallback(async () => {
    setInstanceError(null);
    try {
      const payload = await getJson<InstanceListResponse>(
        `${API_PREFIX}/namespaces/${nsId}/instances`,
      );
      setInstanceRows(payload.instances);
      const counts: Record<string, number> = {};
      for (const item of payload.instances) {
        counts[item.service] = (counts[item.service] ?? 0) + 1;
      }
      setInstanceCounts(counts);
    } catch (err) {
      setInstanceRows(null);
      setInstanceCounts(null);
      setInstanceError(errorMessage(err));
    }
  }, [nsId]);

  const refresh = useCallback(() => {
    void load();
    void loadCounts();
  }, [load, loadCounts]);

  useEffect(() => {
    refresh();
  }, [refresh]);

  // 服务清单换了或窗口切了，重拉可用性。一次取当前页所有服务，不逐行发请求
  useEffect(() => {
    if (!services) return;
    void loadAvailability(
      services.map((item) => item.id),
      windowDays,
    );
  }, [services, windowDays, loadAvailability]);

  /**
   * 标签的编辑形态：一行一个 `key=value`。
   *
   * 不用「键值对列表编辑器」：标签一次通常改两三个，表单行的增删反而更慢；而粘贴一份
   * 现成的 `env=prod` 清单是常见操作，纯文本最顺手。切分点取**第一个** `=`，值里允许
   * 再出现等号。
   */
  function parseTags(text: string): { tags: Record<string, string>; badLines: string[] } {
    const tags: Record<string, string> = {};
    const badLines: string[] = [];
    for (const line of text.split("\n")) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      const at = trimmed.indexOf("=");
      const key = at > 0 ? trimmed.slice(0, at).trim() : "";
      if (!key) {
        badLines.push(trimmed);
        continue;
      }
      tags[key] = trimmed.slice(at + 1).trim();
    }
    return { tags, badLines };
  }

  function formatTags(tags: Record<string, string>): string {
    return Object.entries(tags)
      .map(([key, value]) => `${key}=${value}`)
      .join("\n");
  }

  /** 读取服务详情：生效回显和年度可用性各自显示加载态，互不阻塞 */
  /**
   * 复制徽章地址。
   *
   * 用当前站的 origin 拼 `/api/badge/...`：开发由 vite 的 `/api` 代理转发，dist 并进
   * ctl 之后同源直连——两种形态是同一个地址。
   * 地址带 `lang=zh-cn`，贴进中文 README 不用再改。
   */
  /** 徽章地址：与页面上展示的那张同源、同窗口，复制出去和看到的一致。 */
  function badgeUrl(name: string): string {
    return `/api/badge/${encodeURIComponent(nsId)}/${encodeURIComponent(name)}/available.svg?lang=zh-cn&days=${windowDays}`;
  }

  /** 点击徽章复制 Markdown——它本来就是贴进 README 用的，复制裸 URL 还得自己加语法。 */
  async function copyBadge(name: string) {
    const markdown = `![${name}](${window.location.origin}${badgeUrl(name)})`;
    try {
      await navigator.clipboard.writeText(markdown);
      Message.success(t("services.badge.copied"));
    } catch {
      Message.error(t("common.requestFailed"));
    }
  }

  async function copyDetailLink() {
    try {
      await navigator.clipboard.writeText(window.location.href);
      Message.success(t("services.detail.link.copied"));
    } catch {
      Message.error(t("common.requestFailed"));
    }
  }

  const loadDetail = useCallback(
    async (service: ServiceView) => {
      setDetail(service);
      setEffective(null);
      setEffectiveError(null);
      setEffectiveLoading(true);
      try {
        const payload = await getJson<EffectivePolicyResponse>(
          `${API_PREFIX}/namespaces/${nsId}/services/${service.id}/effective`,
        );
        setEffective(payload);
      } catch (err) {
        setEffectiveError(errorMessage(err));
      } finally {
        setEffectiveLoading(false);
      }
    },
    [nsId],
  );

  const openDetail = useCallback(
    (service: ServiceView) => {
      navigate(`/namespace/${nsId}/services/${encodeURIComponent(service.id)}`);
    },
    [navigate, nsId],
  );

  useEffect(() => {
    if (!serviceId) {
      setDetail(null);
      setEffective(null);
      return;
    }
    if (!services) return;
    const service = services.find((item) => item.id === serviceId);
    if (!service) {
      navigate(`/namespace/${nsId}/services`, { replace: true });
      return;
    }
    void loadDetail(service);
  }, [loadDetail, navigate, nsId, serviceId, services]);

  const detailId = detail?.id;
  const serviceInstances = detail
    ? (instanceRows?.filter((item) => item.service === detail.name) ?? null)
    : null;
  const loadAnnualAvailability = useCallback(
    async (id: string) => {
      const requestId = ++annualRequestId.current;
      setAnnualAvailability(null);
      setAnnualError(null);
      setAnnualLoading(true);
      const query = new URLSearchParams({
        serviceIds: id,
        days: String(YEAR_DAYS),
      });
      try {
        const payload = await getJson<{ services: AvailabilityView[] }>(
          `${API_PREFIX}/namespaces/${nsId}/availability?${query}`,
        );
        if (requestId === annualRequestId.current) {
          setAnnualAvailability(payload.services[0] ?? null);
        }
      } catch (err) {
        if (requestId === annualRequestId.current) setAnnualError(errorMessage(err));
      } finally {
        if (requestId === annualRequestId.current) setAnnualLoading(false);
      }
    },
    [nsId],
  );
  const loadServicePushResults = useCallback(
    async (id: string) => {
      const requestId = ++servicePushRequestId.current;
      setServicePushResults(null);
      setServicePushError(null);
      setServicePushLoading(true);
      try {
        const payload = await getJson<ServicePushResultListResponse>(
          `${API_PREFIX}/namespaces/${nsId}/services/${id}/push-results?limit=50`,
        );
        if (requestId === servicePushRequestId.current) setServicePushResults(payload.results);
      } catch (err) {
        if (requestId === servicePushRequestId.current) setServicePushError(errorMessage(err));
      } finally {
        if (requestId === servicePushRequestId.current) setServicePushLoading(false);
      }
    },
    [nsId],
  );

  useEffect(() => {
    if (!detailId) {
      annualRequestId.current += 1;
      setAnnualAvailability(null);
      setAnnualError(null);
      setAnnualLoading(false);
      return;
    }
    void loadAnnualAvailability(detailId);
  }, [detailId, loadAnnualAvailability]);

  useEffect(() => {
    if (detailId) {
      void loadServicePushResults(detailId);
    } else {
      servicePushRequestId.current += 1;
      setServicePushResults(null);
      setServicePushError(null);
      setServicePushLoading(false);
    }
  }, [detailId, loadServicePushResults]);

  const openEditor = (service: ServiceView) => {
    setEditing(service);
    form.setFieldsValue({
      tags: formatTags(service.tags),
      description: service.description ?? "",
    });
  };

  /**
   * 提交：标签与描述**全量提交**。
   *
   * 后端把「不传」解释成「不改」，所以这里不玩省略——表单里显示的就是当前值，
   * 提交整份就是用户看到的样子。描述清空要传空串（传 null 等于不改）。
   */
  const submitEdit = async () => {
    if (!editing) return;
    let values: { tags: string; description: string };
    try {
      values = await form.validate();
    } catch {
      return;
    }
    const { tags, badLines } = parseTags(values.tags);
    if (badLines.length > 0) {
      Message.error(t("services.edit.tags.invalid", { lines: badLines.join(" / ") }));
      return;
    }
    setSaving(true);
    try {
      const updated = await putJson<ServiceView>(
        `${API_PREFIX}/namespaces/${nsId}/services/${editing.id}`,
        { tags, description: values.description.trim() },
      );
      Message.success(t("services.edit.done"));
      setEditing(null);
      setDetail(updated);
      refresh();
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setSaving(false);
    }
  };

  const remove = (service: ServiceView) => {
    Modal.confirm({
      title: t("services.remove.title"),
      content: (
        <div className="flex flex-col gap-1">
          <span>{t("services.remove.confirm", { name: service.name })}</span>
          <span className="text-meta text-ink-3">{t("services.remove.hint")}</span>
        </div>
      ),
      okText: t("services.remove"),
      cancelText: t("common.cancel"),
      okButtonProps: { status: "danger" },
      onOk: async () => {
        try {
          await deleteJson<null>(`${API_PREFIX}/namespaces/${nsId}/services/${service.id}`);
          Message.success(t("services.remove.done"));
          setDetail(null);
          refresh();
        } catch (err) {
          Message.error(errorMessage(err));
        }
      },
    });
  };

  const filtered = useMemo(() => {
    if (!services) return null;
    const needle = keyword.trim().toLowerCase();
    if (!needle) return services;
    return services.filter((service) => {
      if (service.name.toLowerCase().includes(needle)) return true;
      if ((service.description ?? "").toLowerCase().includes(needle)) return true;
      return Object.entries(service.tags).some(
        ([key, value]) =>
          key.toLowerCase().includes(needle) || String(value).toLowerCase().includes(needle),
      );
    });
  }, [services, keyword]);

  return (
    <PageShell
      breadcrumbs={
        serviceId ? (
          <nav
            aria-label={t("services.detail.breadcrumb")}
            className="flex flex-wrap items-center gap-2 text-micro text-ink-3"
          >
            <Link className="hover:text-brand" to={`/namespace/${nsId}/overview`}>
              {namespace?.name ?? t("nav.group.namespace")}
            </Link>
            <span aria-hidden>/</span>
            <Link className="hover:text-brand" to={`/namespace/${nsId}/services`}>
              {t("nav.page.services")}
            </Link>
            <span aria-hidden>/</span>
            <span className="text-ink-2">{detail?.name ?? t("services.detail.title")}</span>
          </nav>
        ) : undefined
      }
      title={serviceId ? (detail?.name ?? t("services.detail.title")) : t("services.title")}
      description={serviceId ? t("services.detail.workbenchHint") : t("services.description")}
      actions={
        serviceId ? (
          <Button size="small" onClick={() => navigate(`/namespace/${nsId}/services`)}>
            {t("services.detail.back")}
          </Button>
        ) : (
          <Button
            icon={<IconRefresh />}
            size="small"
            aria-label={t("common.refresh")}
            onClick={refresh}
          />
        )
      }
    >
      <div
        hidden={Boolean(serviceId)}
        className="rounded-panel border border-line bg-panel shadow-panel"
      >
        <div className="flex items-center justify-between gap-3 border-b border-line-faint px-5 py-3">
          <Input
            allowClear
            size="small"
            style={{ width: 280 }}
            prefix={<IconSearch />}
            placeholder={t("services.search")}
            value={keyword}
            onChange={setKeyword}
          />
          <div className="flex items-center gap-3">
            <Radio.Group
              size="small"
              type="button"
              value={windowDays}
              onChange={(value: string | number | boolean) => setWindowDays(Number(value))}
            >
              <Radio value={1}>24h</Radio>
              <Radio value={7}>7d</Radio>
              <Radio value={30}>30d</Radio>
            </Radio.Group>
            <span className="text-micro text-ink-3">
              {filtered ? t("services.count", { count: filtered.length }) : ""}
            </span>
          </div>
        </div>

        {error ? (
          <div
            role="status"
            className="flex items-center justify-between gap-3 bg-subtle px-5 py-2 text-meta text-ink-1 shadow-[inset_3px_0_0_var(--tone-danger)]"
          >
            <span className="truncate">{error}</span>
            <Button className="ghost-btn" type="text" size="small" onClick={refresh}>
              {t("common.retry")}
            </Button>
          </div>
        ) : null}

        {filtered === null ? (
          <div className="px-5 py-10 text-center text-meta text-ink-2">{t("common.loading")}</div>
        ) : filtered.length === 0 ? (
          <div className="px-5 py-10 text-center">
            <p className="text-meta text-ink-2">{t("services.empty")}</p>
            <p className="mt-1 text-micro text-ink-3">{t("services.emptyHint")}</p>
          </div>
        ) : (
          <div className="grid grid-cols-1 gap-3 p-5 sm:grid-cols-2 xl:grid-cols-3 2xl:grid-cols-4">
            {(filtered ?? []).map((service) => {
              const view = availability?.[service.id];
              const tone =
                view?.uptime == null ? "var(--tone-idle)" : (TONE[view.grade] ?? TONE.unknown);
              const instancesUrl = `/namespace/${nsId}/services/${encodeURIComponent(service.name)}/instances`;
              return (
                <article
                  key={service.id}
                  className="group flex flex-col gap-2.5 rounded-xl border border-line bg-panel p-4 shadow-panel transition-colors hover:border-line-strong"
                >
                  <div className="flex items-start justify-between gap-2">
                    <button
                      type="button"
                      className="min-w-0 truncate text-left text-body font-medium text-ink-1 hover:text-brand"
                      onClick={() => openDetail(service)}
                    >
                      {service.name}
                    </button>
                    {/* 徽章是独立动作：点它复制，不要连带跳转 */}
                    <button
                      type="button"
                      className="shrink-0 rounded transition-opacity hover:opacity-70"
                      title={t("services.badge.copyHint")}
                      onClick={(e) => {
                        e.stopPropagation();
                        void copyBadge(service.name);
                      }}
                    >
                      <img src={badgeUrl(service.name)} alt="" className="h-5" />
                    </button>
                  </div>

                  <div className="flex items-baseline gap-2">
                    <span className="tnum text-title font-semibold" style={{ color: tone }}>
                      {view?.uptime == null ? "—" : uptimeText(view)}
                    </span>
                    <span className="text-micro text-ink-3">
                      {view?.uptime == null
                        ? t("services.uptime.none")
                        : t(GRADE_KEY[view.grade as keyof typeof GRADE_KEY] ?? GRADE_KEY.unknown)}
                    </span>
                  </div>

                  <div className="flex h-2 w-full gap-px overflow-hidden rounded-full">
                    {uptimeBars(view, windowDays).map((bar) => (
                      <Tooltip
                        key={bar.day}
                        position="top"
                        content={
                          <div className="flex flex-col gap-0.5 py-0.5 text-micro">
                            <span className="font-medium tnum">{bar.day}</span>
                            {bar.checkedSec > 0 ? (
                              <>
                                <span>
                                  {t("services.uptime.dayUptime", {
                                    pct: (
                                      (bar.healthySec / Math.max(bar.checkedSec, 1)) *
                                      100
                                    ).toFixed(2),
                                  })}
                                </span>
                                <span className="text-ink-3">
                                  {t("services.uptime.scope", {
                                    online: formatUptime(bar.checkedSec),
                                    healthy: formatUptime(bar.healthySec),
                                  })}
                                </span>
                                {bar.peakInstances > 0 ? (
                                  <span className="text-ink-3">
                                    {t("services.uptime.peak", { count: bar.peakInstances })}
                                  </span>
                                ) : null}
                              </>
                            ) : (
                              <span className="text-ink-3">{t("services.uptime.none")}</span>
                            )}
                          </div>
                        }
                      >
                        <span
                          className="flex-1 cursor-default"
                          style={{ background: TONE[bar.state] ?? TONE.unknown }}
                        />
                      </Tooltip>
                    ))}
                  </div>

                  <div className="mt-auto flex items-center justify-between gap-2 text-micro text-ink-3">
                    <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-0.5">
                      <span>
                        {instanceCounts
                          ? t("services.instances.count", {
                              count: instanceCounts[service.name] ?? 0,
                            })
                          : t("services.instances.unavailable")}
                      </span>
                      {Object.keys(service.tags).length > 0 ? (
                        <Tags tags={service.tags} empty="" />
                      ) : null}
                    </div>
                    <button
                      type="button"
                      className="shrink-0 text-micro text-ink-3 hover:text-brand"
                      onClick={(e) => {
                        e.stopPropagation();
                        navigate(instancesUrl);
                      }}
                    >
                      {t("services.instances.open", { name: service.name })}
                    </button>
                    <button
                      type="button"
                      className="shrink-0 text-micro text-ink-3 hover:text-brand"
                      onClick={(e) => {
                        e.stopPropagation();
                        void openDetail(service);
                      }}
                    >
                      {t("services.card.detail")}
                    </button>
                  </div>
                </article>
              );
            })}
          </div>
        )}
      </div>

      {serviceId ? (
        detail ? (
          <div className="flex flex-col gap-5">
            <nav
              aria-label={t("services.detail.sections")}
              className="flex flex-wrap gap-2 rounded-panel border border-line bg-panel p-3 shadow-panel"
            >
              {DETAIL_SECTIONS.map(({ id, label }) => (
                <a
                  key={id}
                  href={`#service-${id}`}
                  className="rounded-tag px-2.5 py-1 text-meta text-ink-2 hover:bg-subtle hover:text-brand"
                >
                  {t(label)}
                </a>
              ))}
            </nav>

            <div className="flex flex-wrap justify-end gap-2">
              <Button size="small" icon={<IconCopy />} onClick={() => void copyDetailLink()}>
                {t("services.detail.copyLink")}
              </Button>
              <Button
                size="small"
                onClick={() =>
                  navigate(
                    `/namespace/${nsId}/services/${encodeURIComponent(detail.name)}/instances`,
                  )
                }
              >
                {t("services.instances.open", { name: detail.name })}
              </Button>
              {canWrite ? (
                <Button size="small" icon={<IconEdit />} onClick={() => openEditor(detail)}>
                  {t("services.edit")}
                </Button>
              ) : null}
            </div>
            <section
              id="service-overview"
              className="flex flex-col gap-3 rounded-panel border border-line bg-panel p-5 shadow-panel"
            >
              <h2 className="title-section text-ink-1">{t("services.detail.section.overview")}</h2>
              <dl className="grid gap-4 sm:grid-cols-2">
                <div className="flex flex-col gap-0.5">
                  <dt className="text-micro text-ink-3">{t("services.detail.name")}</dt>
                  <dd className="text-body font-medium text-ink-1">{detail.name}</dd>
                </div>
                <div className="flex flex-col gap-0.5">
                  <dt className="text-micro text-ink-3">{t("services.detail.id")}</dt>
                  <dd className="font-mono text-meta text-ink-2 break-all">{detail.id}</dd>
                </div>
                <div className="flex flex-col gap-0.5">
                  <dt className="text-micro text-ink-3">{t("services.detail.tags")}</dt>
                  <dd>
                    <Tags tags={detail.tags} empty={t("services.noTags")} />
                  </dd>
                </div>
                <div className="flex flex-col gap-0.5">
                  <dt className="text-micro text-ink-3">{t("services.detail.description")}</dt>
                  <dd className="text-meta text-ink-2">
                    {detail.description ?? t("services.noDescription")}
                  </dd>
                </div>
                <div className="flex flex-col gap-0.5">
                  <dt className="text-micro text-ink-3">{t("services.detail.updated")}</dt>
                  <dd className="tnum text-meta text-ink-2">{formatStamp(detail.updatedAt)}</dd>
                </div>
              </dl>
            </section>

            <section
              id="service-instances"
              className="flex flex-col gap-2 rounded-panel border border-line bg-panel p-5 shadow-panel"
            >
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div>
                  <h3 className="title-section text-ink-1">{t("services.instances.title")}</h3>
                  <p className="mt-1 text-meta text-ink-3">
                    {serviceInstances
                      ? t("services.instances.count", { count: serviceInstances.length })
                      : t("services.instances.hint")}
                  </p>
                </div>
                <Button
                  size="small"
                  onClick={() =>
                    navigate(
                      `/namespace/${nsId}/services/${encodeURIComponent(detail.name)}/instances`,
                    )
                  }
                >
                  {t("services.instances.open", { name: detail.name })}
                </Button>
              </div>
              {instanceError ? (
                <div role="alert" className="flex items-center justify-between gap-3">
                  <span className="text-meta text-danger">{instanceError}</span>
                  <Button size="small" type="text" onClick={() => void loadCounts()}>
                    {t("common.retry")}
                  </Button>
                </div>
              ) : serviceInstances === null ? (
                <p className="text-meta text-ink-3">{t("common.loading")}</p>
              ) : serviceInstances.length === 0 ? (
                <p className="text-meta text-ink-3">{t("services.instances.none")}</p>
              ) : (
                <ul className="flex flex-col divide-y divide-line-faint rounded-control border border-line-faint">
                  {serviceInstances.map((instance) => (
                    <li
                      key={instance.instanceKey}
                      className="flex flex-wrap items-center justify-between gap-2 px-3 py-2"
                    >
                      <span className="min-w-0 truncate font-mono text-meta text-ink-1">
                        {instance.endpoint}
                      </span>
                      <span className="text-micro text-ink-3">
                        {instance.lastPush === null
                          ? t("instances.push.none")
                          : instance.lastPush.acked
                            ? t("instances.push.acked")
                            : t("instances.push.nacked")}
                      </span>
                    </li>
                  ))}
                </ul>
              )}
            </section>

            <section
              id="service-availability"
              className="flex flex-col gap-2 rounded-panel border border-line bg-panel p-5 shadow-panel"
            >
              <div>
                <h3 className="title-section text-ink-1">{t("services.calendar.title")}</h3>
                <p className="mt-1 text-meta text-ink-3">{t("services.calendar.hint")}</p>
              </div>
              {annualLoading ? (
                <p className="text-meta text-ink-3">{t("common.loading")}</p>
              ) : annualError ? (
                <div role="alert" className="flex items-center justify-between gap-3">
                  <span className="text-meta text-danger">{annualError}</span>
                  <Button
                    size="small"
                    type="text"
                    onClick={() => {
                      if (detail) void loadAnnualAvailability(detail.id);
                    }}
                  >
                    {t("common.retry")}
                  </Button>
                </div>
              ) : annualAvailability ? (
                <>
                  <p className="text-meta font-medium text-ink-1">
                    {uptimeText(annualAvailability)}
                  </p>
                  <div
                    className="grid gap-1"
                    style={{
                      gridAutoFlow: "column",
                      gridTemplateColumns: "repeat(53, minmax(0, 1fr))",
                      gridTemplateRows: "repeat(7, minmax(0, 1fr))",
                    }}
                  >
                    {calendarCells.map(({ key, bar }) =>
                      bar ? (
                        <Tooltip
                          key={key}
                          position="top"
                          content={
                            <div className="flex flex-col gap-0.5 py-0.5 text-micro">
                              <span className="font-medium tnum">{bar.day}</span>
                              {bar.checkedSec > 0 ? (
                                <>
                                  <span>
                                    {t("services.uptime.dayUptime", {
                                      pct: (
                                        (bar.healthySec / Math.max(bar.checkedSec, 1)) *
                                        100
                                      ).toFixed(2),
                                    })}
                                  </span>
                                  <span className="text-ink-3">
                                    {t("services.uptime.scope", {
                                      online: formatUptime(bar.checkedSec),
                                      healthy: formatUptime(bar.healthySec),
                                    })}
                                  </span>
                                </>
                              ) : (
                                <span className="text-ink-3">{t("services.uptime.none")}</span>
                              )}
                            </div>
                          }
                        >
                          <button
                            type="button"
                            aria-label={bar.day}
                            title={bar.day}
                            className="aspect-square min-w-0 rounded-[2px] p-0 outline-offset-1 hover:ring-1 hover:ring-brand"
                            style={{ background: TONE[bar.state] ?? TONE.unknown }}
                            onClick={() => setSelectedDay(bar)}
                          />
                        </Tooltip>
                      ) : (
                        <span key={key} aria-hidden className="aspect-square" />
                      ),
                    )}
                  </div>
                </>
              ) : (
                <p className="text-meta text-ink-3">{t("services.uptime.none")}</p>
              )}
            </section>

            <section
              id="service-xds"
              className="flex flex-col gap-2 rounded-panel border border-line bg-panel p-5 shadow-panel"
            >
              <div>
                <h3 className="title-section text-ink-1">{t("services.xds.title")}</h3>
                <p className="mt-1 text-meta text-ink-3">{t("services.xds.hint")}</p>
              </div>
              <dl className="flex flex-col gap-2 text-meta">
                <div className="flex flex-col gap-0.5">
                  <dt className="text-micro text-ink-3">{t("services.xds.dial")}</dt>
                  <dd className="font-mono text-ink-2 break-all">
                    {`xds:///${detail.namespaceId}/${detail.name}`}
                  </dd>
                </div>
                <div className="flex flex-col gap-0.5">
                  <dt className="text-micro text-ink-3">{t("services.xds.resources")}</dt>
                  <dd className="font-mono text-ink-2 break-all">
                    {`${detail.namespaceId}/${detail.name}`}
                  </dd>
                </div>
                <div className="flex flex-col gap-0.5">
                  <dt className="text-micro text-ink-3">{t("services.xds.tag")}</dt>
                  <dd className="font-mono text-ink-2 break-all">
                    {`${detail.namespaceId}/${detail.name}@{tag}`}
                  </dd>
                  <dd className="text-micro text-ink-3">{t("services.xds.tagHint")}</dd>
                </div>
              </dl>
            </section>

            <section
              id="service-pushes"
              className="flex flex-col gap-2 rounded-panel border border-line bg-panel p-5 shadow-panel"
            >
              <div>
                <h3 className="title-section text-ink-1">{t("services.pushHistory.title")}</h3>
                <p className="mt-1 text-meta text-ink-3">{t("services.pushHistory.scopeHint")}</p>
              </div>
              {servicePushLoading ? (
                <p className="text-meta text-ink-3">{t("common.loading")}</p>
              ) : servicePushError ? (
                <div role="alert" className="flex items-center justify-between gap-3">
                  <span className="text-meta text-danger">{servicePushError}</span>
                  <Button
                    size="small"
                    type="text"
                    onClick={() => void loadServicePushResults(detail.id)}
                  >
                    {t("common.retry")}
                  </Button>
                </div>
              ) : servicePushResults && servicePushResults.length > 0 ? (
                <ul className="flex flex-col divide-y divide-line-faint rounded-control border border-line-faint">
                  {servicePushResults.map((result) => (
                    <li
                      key={`${result.version}:${result.typeUrl}`}
                      className="flex flex-col gap-1 px-3 py-2"
                    >
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <span className="font-mono text-meta text-ink-1">
                          {result.typeUrl.split(".").pop() ?? result.typeUrl}
                        </span>
                        <span className="text-micro text-ink-3">
                          {formatStamp(result.updatedAt)}
                        </span>
                      </div>
                      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-micro text-ink-2">
                        <span>
                          {t("services.pushHistory.version", { version: result.version })}
                        </span>
                        <span>{t("services.pushHistory.ack", { count: result.ackCount })}</span>
                        {result.nackCount > 0 ? (
                          <span className="text-danger">
                            {t("services.pushHistory.nack", { count: result.nackCount })}
                          </span>
                        ) : null}
                      </div>
                      {result.nackSummary.map((item) => (
                        <p key={item.message} className="break-words text-micro text-danger">
                          {item.message} ({item.count})
                        </p>
                      ))}
                    </li>
                  ))}
                </ul>
              ) : (
                <p className="text-meta text-ink-3">{t("services.pushHistory.empty")}</p>
              )}
            </section>

            <section
              id="service-policies"
              className="flex flex-col gap-2 rounded-panel border border-line bg-panel p-5 shadow-panel"
            >
              <div>
                <h3 className="title-section text-ink-1">{t("services.effective.title")}</h3>
                <p className="mt-1 text-meta text-ink-3">{t("services.effective.hint")}</p>
              </div>

              {effectiveLoading ? (
                <p className="text-meta text-ink-3">{t("common.loading")}</p>
              ) : effectiveError ? (
                <p className="text-meta text-danger">{effectiveError}</p>
              ) : effective && effective.fields.length > 0 ? (
                <>
                  <div className="flex flex-wrap items-center gap-1">
                    {effective.policies.map((policy) => (
                      <span
                        key={policy.policyId}
                        className="inline-flex h-5 items-center rounded-tag bg-subtle px-1.5 text-micro text-ink-2"
                      >
                        {policy.name}
                        <span className="ml-1 font-mono text-ink-3">v{policy.version}</span>
                      </span>
                    ))}
                  </div>
                  <Table
                    rowKey="field"
                    size="small"
                    border={false}
                    pagination={false}
                    data={effective.fields}
                    columns={[
                      {
                        title: t("services.effective.col.field"),
                        dataIndex: "field",
                        width: 140,
                        render: (field: string) => (
                          <span className="font-mono text-meta text-ink-1">{field}</span>
                        ),
                      },
                      {
                        title: t("services.effective.col.value"),
                        dataIndex: "value",
                        render: (value: unknown) => (
                          <span className="font-mono text-meta text-ink-2">{String(value)}</span>
                        ),
                      },
                      {
                        title: t("services.effective.col.source"),
                        width: 170,
                        render: (_: unknown, field: EffectiveFieldView) => (
                          <span className="text-micro text-ink-2">
                            {field.policyName}
                            <span className="ml-1 font-mono text-ink-3">v{field.version}</span>
                            {field.shadowedBy.length > 0 ? (
                              <span className="ml-1 text-ink-3" title={field.shadowedBy.join(", ")}>
                                {t("services.effective.shadowed")}
                              </span>
                            ) : null}
                          </span>
                        ),
                      },
                    ]}
                  />
                </>
              ) : (
                <p className="text-meta text-ink-3">{t("services.effective.none")}</p>
              )}
            </section>

            {/* 删除留在工作台底部：列表卡片上的红色按钮离详情入口太近，容易误触 */}
            {canWrite ? (
              <div className="flex items-center justify-between gap-2 border-t border-line-faint pt-3">
                <span className="text-micro text-ink-3">{t("services.remove.hint")}</span>
                <Button
                  status="danger"
                  icon={<IconDelete />}
                  onClick={() => {
                    setDetail(null);
                    remove(detail);
                  }}
                >
                  {t("services.remove")}
                </Button>
              </div>
            ) : null}
          </div>
        ) : error ? (
          <div
            role="alert"
            className="flex items-center justify-between gap-3 rounded-panel border border-line bg-panel px-5 py-4 text-meta text-danger shadow-panel"
          >
            <span>{error}</span>
            <Button size="small" onClick={refresh}>
              {t("common.retry")}
            </Button>
          </div>
        ) : (
          <div className="rounded-panel border border-line bg-panel px-5 py-10 text-center text-meta text-ink-2 shadow-panel">
            {t("common.loading")}
          </div>
        )
      ) : null}

      <Modal
        visible={selectedDay !== null}
        title={selectedDay?.day ?? ""}
        onCancel={() => setSelectedDay(null)}
        footer={
          <div className="flex justify-end">
            <Button onClick={() => setSelectedDay(null)}>{t("common.close")}</Button>
          </div>
        }
      >
        {selectedDay ? (
          <dl className="flex flex-col gap-3">
            <div className="flex justify-between gap-4">
              <dt className="text-meta text-ink-3">{t("services.calendar.dailyUptime")}</dt>
              <dd className="m-0 tnum text-meta text-ink-1">
                {selectedDay.checkedSec > 0
                  ? `${((selectedDay.healthySec / selectedDay.checkedSec) * 100).toFixed(2)}%`
                  : t("services.uptime.none")}
              </dd>
            </div>
            <div className="flex justify-between gap-4">
              <dt className="text-meta text-ink-3">{t("services.calendar.coverage")}</dt>
              <dd className="m-0 tnum text-meta text-ink-1">
                {formatUptime(selectedDay.checkedSec)}
              </dd>
            </div>
            <div className="flex justify-between gap-4">
              <dt className="text-meta text-ink-3">{t("services.calendar.healthy")}</dt>
              <dd className="m-0 tnum text-meta text-ink-1">
                {formatUptime(selectedDay.healthySec)}
              </dd>
            </div>
            {selectedDay.peakInstances > 0 ? (
              <div className="flex justify-between gap-4">
                <dt className="text-meta text-ink-3">{t("services.calendar.peak")}</dt>
                <dd className="m-0 tnum text-meta text-ink-1">{selectedDay.peakInstances}</dd>
              </div>
            ) : null}
          </dl>
        ) : null}
      </Modal>

      {/* 编辑标签与描述：标签是策略目标匹配的依据，改错了目标就变了 */}
      <Modal
        visible={editing !== null}
        title={t("services.edit.title", { name: editing?.name ?? "" })}
        onCancel={() => setEditing(null)}
        style={{ width: 560 }}
        footer={
          <div className="flex justify-end gap-2">
            <Button onClick={() => setEditing(null)} disabled={saving}>
              {t("common.cancel")}
            </Button>
            <Button type="primary" loading={saving} onClick={submitEdit}>
              {t("services.edit.submit")}
            </Button>
          </div>
        }
      >
        <Form form={form} layout="vertical">
          <Form.Item
            label={t("services.edit.tags")}
            field="tags"
            extra={t("services.edit.tags.hint")}
          >
            <Input.TextArea
              rows={5}
              placeholder={"env=prod\nteam=infra"}
              spellCheck={false}
              className="font-mono"
            />
          </Form.Item>
          <Form.Item
            label={t("services.edit.description")}
            field="description"
            extra={t("services.edit.description.hint")}
          >
            <Input.TextArea rows={3} />
          </Form.Item>
        </Form>
      </Modal>
    </PageShell>
  );
}
