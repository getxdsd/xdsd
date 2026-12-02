/**
 * 审计：系统级只读流水
 *
 * 每个人看同一份流水——空间只是「这条记录影响了哪个空间」的筛选条件，不是访问边界，
 * 所以这一页不跟空间菜单走，也没有按空间过滤的默认值。
 *
 * 分页是**游标**（不是 offset，也不是页码跳转）：审计是只追加的流水，offset 会被
 * 新写入的行挤得错位，翻页时重复或漏行；游标锚在 `(created_at, id)` 上，插多少新行
 * 都不影响已经翻过的页。代价是不能跳到第 N 页，只能前后翻。
 *
 * 必须给时间窗口（默认 7 天、最多 30 天）：`ILIKE '%…%'` 走不了索引，窗口是这条查询
 * 唯一可靠的边界，也让「翻到底」有终点。
 *
 * 列表里没有 `oldValue` / `newValue`：审计只记「谁在什么时候对什么做了什么」，
 * 变更内容的明文不进列表。
 */

import {
  Button,
  DatePicker,
  Input,
  Message,
  Select,
  Table,
  type TableColumnProps,
  Tag,
} from "@arco-design/web-react";
import { IconDownload, IconRefresh, IconSearch } from "@arco-design/web-react/icon";
import { useCallback, useEffect, useRef, useState } from "react";

import type { AuditListResponse, AuditView } from "#/bindings";
import PageShell from "@/components/PageShell";
import { useI18n } from "@/i18n";
import { canSystem } from "@/iam";
import { API_PREFIX } from "@/infra/env";
import { errorMessage, getBlob, getJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

/** 一页条数：与后端上限一致（服务端 clamp 到 1..=50） */
const PAGE_SIZE = 50;

/** 默认时间窗口（天） */
const DEFAULT_RANGE_DAYS = 7;

/** 允许的最大跨度（天）：与后端 `audit::MAX_RANGE_DAYS` 对齐，仅用于提前提示 */
const MAX_RANGE_DAYS = 30;

/** 动作前缀 → 类别。认不出来的前缀归 `other`，不丢弃。 */
const CATEGORY_BY_PREFIX: Record<string, string> = {
  config: "config",
  combined: "config",
  policy: "policy",
  service: "policy",
  role: "member",
  member: "member",
  user: "account",
  namespace: "namespace",
  secret: "secret",
  token: "token",
};

const CATEGORIES = [
  "config",
  "policy",
  "member",
  "namespace",
  "secret",
  "account",
  "token",
] as const;

type Category = (typeof CATEGORIES)[number] | "all";

/**
 * 类别 → 动作前缀集合。**反向从 `CATEGORY_BY_PREFIX` 生成**，两处各写一份迟早对不上。
 * 服务端按「动作第一个点之前那段」筛选（`config` 类同时含 `combined`）。
 */
const PREFIXES_BY_CATEGORY: Record<string, string[]> = {};
for (const [prefix, category] of Object.entries(CATEGORY_BY_PREFIX)) {
  const prefixes = PREFIXES_BY_CATEGORY[category] ?? [];
  prefixes.push(prefix);
  PREFIXES_BY_CATEGORY[category] = prefixes;
}

// 类别判定已挪到服务端（`actionPrefix` 参数）：前端不再对「已加载的那一页」筛一遍

function formatStamp(value: string): string {
  const time = new Date(value);
  if (Number.isNaN(time.getTime())) return value;
  return time.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

/** 表格里的紧凑时间：`11-30 21:28`。完整时间（含年份）走 title。 */
function formatShort(value: string): string {
  const time = new Date(value);
  if (Number.isNaN(time.getTime())) return value;
  return time.toLocaleString(undefined, {
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}

export default function AuditsPage() {
  const { t } = useI18n();
  const permissions = useRuntimeStore((state) => state.permissions);
  const canRead = canSystem(permissions, "audit", "read");

  const [audits, setAudits] = useState<AuditView[] | null>(null);
  const [hasMore, setHasMore] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [loadingMore, setLoadingMore] = useState(false);

  const [keyword, setKeyword] = useState("");
  /** 输入框即时反馈，请求等 300ms 不再打字才发——每敲一个字打一次库没有意义 */
  const [debounced, setDebounced] = useState("");
  const [category, setCategory] = useState<Category>("all");
  const [exporting, setExporting] = useState(false);
  /**
   * 时间窗口：**必填**，默认最近 7 天，最多 30 天（服务端同样校验）。
   *
   * 不给窗口就退化成「从最早扫到现在」，而 `ILIKE '%…%'` 走不了索引——
   * 窗口是这条查询唯一可靠的边界，也让「翻到底」有终点。
   */
  const [range, setRange] = useState<[Date, Date]>(() => [
    new Date(Date.now() - DEFAULT_RANGE_DAYS * 24 * 60 * 60 * 1000),
    new Date(),
  ]);
  /** 当前页（从 1 开始）；游标栈里存的是「进入该页时用的起点」 */
  const [page, setPage] = useState(1);
  const cursors = useRef<({ before: string; beforeId: string } | null)[]>([null]);

  useEffect(() => {
    const timer = window.setTimeout(() => setDebounced(keyword), 300);
    return () => window.clearTimeout(timer);
  }, [keyword]);

  /**
   * 查询串。筛选条件交给服务端：前端只能筛「已加载的几十条」，
   * 那样翻页与计数都会说谎（这是这页原来的问题）。
   */
  const queryOf = useCallback(
    (cursor?: { before: string; beforeId: string }) => {
      const params = new URLSearchParams({
        limit: String(PAGE_SIZE),
        from: range[0].toISOString(),
        to: range[1].toISOString(),
      });
      const needle = debounced.trim();
      if (needle) params.set("q", needle);
      const prefixes = category === "all" ? [] : (PREFIXES_BY_CATEGORY[category] ?? []);
      if (prefixes.length > 0) params.set("actionPrefix", prefixes.join(","));
      if (cursor) {
        params.set("before", cursor.before);
        params.set("beforeId", cursor.beforeId);
      }
      return params;
    },
    [category, debounced, range],
  );

  const load = useCallback(
    async (cursor: { before: string; beforeId: string } | null) => {
      if (!canRead) return;
      setError(null);
      try {
        const payload = await getJson<AuditListResponse>(
          `${API_PREFIX}/audits?${queryOf(cursor ?? undefined)}`,
        );
        setAudits(payload.audits);
        setHasMore(payload.hasMore);
      } catch (err) {
        setError(errorMessage(err));
      }
    },
    [canRead, queryOf],
  );

  useEffect(() => {
    // 条件变了就回到第一页：游标是在旧条件下标出来的，跨条件用会漏行
    cursors.current = [null];
    setPage(1);
    setAudits(null);
    void load(null);
  }, [load]);

  /**
   * 翻页。**用游标不用 offset**：审计是只追加的流水，offset 会被新写入的行挤得错位，
   * 翻页时重复或漏行；游标锚在 `(created_at, id)` 上，插多少新行都不影响已经翻过的页。
   *
   * 代价是「不能跳到第 N 页」——只能前后翻。审计排查看的是「附近发生了什么」，
   * 这个限制可以接受。
   */
  const nextPage = async () => {
    const last = audits?.[audits.length - 1];
    if (!last || loadingMore) return;
    const cursor = { before: last.createdAt, beforeId: last.id };
    cursors.current[page] = cursor;
    setLoadingMore(true);
    await load(cursor);
    setLoadingMore(false);
    setPage((current) => current + 1);
  };

  const prevPage = async () => {
    if (page <= 1 || loadingMore) return;
    setLoadingMore(true);
    await load(cursors.current[page - 2] ?? null);
    setLoadingMore(false);
    setPage((current) => Math.max(1, current - 1));
  };

  /** 导出：与页面同一套筛选条件，服务端翻页拼 CSV */
  const exportCsv = async () => {
    setExporting(true);
    try {
      const blob = await getBlob(`${API_PREFIX}/audits/export?${queryOf()}`);
      const url = URL.createObjectURL(blob);
      const link = document.createElement("a");
      link.href = url;
      link.download = `xdsd-audits-${new Date().toISOString().slice(0, 10)}.csv`;
      link.click();
      URL.revokeObjectURL(url);
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setExporting(false);
    }
  };

  const columns: TableColumnProps<AuditView>[] = [
    {
      title: t("audits.col.time"),
      dataIndex: "createdAt",
      width: 112,
      render: (value: string) => (
        // 表格里只留「月-日 时:分」，完整时间进 title：168px 的列宽放不下年份
        <span className="tnum text-meta text-ink-2" title={formatStamp(value)}>
          {formatShort(value)}
        </span>
      ),
    },
    {
      title: t("audits.col.actor"),
      dataIndex: "actor",
      width: 130,
      render: (actor: string) => <span className="text-body text-ink-1">{actor}</span>,
    },
    {
      title: t("audits.col.action"),
      dataIndex: "action",
      width: 150,
      render: (action: string) => <span className="font-mono text-micro text-ink-2">{action}</span>,
    },
    {
      title: t("audits.col.resource"),
      width: 180,
      render: (_: unknown, row) => (
        <span className="flex min-w-0 flex-col gap-0.5">
          <span className="text-micro text-ink-3">{row.resourceType}</span>
          <span className="truncate font-mono text-micro text-ink-2" title={row.resourceKey}>
            {row.resourceKey.length > 12 ? `${row.resourceKey.slice(0, 12)}…` : row.resourceKey}
          </span>
        </span>
      ),
    },
    {
      title: t("audits.col.result"),
      dataIndex: "result",
      width: 80,
      // `whitespace-nowrap`：列再窄也不让两个字各占一行，宁可被裁
      render: (result: string) =>
        result === "ok" ? (
          <span className="whitespace-nowrap text-micro font-medium text-ok">
            {t("audits.result.ok")}
          </span>
        ) : (
          <Tag color="danger" size="small">
            {t("audits.result.failed")}
          </Tag>
        ),
    },
    {
      title: t("audits.col.ip"),
      dataIndex: "clientIp",
      width: 120,
      render: (ip: string | null) =>
        ip ? (
          <span className="font-mono text-micro text-ink-2">{ip}</span>
        ) : (
          <span className="text-meta text-ink-3">{t("audits.noIp")}</span>
        ),
    },
  ];

  if (!canRead) {
    return (
      <PageShell title={t("audits.title")} description={t("audits.description")}>
        <div className="rounded-panel border border-line bg-panel p-8">
          <p className="text-meta text-ink-2">{t("audits.noPermission")}</p>
        </div>
      </PageShell>
    );
  }

  return (
    <PageShell
      title={t("audits.title")}
      description={t("audits.description")}
      actions={
        <>
          <Button
            icon={<IconRefresh />}
            size="small"
            aria-label={t("common.refresh")}
            onClick={() => void load(cursors.current[page - 1] ?? null)}
          />
          <Button
            size="small"
            icon={<IconDownload />}
            loading={exporting}
            disabled={exporting}
            onClick={() => void exportCsv()}
          >
            {t("audits.export")}
          </Button>
        </>
      }
    >
      <div className="rounded-panel border border-line bg-panel shadow-panel">
        <div className="flex flex-wrap items-center gap-3 border-b border-line-faint px-5 py-3">
          <Input
            allowClear
            size="small"
            style={{ width: 280 }}
            prefix={<IconSearch />}
            placeholder={t("audits.search")}
            value={keyword}
            onChange={setKeyword}
          />
          <DatePicker.RangePicker
            size="small"
            style={{ width: 260 }}
            showTime
            value={range}
            onChange={(_, dates) => {
              if (dates.length !== 2) return;
              const start = dates[0]?.toDate();
              const end = dates[1]?.toDate();
              if (!start || !end) return;
              // 跨度上限在服务端也要判，这里先挡一次：超过 30 天几乎没有查询意义
              if (end.getTime() - start.getTime() > MAX_RANGE_DAYS * 24 * 60 * 60 * 1000) {
                Message.warning(t("audits.range.tooWide", { days: MAX_RANGE_DAYS }));
                return;
              }
              setRange([start, end]);
            }}
          />
          <Select
            size="small"
            style={{ width: 160 }}
            value={category}
            onChange={(value) => setCategory(value as Category)}
            options={[
              { label: t("audits.filter.all"), value: "all" },
              ...CATEGORIES.map((item) => ({
                label: t(`audits.category.${item}`),
                value: item,
              })),
            ]}
          />
          <span className="ml-auto text-micro text-ink-3">
            {audits ? t("audits.count", { count: audits.length }) : ""}
          </span>
        </div>

        {error ? (
          <div
            role="status"
            className="flex items-center justify-between gap-3 bg-subtle px-5 py-2 text-meta text-ink-1 shadow-[inset_3px_0_0_var(--tone-danger)]"
          >
            <span className="truncate">{error}</span>
            <Button
              className="ghost-btn"
              type="text"
              size="small"
              onClick={() => void load(cursors.current[page - 1] ?? null)}
            >
              {t("common.retry")}
            </Button>
          </div>
        ) : null}

        <Table
          rowKey="id"
          size="small"
          border={false}
          pagination={false}
          data={audits ?? []}
          columns={columns}
          noDataElement={
            <p className="px-5 py-10 text-center text-meta text-ink-3">
              {audits === null ? t("common.loading") : t("audits.empty")}
            </p>
          }
        />

        {/* 翻页：游标只能前后翻，跳页会在只追加的流水上错位 */}
        <div className="flex items-center justify-between gap-3 border-t border-line-faint px-5 py-3">
          <span className="text-micro text-ink-3">
            {t("audits.page", { page, count: audits?.length ?? 0 })}
          </span>
          <div className="flex items-center gap-2">
            <Button
              size="small"
              disabled={page <= 1 || loadingMore}
              onClick={() => void prevPage()}
            >
              {t("common.prevPage")}
            </Button>
            <Button
              size="small"
              disabled={!hasMore || loadingMore}
              loading={loadingMore}
              onClick={() => void nextPage()}
            >
              {t("common.nextPage")}
            </Button>
          </div>
        </div>
      </div>
    </PageShell>
  );
}
