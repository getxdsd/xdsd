/**
 * 空间内页：概览 / 成员与凭据 / 活动与诊断共用这个组件，按路径最后一段切换区块。
 *
 * 各块内容的权限面各不相同（`namespace` / `member` / `token` / `instance`），所以
 * **不按页面判权限**：能进这个空间就能看这一页（见 `iam.ts` 里 `PAGE_OBJECT.overview = null`），
 * 每块自己判断该不该出现、能不能改。没有对应权限的区块直接不渲染，而不是显示 404。
 *
 * 空间信息取自 `useNamespaces()` 的缓存：后端**没有** `GET /namespaces/{id}`，
 * 列表里的 `NamespaceView` 已经是全部字段，按 id 找出来即可，不必多打一次接口。
 *
 * 两个高频操作（加人、签发）都用弹窗完成，不占菜单也不跳页；签发令牌的明文只在
 * 创建响应里出现一次，所以成功态停在弹窗里，关掉就再也看不到。
 */

import {
  Button,
  Checkbox,
  DatePicker,
  Form,
  Input,
  Message,
  Modal,
  Select,
  Table,
  type TableColumnProps,
} from "@arco-design/web-react";
import { IconCopy, IconEdit, IconPlus, IconRefresh } from "@arco-design/web-react/icon";
import { type ReactNode, useCallback, useEffect, useState } from "react";
import { useLocation, useNavigate, useParams } from "react-router";

import type {
  AddMemberRequest,
  IssueProxyTokenRequest,
  IssueProxyTokenResponse,
  MemberListResponse,
  MemberView,
  NamespaceView,
  ProxyTokenListResponse,
  ProxyTokenView,
  PushResultListResponse,
  PushResultView,
  RoleListResponse,
  RoleView,
  SetRolesRequest,
  StatsView,
  TimelineResponse,
} from "#/bindings";
import EditNamespaceDialog from "@/components/EditNamespaceDialog";
import NoneValue from "@/components/NoneValue";
import PageShell from "@/components/PageShell";
import RoleManager from "@/components/RoleManager";
import { useNamespaces } from "@/hooks/useNamespaces";
import { type MessageKey, useI18n } from "@/i18n";
import { can } from "@/iam";
import { formatMicros, toEndOfLocalDay } from "@/infra/datetime";
import { API_PREFIX } from "@/infra/env";
import { deleteJson, errorMessage, getJson, postJson, putJson } from "@/infra/http";
import { refreshPermissions } from "@/infra/session";
import { useRuntimeStore } from "@/stores/runtime";

/** 角色 key → 文案；认不出来的角色原样显示（自定义角色将来会走这条路） */
const ROLE_LABEL: Record<string, MessageKey> = {
  admin: "role.admin",
  operator: "role.operator",
  viewer: "role.viewer",
};

/**
 * 角色列表拿不到时的兜底：只放内置三个。
 *
 * 正常情况下用接口返回的（含本空间自定义角色）——写死会让自定义角色永远分配不出去。
 */
const FALLBACK_ROLES: RoleView[] = [
  {
    id: "",
    key: "admin",
    name: "admin",
    description: null,
    builtin: true,
    namespaceId: null,
    policies: [],
  },
  {
    id: "",
    key: "operator",
    name: "operator",
    description: null,
    builtin: true,
    namespaceId: null,
    policies: [],
  },
  {
    id: "",
    key: "viewer",
    name: "viewer",
    description: null,
    builtin: true,
    namespaceId: null,
    policies: [],
  },
];

/** 资源构建质量类型的文案；后端新增类型时原样显示，不假装认识。 */
const QUALITY_LABEL: Record<string, MessageKey> = {
  invalidEndpoints: "nsOverview.stats.quality.kind.invalidEndpoints",
  duplicateEndpoints: "nsOverview.stats.quality.kind.duplicateEndpoints",
  tagVariantsTruncated: "nsOverview.stats.quality.kind.tagVariantsTruncated",
  nameCollisions: "nsOverview.stats.quality.kind.nameCollisions",
};

/** RFC3339 → 本地时间，精确到分钟 */
function formatStamp(value: string | null): string | null {
  if (!value) return null;
  const time = new Date(value);
  if (Number.isNaN(time.getTime())) return value;
  return time.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

function defaultTimelineRange() {
  const to = new Date();
  const from = new Date(to);
  from.setUTCDate(from.getUTCDate() - 29);
  return {
    from: from.toISOString().slice(0, 10),
    to: to.toISOString().slice(0, 10),
  };
}

function nackSummaryItems(value: unknown): Array<{ message: string; count: number }> {
  if (!Array.isArray(value)) return [];
  return value.flatMap((item) => {
    if (
      typeof item === "object" &&
      item !== null &&
      "message" in item &&
      typeof item.message === "string" &&
      "count" in item &&
      typeof item.count === "number"
    ) {
      return [{ message: item.message, count: item.count }];
    }
    return [];
  });
}

/** 20px 状态标签：与空间列表同款（圆点承担语义色，文字保持中性） */
function Pill({
  tone,
  children,
}: {
  tone: "ok" | "warn" | "danger" | "idle";
  children: ReactNode;
}) {
  const toneClass = {
    ok: "bg-ok-soft",
    warn: "bg-warn-soft",
    danger: "bg-danger-soft",
    idle: "bg-idle-soft",
  }[tone];
  const dotClass = {
    ok: "bg-ok",
    warn: "bg-warn",
    danger: "bg-danger",
    idle: "bg-idle",
  }[tone];
  return (
    <span
      className={`inline-flex h-5 items-center gap-1 whitespace-nowrap rounded-tag px-1.5 text-micro font-medium text-ink-1 ${toneClass}`}
    >
      <span className={`size-1.5 shrink-0 rounded-full ${dotClass}`} aria-hidden />
      {children}
    </span>
  );
}

/** 秒数 → 紧凑时长（`90s` / `5m` / `2h10m`）。只用于「自启动以来」这类粗粒度展示 */
function formatUptime(secs: number): string {
  if (secs < 60) return `${secs}s`;
  const minutes = Math.floor(secs / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  return `${hours}h${minutes % 60}m`;
}

/** 秒数 → 「多久以前」的紧凑形态，单位由文案里的「前 / ago」补 */
function formatAgo(secs: number): string {
  return formatUptime(secs);
}

/** 一块内容的外壳：标题 + 右侧动作 + 内容 */
function Section({
  title,
  hint,
  actions,
  children,
}: {
  title: string;
  hint?: string;
  actions?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section className="rounded-panel border border-line bg-panel shadow-panel">
      <header className="flex items-start justify-between gap-3 border-b border-line-faint px-5 py-3">
        <div>
          <h2 className="title-section text-ink-1">{title}</h2>
          {hint ? <p className="mt-1 max-w-[68ch] text-meta text-ink-3">{hint}</p> : null}
        </div>
        {actions ? <div className="flex shrink-0 items-center gap-2">{actions}</div> : null}
      </header>
      {children}
    </section>
  );
}

/** 区块内的错误提示：保留已有内容，只挂一条带重试的横条 */
function SectionError({ message, onRetry }: { message: string; onRetry: () => void }) {
  const { t } = useI18n();
  return (
    <div
      role="status"
      className="flex items-center justify-between gap-3 bg-subtle px-5 py-2 text-meta text-ink-1 shadow-[inset_3px_0_0_var(--tone-danger)]"
    >
      <span className="truncate">{message}</span>
      <Button className="ghost-btn" type="text" size="small" onClick={onRetry}>
        {t("common.retry")}
      </Button>
    </div>
  );
}

export default function NamespaceOverviewPage() {
  const { nsId = "" } = useParams();
  const { pathname } = useLocation();
  const navigate = useNavigate();
  const section = pathname.split("/").at(-1) ?? "overview";
  const showOverview = section === "overview";
  const showActivity = section === "activity";
  const showAccess = section === "access";
  const { t } = useI18n();
  const { namespaces, refresh: refreshNamespaces } = useNamespaces();
  const permissions = useRuntimeStore((state) => state.permissions);
  const namespace = namespaces?.find((item) => item.id === nsId);

  const canReadMembers = can(permissions, nsId, "member", "read");
  /** 改名要空间级写权限（矩阵里 namespace:write 只给 admin） */
  const canEdit = can(permissions, nsId, "namespace", "write");
  const canWriteMembers = can(permissions, nsId, "member", "write");
  const canReadTokens = can(permissions, nsId, "token", "read");
  const canWriteTokens = can(permissions, nsId, "token", "write");

  // === 概览 ===
  /** 正在编辑的空间；`null` = 弹窗关闭 */
  const [editingTarget, setEditingTarget] = useState<NamespaceView | null>(null);
  // 运行状况：内存指标的空间切片（没有落库，所以是「自控制面启动以来」）
  const [stats, setStats] = useState<StatsView | null>(null);

  // === 活动与诊断 ===
  const [timeline, setTimeline] = useState<TimelineResponse | null>(null);
  const [timelineError, setTimelineError] = useState<string | null>(null);
  const [timelineLoading, setTimelineLoading] = useState(false);
  const [timelineRange, setTimelineRange] = useState(defaultTimelineRange);
  const [pushResults, setPushResults] = useState<PushResultView[] | null>(null);

  // === 成员 ===
  /** 自定义角色管理弹窗 */
  const [managingRoles, setManagingRoles] = useState(false);
  const [members, setMembers] = useState<MemberView[] | null>(null);
  const [membersError, setMembersError] = useState<string | null>(null);
  const [addingMember, setAddingMember] = useState(false);
  const [memberSubmitting, setMemberSubmitting] = useState(false);
  const [memberForm] = Form.useForm<AddMemberRequest>();
  /** 可分配的角色：内置 + 本空间自定义。来源是接口，不是写死的三个 */
  const [assignableRoles, setAssignableRoles] = useState<RoleView[] | null>(null);
  /** 改角色：目标成员 + 勾选的角色集合（提交即最终态） */
  const [roleTarget, setRoleTarget] = useState<MemberView | null>(null);
  const [roleSelection, setRoleSelection] = useState<string[]>([]);
  const [roleSubmitting, setRoleSubmitting] = useState(false);

  // === 令牌 ===
  const [tokens, setTokens] = useState<ProxyTokenView[] | null>(null);
  const [tokensError, setTokensError] = useState<string | null>(null);
  const [issuing, setIssuing] = useState(false);
  const [issuingSubmitting, setIssuingSubmitting] = useState(false);
  /** 签发结果：明文只在这里出现一次，关闭弹窗即丢弃 */
  const [issued, setIssued] = useState<IssueProxyTokenResponse | null>(null);
  const [tokenForm] = Form.useForm<{ name: string; expiresAt?: unknown }>();

  const loadTimeline = useCallback(
    async (cursor?: string, append = false) => {
      setTimelineError(null);
      setTimelineLoading(true);
      try {
        const params = new URLSearchParams({
          from: `${timelineRange.from}T00:00:00Z`,
          to: `${timelineRange.to}T23:59:59.999999Z`,
          limit: "50",
        });
        if (cursor) params.set("cursor", cursor);
        const payload = await getJson<TimelineResponse>(
          `${API_PREFIX}/namespaces/${nsId}/timeline?${params.toString()}`,
        );
        setTimeline((current) =>
          append && current
            ? { ...payload, events: [...current.events, ...payload.events] }
            : payload,
        );
      } catch (err) {
        setTimelineError(errorMessage(err));
        if (!append) setTimeline(null);
      } finally {
        setTimelineLoading(false);
      }
    },
    [nsId, timelineRange],
  );

  const loadPushResults = useCallback(async () => {
    try {
      const payload = await getJson<PushResultListResponse>(
        `${API_PREFIX}/namespaces/${nsId}/push-results?limit=50`,
      );
      setPushResults(payload.results);
    } catch {
      setPushResults([]);
    }
  }, [nsId]);

  const loadStats = useCallback(async () => {
    try {
      setStats(await getJson<StatsView>(`${API_PREFIX}/namespaces/${nsId}/stats`));
    } catch {
      // 指标拿不到不影响这一页的主干（空间信息、成员、令牌），静默降级
      setStats(null);
    }
  }, [nsId]);

  const loadRoles = useCallback(async () => {
    try {
      const payload = await getJson<RoleListResponse>(`${API_PREFIX}/namespaces/${nsId}/roles`);
      setAssignableRoles(payload.roles);
    } catch {
      // 拿不到就退回内置三个：至少内置角色还能分配，不至于整块不可用
      setAssignableRoles(null);
    }
  }, [nsId]);

  const loadMembers = useCallback(async () => {
    if (!canReadMembers) return;
    setMembersError(null);
    try {
      const payload = await getJson<MemberListResponse>(`${API_PREFIX}/namespaces/${nsId}/members`);
      setMembers(payload.members);
    } catch (err) {
      setMembersError(errorMessage(err));
    }
  }, [canReadMembers, nsId]);

  const loadTokens = useCallback(async () => {
    if (!canReadTokens) return;
    setTokensError(null);
    try {
      const payload = await getJson<ProxyTokenListResponse>(
        `${API_PREFIX}/namespaces/${nsId}/tokens`,
      );
      setTokens(payload.tokens);
    } catch (err) {
      setTokensError(errorMessage(err));
    }
  }, [canReadTokens, nsId]);

  useEffect(() => {
    if (showOverview || showActivity) void loadStats();
    if (showActivity) {
      void loadTimeline();
      void loadPushResults();
    }
    if (showAccess) {
      void loadMembers();
      void loadTokens();
      if (canReadMembers) void loadRoles();
    }
  }, [
    canReadMembers,
    loadMembers,
    loadTimeline,
    loadPushResults,
    loadRoles,
    loadStats,
    loadTokens,
    showAccess,
    showActivity,
    showOverview,
  ]);

  // 推送回执的汇总：成功率只在有回执时才算，别把 0/0 显示成 0%
  const pushAcked = stats ? stats.push.reduce((sum, item) => sum + item.acked, 0) : 0;
  const pushTotal = stats ? stats.push.reduce((sum, item) => sum + item.acked + item.nacked, 0) : 0;
  const errorTotal = stats ? stats.errors.reduce((sum, item) => sum + item.count, 0) : 0;
  const qualityTotal = stats ? stats.quality.reduce((sum, item) => sum + item.count, 0) : 0;

  const openAddMember = () => {
    memberForm.resetFields();
    setAddingMember(true);
  };

  const submitMember = async () => {
    let values: AddMemberRequest;
    try {
      values = await memberForm.validate();
    } catch {
      return;
    }
    setMemberSubmitting(true);
    try {
      const payload = await postJson<MemberListResponse>(
        `${API_PREFIX}/namespaces/${nsId}/members`,
        { user: values.user.trim(), role: values.role },
      );
      setMembers(payload.members);
      setAddingMember(false);
      Message.success(t("members.add.done"));
      // 权限集可能因为这次绑定变化（比如把自己加了进来）
      void refreshPermissions();
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setMemberSubmitting(false);
    }
  };

  const removeMember = (member: MemberView) => {
    Modal.confirm({
      title: t("members.remove.title"),
      content: (
        <div className="flex flex-col gap-1">
          <span>{t("members.remove.confirm", { email: member.email })}</span>
          <span className="text-meta text-ink-3">{t("members.remove.hint")}</span>
        </div>
      ),
      okText: t("members.remove.ok"),
      cancelText: t("common.cancel"),
      okButtonProps: { status: "danger" },
      onOk: async () => {
        try {
          const payload = await deleteJson<MemberListResponse>(
            `${API_PREFIX}/namespaces/${nsId}/members/${encodeURIComponent(member.email)}`,
          );
          setMembers(payload.members);
          Message.success(t("members.remove.done"));
          void refreshPermissions();
        } catch (err) {
          Message.error(errorMessage(err));
        }
      },
    });
  };

  /**
   * 改角色：走「整体替换」接口，**一次请求一个事务**。
   *
   * 曾经的写法是 `DELETE`（收回全部）再 `POST`（授予新的）——两步之间失败，人就被
   * 踢出空间了。现在 `PUT .../members/{user}/roles` 收的是最终集合，空集合才等于
   * 移出空间。
   */
  const submitRole = async () => {
    if (!roleTarget) return;
    setRoleSubmitting(true);
    try {
      const payload = await putJson<MemberListResponse>(
        `${API_PREFIX}/namespaces/${nsId}/members/${encodeURIComponent(roleTarget.email)}/roles`,
        { roles: roleSelection } satisfies SetRolesRequest,
      );
      setMembers(payload.members);
      setRoleTarget(null);
      Message.success(t("members.role.done"));
      // 改的可能就是自己：权限集变了，菜单要跟着变
      void refreshPermissions();
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setRoleSubmitting(false);
    }
  };

  const openIssue = () => {
    tokenForm.resetFields();
    setIssued(null);
    setIssuing(true);
  };

  const closeIssue = () => {
    setIssuing(false);
    // 关掉就不再保留明文，哪怕它还在组件状态里
    setIssued(null);
  };

  const submitIssue = async () => {
    // `expiresAt` 的类型不固定（DatePicker 在 Form 里给字符串），交给 `toEndOfLocalDay`
    let values: { name: string; expiresAt?: unknown };
    try {
      values = await tokenForm.validate();
    } catch {
      return;
    }
    setIssuingSubmitting(true);
    try {
      const payload = await postJson<IssueProxyTokenResponse>(
        `${API_PREFIX}/namespaces/${nsId}/tokens`,
        {
          name: values.name.trim(),
          // 当天 23:59:59 收尾，避免「选了今天、签发完就过期」
          expiresAt: toEndOfLocalDay(values.expiresAt),
        } satisfies IssueProxyTokenRequest,
      );
      setIssued(payload);
      void loadTokens();
      Message.success(t("tokens.issue.done"));
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setIssuingSubmitting(false);
    }
  };

  const revokeToken = (token: ProxyTokenView) => {
    Modal.confirm({
      title: t("tokens.revoke.title"),
      content: (
        <div className="flex flex-col gap-1">
          <span>{t("tokens.revoke.confirm", { name: token.name })}</span>
          <span className="text-meta text-ink-3">{t("tokens.revoke.hint")}</span>
        </div>
      ),
      okText: t("tokens.revoke.ok"),
      cancelText: t("common.cancel"),
      okButtonProps: { status: "danger" },
      onOk: async () => {
        try {
          await deleteJson<null>(`${API_PREFIX}/namespaces/${nsId}/tokens/${token.id}`);
          Message.success(t("tokens.revoke.done"));
          void loadTokens();
        } catch (err) {
          Message.error(errorMessage(err));
        }
      },
    });
  };

  const copyIssued = async () => {
    if (!issued) return;
    try {
      await navigator.clipboard.writeText(issued.token);
      Message.success(t("tokens.issued.copied"));
    } catch {
      // 非安全上下文（http 且非 localhost）拿不到剪贴板权限：让用户自己选中复制
      Message.warning(t("tokens.issued.copyManual"));
    }
  };

  const memberColumns: TableColumnProps<MemberView>[] = [
    {
      title: t("members.col.user"),
      render: (_: unknown, record: MemberView) => (
        <div className="flex flex-col">
          <span className="text-ink-1">{record.email}</span>
          {record.nickname ? (
            <span className="text-micro text-ink-3">{record.nickname}</span>
          ) : null}
        </div>
      ),
    },
    {
      title: t("members.col.roles"),
      width: 200,
      render: (_: unknown, record: MemberView) => (
        <span className="flex flex-wrap items-center gap-1">
          {record.roles.map((role) => {
            const label = ROLE_LABEL[role];
            return (
              <Pill key={role} tone={role === "admin" ? "warn" : "idle"}>
                {label ? t(label) : role}
              </Pill>
            );
          })}
        </span>
      ),
    },
    {
      title: t("members.col.actions"),
      width: 148,
      render: (_: unknown, record: MemberView) => (
        <span className="flex items-center gap-0.5">
          <Button
            type="text"
            size="small"
            disabled={!canWriteMembers}
            onClick={() => {
              // 预填当前角色：勾选框展示的就是「他现在是什么」，取消即收回
              setRoleSelection([...record.roles]);
              setRoleTarget(record);
            }}
          >
            {t("members.role.change")}
          </Button>
          <Button
            type="text"
            size="small"
            status="danger"
            disabled={!canWriteMembers}
            onClick={() => removeMember(record)}
          >
            {t("members.remove.ok")}
          </Button>
        </span>
      ),
    },
  ];

  const tokenColumns: TableColumnProps<ProxyTokenView>[] = [
    {
      title: t("tokens.col.name"),
      width: 150,
      dataIndex: "name",
      render: (name: string) => <span className="font-medium text-ink-1">{name}</span>,
    },
    {
      title: t("tokens.col.hint"),
      dataIndex: "hint",
      width: 130,
      render: (hint: string) => <span className="font-mono text-meta text-ink-2">{hint}…</span>,
    },
    {
      title: t("tokens.col.created"),
      dataIndex: "createdAt",
      width: 160,
      render: (value: string) => (
        <span className="text-meta text-ink-2 tnum">{formatStamp(value)}</span>
      ),
    },
    {
      title: t("tokens.col.lastUsed"),
      dataIndex: "lastUsedAt",
      width: 160,
      render: (value: string | null) =>
        value ? (
          <span className="text-meta text-ink-2 tnum">{formatStamp(value)}</span>
        ) : (
          <span className="text-meta text-ink-3">{t("tokens.neverUsed")}</span>
        ),
    },
    {
      title: t("tokens.col.expires"),
      dataIndex: "expiresAt",
      width: 160,
      render: (value: string | null) =>
        value ? (
          <span className="text-meta text-ink-2 tnum">{formatStamp(value)}</span>
        ) : (
          <span className="text-meta text-ink-3">{t("tokens.longLived")}</span>
        ),
    },
    {
      title: t("tokens.col.status"),
      width: 110,
      render: (_: unknown, record: ProxyTokenView) => {
        if (record.revokedAt) return <Pill tone="idle">{t("tokens.status.revoked")}</Pill>;
        if (record.expiresAt && new Date(record.expiresAt).getTime() < Date.now()) {
          return <Pill tone="danger">{t("tokens.status.expired")}</Pill>;
        }
        return <Pill tone="ok">{t("tokens.status.active")}</Pill>;
      },
    },
    {
      title: t("tokens.col.actions"),
      width: 88,
      render: (_: unknown, record: ProxyTokenView) => (
        <Button
          type="text"
          size="small"
          status="danger"
          disabled={!canWriteTokens || record.revokedAt !== null}
          onClick={() => revokeToken(record)}
        >
          {t("tokens.revoke.ok")}
        </Button>
      ),
    },
  ];

  // 空间还没加载出来（列表请求在路上）：不先宣布「不存在」
  if (!namespace) {
    return (
      <PageShell title={t("nsOverview.title")}>
        <div className="rounded-panel border border-line bg-panel p-8">
          <p className="text-meta text-ink-2">
            {namespaces === null ? t("common.loading") : t("nsOverview.notFound")}
          </p>
          {namespaces === null ? null : (
            <Button className="mt-3" size="small" onClick={() => void refreshNamespaces()}>
              {t("common.refresh")}
            </Button>
          )}
        </div>
      </PageShell>
    );
  }

  return (
    <PageShell
      title={
        showOverview
          ? namespace.name
          : `${namespace.name} · ${t(showAccess ? "nav.page.access" : "nav.page.activity")}`
      }
      description={t("nsOverview.description")}
      actions={
        <div className="flex items-center gap-2">
          <Button size="small" onClick={() => navigate(`/namespace/${nsId}/integrate`)}>
            {t("integration.open")}
          </Button>
          <Button
            icon={<IconRefresh />}
            size="small"
            aria-label={t("common.refresh")}
            onClick={() => {
              void refreshNamespaces();
              if (showOverview || showActivity) void loadStats();
              if (showActivity) {
                void loadTimeline();
                void loadPushResults();
              }
              if (showAccess) {
                void loadMembers();
                void loadTokens();
                if (canReadMembers) void loadRoles();
              }
            }}
          />
        </div>
      }
    >
      <div hidden={!showOverview} className="flex flex-col gap-5">
        {/* 空间信息：字段全都来自列表接口，没有单独的详情接口 */}
        {/*
        改名两处都能进：列表页是系统管理员的视角（按行批量处理），这里是空间内
        管理员的视角（进来之后顺手改，不必退回列表再找一次）。
        两处共用一个弹窗组件，风险提示只有一份。
      */}
        <Section
          title={t("nsOverview.info.title")}
          actions={
            canEdit ? (
              <Button size="small" icon={<IconEdit />} onClick={() => setEditingTarget(namespace)}>
                {t("nsEdit.action")}
              </Button>
            ) : null
          }
        >
          <dl className="grid grid-cols-2 gap-x-6 gap-y-3 px-5 py-4 md:grid-cols-3">
            <div className="flex flex-col gap-0.5">
              <dt className="text-micro text-ink-3">{t("nsOverview.info.id")}</dt>
              <dd className="font-mono text-meta text-ink-2 break-all">{namespace.id}</dd>
            </div>
            <div className="flex flex-col gap-0.5">
              <dt className="text-micro text-ink-3">{t("nsOverview.info.status")}</dt>
              <dd className="text-body text-ink-1">
                {namespace.status}
                {namespace.isDefault ? (
                  <span className="ml-2">
                    <Pill tone="ok">{t("nsOverview.info.default")}</Pill>
                  </span>
                ) : null}
              </dd>
            </div>
            <div className="flex flex-col gap-0.5">
              <dt className="text-micro text-ink-3">{t("nsOverview.info.selector")}</dt>
              <dd className="text-meta text-ink-2">
                {namespace.selector ? (
                  <span className="font-mono">{namespace.selector}</span>
                ) : (
                  <NoneValue />
                )}
              </dd>
              <p className="text-micro text-ink-3">{t("nsOverview.info.selector.hint")}</p>
            </div>
            <div className="flex flex-col gap-0.5">
              <dt className="text-micro text-ink-3">{t("nsOverview.info.version")}</dt>
              <dd className="text-meta text-ink-2 tnum" title={String(namespace.version)}>
                {namespace.version}
              </dd>
            </div>
            <div className="flex flex-col gap-0.5">
              <dt className="text-micro text-ink-3">{t("nsOverview.info.push")}</dt>
              <dd>
                {namespace.pushPaused ? (
                  <Pill tone="warn">{t("nsOverview.info.push.paused")}</Pill>
                ) : (
                  <Pill tone="ok">{t("nsOverview.info.push.open")}</Pill>
                )}
              </dd>
            </div>
          </dl>
        </Section>

        {/* 运行状况：全部来自控制面内存，重启即清零，所以只报「自启动以来」 */}
        <Section
          title={t("nsOverview.stats.title")}
          hint={t("nsOverview.stats.hint", { uptime: formatUptime(stats?.uptimeSecs ?? 0) })}
        >
          {stats === null ? (
            <p className="px-5 py-6 text-center text-meta text-ink-3">{t("common.loading")}</p>
          ) : (
            <div className="flex flex-col gap-4 px-5 py-4">
              <div className="flex flex-wrap gap-x-8 gap-y-3">
                <div className="flex flex-col gap-0.5">
                  <span className="text-micro text-ink-3">{t("nsOverview.stats.push")}</span>
                  <span className="text-body text-ink-1 tnum">
                    {pushTotal === 0
                      ? t("nsOverview.stats.push.none")
                      : t("nsOverview.stats.push.rate", {
                          rate: Math.round((pushAcked / pushTotal) * 100),
                          acked: pushAcked,
                          nacked: pushTotal - pushAcked,
                        })}
                  </span>
                </div>
                <div className="flex flex-col gap-0.5">
                  <span className="text-micro text-ink-3">{t("nsOverview.stats.errors")}</span>
                  <span className="text-body text-ink-1 tnum">
                    {stats.errors.length === 0
                      ? t("nsOverview.stats.errors.none")
                      : t("nsOverview.stats.errors.count", { count: errorTotal })}
                  </span>
                </div>
                <div className="flex flex-col gap-0.5">
                  <span className="text-micro text-ink-3">{t("nsOverview.stats.quality")}</span>
                  <span className="text-body text-ink-1 tnum">
                    {qualityTotal === 0
                      ? t("nsOverview.stats.quality.none")
                      : t("nsOverview.stats.quality.count", { count: qualityTotal })}
                  </span>
                </div>
              </div>

              {stats.errors.length > 0 ? (
                <ul className="flex flex-col gap-1">
                  {stats.errors.slice(0, 5).map((item) => (
                    <li
                      key={`${item.kind}:${item.code}:${item.op}`}
                      className="flex flex-wrap items-center justify-between gap-2 rounded-control bg-subtle px-3 py-1.5"
                    >
                      <span className="font-mono text-micro text-ink-2">
                        {item.kind} · {item.code}
                        <span className="ml-2 text-ink-3">{item.op}</span>
                      </span>
                      <span className="text-micro text-ink-3 tnum">
                        {t("nsOverview.stats.errorLine", {
                          count: item.count,
                          ago: formatAgo(item.lastSeenSecs),
                        })}
                      </span>
                    </li>
                  ))}
                </ul>
              ) : null}

              {stats.push.length > 0 ? (
                <ul className="flex flex-wrap gap-2">
                  {stats.push.map((item) => (
                    <li
                      key={`${item.namespaceId}:${item.kind}`}
                      className="rounded-control bg-subtle px-3 py-1.5 text-micro text-ink-2"
                    >
                      <span className="font-mono">{item.kind}</span>
                      <span className="ml-2 tnum text-ink-3">
                        ack {item.acked} / nack {item.nacked}
                      </span>
                    </li>
                  ))}
                </ul>
              ) : null}

              {stats.quality.length > 0 ? (
                <ul className="flex flex-wrap gap-2">
                  {stats.quality.map((item) => {
                    const label = QUALITY_LABEL[item.kind];
                    return (
                      <li
                        key={`${item.namespaceId}:${item.kind}`}
                        className="rounded-control bg-subtle px-3 py-1.5 text-micro text-ink-2"
                      >
                        <span>{label ? t(label) : item.kind}</span>
                        <span className="ml-2 tnum text-ink-3">
                          {t("nsOverview.stats.quality.count", { count: item.count })}
                        </span>
                      </li>
                    );
                  })}
                </ul>
              ) : null}
            </div>
          )}
        </Section>
      </div>

      <div hidden={!showActivity} className="flex flex-col gap-5">
        <Section title={t("timeline.title")} hint={t("timeline.hint")}>
          <div className="flex flex-wrap items-end gap-3 border-b border-line-faint px-5 py-3">
            <label className="flex flex-col gap-1 text-micro text-ink-3">
              <span>{t("timeline.from")}</span>
              <input
                type="date"
                value={timelineRange.from}
                onChange={(event) =>
                  setTimelineRange((range) => ({ ...range, from: event.target.value }))
                }
                className="rounded border border-line bg-panel px-2 py-1.5 text-meta text-ink-1"
              />
            </label>
            <label className="flex flex-col gap-1 text-micro text-ink-3">
              <span>{t("timeline.to")}</span>
              <input
                type="date"
                value={timelineRange.to}
                onChange={(event) =>
                  setTimelineRange((range) => ({ ...range, to: event.target.value }))
                }
                className="rounded border border-line bg-panel px-2 py-1.5 text-meta text-ink-1"
              />
            </label>
            <span className="mr-auto text-micro text-ink-3">{t("timeline.utc")}</span>
            <Button
              size="small"
              icon={<IconRefresh />}
              loading={timelineLoading}
              onClick={() => void loadTimeline()}
            >
              {t("common.refresh")}
            </Button>
          </div>
          {timelineError ? (
            <p className="px-5 py-4 text-meta text-danger">{timelineError}</p>
          ) : null}
          {timeline === null ? (
            timelineError ? null : (
              <p className="px-5 py-6 text-center text-meta text-ink-3">{t("common.loading")}</p>
            )
          ) : timeline.events.length === 0 ? (
            <p className="px-5 py-8 text-center text-meta text-ink-3">{t("timeline.empty")}</p>
          ) : (
            <div className="flex flex-col">
              {timeline.events.map((event) => {
                const details = event.details;
                const nackSummary = nackSummaryItems(details.nackSummary);
                const sourceLabel = t(
                  ({
                    audit: "timeline.source.audit",
                    instance: "timeline.source.instance",
                    push: "timeline.source.push",
                    availability: "timeline.source.availability",
                    webhook: "timeline.source.webhook",
                  }[event.source] ?? "timeline.source.audit") as MessageKey,
                );
                const eventLabel =
                  event.source === "push"
                    ? t("timeline.pushEvent")
                    : event.source === "availability"
                      ? t("timeline.availabilityEvent")
                      : event.eventType;
                const resourcePath =
                  event.resourceType === "policy"
                    ? `/namespace/${nsId}/policies?focusId=${encodeURIComponent(event.resourceKey ?? "")}`
                    : event.resourceType === "combined"
                      ? `/namespace/${nsId}/configs?tab=combined&focusId=${encodeURIComponent(event.resourceKey ?? "")}`
                      : event.resourceType === "config"
                        ? `/namespace/${nsId}/configs?focusId=${encodeURIComponent(event.resourceKey ?? "")}`
                        : null;

                return (
                  <div
                    key={event.id}
                    className="flex flex-col gap-2 border-b border-line-faint px-5 py-3 last:border-b-0"
                  >
                    <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
                      <span className="rounded-tag bg-canvas px-1.5 py-0.5 text-micro text-ink-2">
                        {sourceLabel}
                      </span>
                      <span className="text-meta text-ink-1">{eventLabel}</span>
                      {event.status ? (
                        <span
                          className={`rounded-tag px-1.5 py-0.5 text-micro ${
                            ["failed", "nack", "unhealthy"].includes(event.status)
                              ? "bg-danger-soft text-danger"
                              : "bg-canvas text-ink-2"
                          }`}
                        >
                          {event.status}
                        </span>
                      ) : null}
                      <span className="ml-auto text-micro text-ink-3 tnum">
                        {event.timePrecision === "day"
                          ? String(details.day ?? event.occurredAt.slice(0, 10))
                          : formatStamp(event.occurredAt)}
                      </span>
                    </div>
                    <div className="flex flex-wrap items-baseline gap-x-4 gap-y-1 text-micro text-ink-2">
                      {event.actor ? <span>{event.actor}</span> : null}
                      {event.serviceName ? <span>{event.serviceName}</span> : null}
                      {event.resourceType && event.resourceKey ? (
                        <span>
                          {event.resourceType}:{" "}
                          <span className="font-mono">{event.resourceKey}</span>
                        </span>
                      ) : null}
                      {event.version !== null ? (
                        <span className="tnum">
                          {t("timeline.version")} {formatMicros(event.version)}
                        </span>
                      ) : null}
                      {event.source === "push" ? (
                        <span>
                          {t("push.col.ack")} {String(details.ackCount ?? 0)} · {t("push.col.nack")}{" "}
                          {String(details.nackCount ?? 0)}
                        </span>
                      ) : null}
                      {event.source === "availability" ? (
                        <span>
                          {t("timeline.healthSeconds", {
                            healthy: String(details.healthySec ?? 0),
                            checked: String(details.checkedSec ?? 0),
                          })}
                        </span>
                      ) : null}
                      {event.source === "webhook" ? (
                        <span>
                          {t("timeline.deliveryMeta", {
                            attempts: String(details.attempts ?? 0),
                            code: String(details.httpCode ?? "—"),
                          })}
                        </span>
                      ) : null}
                      {event.serviceId ? (
                        <Button
                          type="text"
                          size="mini"
                          onClick={() => navigate(`/namespace/${nsId}/services/${event.serviceId}`)}
                        >
                          {t("timeline.openService")}
                        </Button>
                      ) : resourcePath ? (
                        <Button type="text" size="mini" onClick={() => navigate(resourcePath)}>
                          {t("timeline.openResource")}
                        </Button>
                      ) : null}
                    </div>
                    {nackSummary.length > 0 ? (
                      <ul className="flex flex-col gap-0.5 pl-1">
                        {nackSummary.slice(0, 3).map((item) => (
                          <li
                            key={item.message}
                            className="flex items-baseline gap-2 text-micro text-ink-2"
                          >
                            <span className="shrink-0 rounded-tag bg-danger-soft px-1 text-danger tnum">
                              {item.count}
                            </span>
                            <span className="font-mono break-all">{item.message}</span>
                          </li>
                        ))}
                      </ul>
                    ) : null}
                  </div>
                );
              })}
            </div>
          )}
          {timeline?.hasMore && timeline.nextCursor ? (
            <div className="border-t border-line-faint px-5 py-3 text-center">
              <Button
                size="small"
                loading={timelineLoading}
                onClick={() => void loadTimeline(timeline.nextCursor ?? undefined, true)}
              >
                {t("timeline.loadMore")}
              </Button>
            </div>
          ) : null}
        </Section>

        {/* 推送回执：运行状况只给总量，这里按版本看「谁没收下、为什么」 */}
        <Section
          title={`${t("push.title")}${pushResults ? ` · ${pushResults.length}` : ""}`}
          hint={t("push.hint")}
          actions={
            <Button
              size="small"
              icon={<IconRefresh />}
              aria-label={t("common.refresh")}
              onClick={() => void loadPushResults()}
            />
          }
        >
          {pushResults === null ? (
            <p className="px-5 py-6 text-center text-meta text-ink-3">{t("common.loading")}</p>
          ) : pushResults.length === 0 ? (
            <p className="px-5 py-8 text-center text-meta text-ink-3">{t("push.empty")}</p>
          ) : (
            <div className="flex flex-col">
              {pushResults.map((row) => (
                <div
                  key={row.version}
                  className="flex flex-col gap-1 border-b border-line-faint px-5 py-2.5 last:border-b-0"
                >
                  <div className="flex flex-wrap items-baseline gap-x-4 gap-y-1">
                    <span className="text-micro text-ink-3">{t("push.col.version")}</span>
                    <span className="tnum text-meta text-ink-1" title={String(row.version)}>
                      {formatMicros(row.version)}
                    </span>
                    <span className="text-micro text-ink-3">
                      {t("push.col.ack")}{" "}
                      <span className="tnum text-meta text-ok">{row.ackCount}</span>
                    </span>
                    <span className="text-micro text-ink-3">
                      {t("push.col.nack")}{" "}
                      <span
                        className={`tnum text-meta ${row.nackCount > 0 ? "text-danger" : "text-ink-2"}`}
                      >
                        {row.nackCount}
                      </span>
                    </span>
                    <span className="ml-auto text-micro text-ink-3 tnum">
                      {formatStamp(row.updatedAt)}
                    </span>
                  </div>
                  {row.nackSummary.length > 0 ? (
                    <ul className="flex flex-col gap-0.5 pl-1">
                      {row.nackSummary.slice(0, 3).map((item) => (
                        <li
                          key={item.message}
                          className="flex items-baseline gap-2 text-micro text-ink-2"
                        >
                          <span className="shrink-0 rounded-tag bg-danger-soft px-1 text-danger tnum">
                            {item.count}
                          </span>
                          <span className="font-mono break-all">{item.message}</span>
                        </li>
                      ))}
                    </ul>
                  ) : null}
                </div>
              ))}
            </div>
          )}
        </Section>
      </div>

      <div hidden={!showAccess} className="flex flex-col gap-5">
        {/* 成员：只有 token 权限的人也能进这一页，不能给他一张永远「加载中」的表 */}
        {canReadMembers ? (
          <Section
            title={`${t("members.title")}${members ? ` · ${members.length}` : ""}`}
            hint={t("members.hint")}
            actions={
              // 看角色只需要读权限；加人另判写权限——把两者绑在同一个开关上，
              // 只读的人连「他为什么进不来」都查不了
              <>
                <Button size="small" onClick={() => setManagingRoles(true)}>
                  {t("roles.manage")}
                </Button>
                {canWriteMembers ? (
                  <Button size="small" type="primary" icon={<IconPlus />} onClick={openAddMember}>
                    {t("members.add")}
                  </Button>
                ) : null}
              </>
            }
          >
            {membersError ? (
              <SectionError message={membersError} onRetry={() => void loadMembers()} />
            ) : null}
            <Table
              rowKey="userId"
              size="small"
              border={false}
              pagination={false}
              data={members ?? []}
              columns={memberColumns}
              noDataElement={
                members === null ? (
                  <p className="px-5 py-8 text-center text-meta text-ink-3">
                    {t("common.loading")}
                  </p>
                ) : (
                  <p className="px-5 py-8 text-center text-meta text-ink-3">{t("members.empty")}</p>
                )
              }
            />
          </Section>
        ) : null}

        {/* 令牌：非管理员直接不显示整块（矩阵里 token 只授 admin） */}
        {canReadTokens ? (
          <Section
            title={`${t("tokens.title")}${tokens ? ` · ${tokens.length}` : ""}`}
            hint={t("tokens.hint")}
            actions={
              canWriteTokens ? (
                <Button size="small" type="primary" icon={<IconPlus />} onClick={openIssue}>
                  {t("tokens.issue")}
                </Button>
              ) : null
            }
          >
            {tokensError ? (
              <SectionError message={tokensError} onRetry={() => void loadTokens()} />
            ) : null}
            <Table
              rowKey="id"
              size="small"
              border={false}
              pagination={false}
              data={tokens ?? []}
              columns={tokenColumns}
              scroll={{ x: 900 }}
              noDataElement={
                tokens === null ? (
                  <p className="px-5 py-8 text-center text-meta text-ink-3">
                    {t("common.loading")}
                  </p>
                ) : (
                  <p className="px-5 py-8 text-center text-meta text-ink-3">{t("tokens.empty")}</p>
                )
              }
            />
          </Section>
        ) : null}
      </div>

      {/* 添加成员 */}
      <Modal
        title={t("members.add")}
        visible={addingMember}
        onCancel={() => setAddingMember(false)}
        onOk={submitMember}
        okText={t("members.add.submit")}
        cancelText={t("common.cancel")}
        style={{ width: 480 }}
        okButtonProps={{ loading: memberSubmitting, disabled: memberSubmitting }}
        cancelButtonProps={{ disabled: memberSubmitting }}
      >
        <Form form={memberForm} layout="vertical">
          <Form.Item
            label={t("members.add.email")}
            field="user"
            extra={
              <span className="flex flex-col gap-0.5">
                <span>{t("members.add.email.hint")}</span>
                <span>{t("members.add.appendHint")}</span>
              </span>
            }
            rules={[{ required: true, message: t("members.add.email.required") }]}
          >
            <Input placeholder="ops@example.com" autoComplete="off" spellCheck={false} />
          </Form.Item>
          <Form.Item
            label={t("members.add.role")}
            field="role"
            initialValue="viewer"
            rules={[{ required: true }]}
          >
            <Select
              options={(assignableRoles ?? FALLBACK_ROLES).map((role) => ({
                label: ROLE_LABEL[role.key] ? t(ROLE_LABEL[role.key] as MessageKey) : role.name,
                value: role.key,
              }))}
            />
          </Form.Item>
        </Form>
      </Modal>

      <RoleManager nsId={nsId} open={managingRoles} onClose={() => setManagingRoles(false)} />

      <EditNamespaceDialog
        namespace={editingTarget}
        onClose={() => setEditingTarget(null)}
        onUpdated={() => {
          setEditingTarget(null);
          // 页面标题与空间信息都读列表缓存，不刷新就还挂着旧名
          void refreshNamespaces();
        }}
      />

      {/* 改角色：整组替换，不是追加 */}
      <Modal
        visible={roleTarget !== null}
        title={t("members.role.title", { email: roleTarget?.email ?? "" })}
        onCancel={() => setRoleTarget(null)}
        style={{ width: 480 }}
        footer={
          <div className="flex justify-end gap-2">
            <Button onClick={() => setRoleTarget(null)} disabled={roleSubmitting}>
              {t("common.cancel")}
            </Button>
            <Button type="primary" loading={roleSubmitting} onClick={submitRole}>
              {t("members.role.submit")}
            </Button>
          </div>
        }
      >
        <div className="flex flex-col gap-3">
          <p className="text-meta text-ink-2">{t("members.role.hint")}</p>
          <Checkbox.Group
            value={roleSelection}
            onChange={(value) => setRoleSelection(value as string[])}
          >
            <div className="flex flex-col gap-2">
              {(assignableRoles ?? FALLBACK_ROLES).map((role) => (
                <Checkbox key={role.key} value={role.key}>
                  <span className="inline-flex items-center gap-1.5">
                    {ROLE_LABEL[role.key] ? t(ROLE_LABEL[role.key] as MessageKey) : role.name}
                    <span className="font-mono text-micro text-ink-3">{role.key}</span>
                    {role.namespaceId ? (
                      <span className="rounded-tag bg-subtle px-1 text-micro text-ink-3">
                        {t("members.role.custom")}
                      </span>
                    ) : null}
                  </span>
                </Checkbox>
              ))}
            </div>
          </Checkbox.Group>
          {roleSelection.length === 0 ? (
            <p className="text-meta text-warn">{t("members.role.emptyWarn")}</p>
          ) : null}
        </div>
      </Modal>

      {/* 签发令牌：成功后同一弹窗切到结果态，明文只在这里出现一次 */}
      <Modal
        title={issued ? t("tokens.issued.title") : t("tokens.issue")}
        visible={issuing}
        onCancel={closeIssue}
        onOk={issued ? closeIssue : submitIssue}
        okText={issued ? t("common.close") : t("tokens.issue.submit")}
        cancelText={issued ? undefined : t("common.cancel")}
        cancelButtonProps={issued ? { style: { display: "none" } } : undefined}
        style={{ width: 560 }}
        okButtonProps={{ loading: issuingSubmitting, disabled: issuingSubmitting }}
        maskClosable={false}
      >
        {issued ? (
          <div className="flex flex-col gap-3">
            <p className="text-meta text-ink-2">{t("tokens.issued.warn")}</p>
            <div className="flex items-start gap-2">
              <code className="min-w-0 flex-1 rounded-control border border-line bg-subtle px-3 py-2 font-mono text-meta text-ink-1 break-all">
                {issued.token}
              </code>
              <Button icon={<IconCopy />} onClick={() => void copyIssued()} />
            </div>
            <p className="text-micro text-ink-3">
              {t("tokens.issued.name", { name: issued.name })} · {issued.hint}…
            </p>
          </div>
        ) : (
          <Form form={tokenForm} layout="vertical">
            <Form.Item
              label={t("tokens.issue.name")}
              field="name"
              extra={t("tokens.issue.name.hint")}
              rules={[{ required: true, message: t("tokens.issue.name.required") }]}
            >
              <Input placeholder="prod-proxy" autoComplete="off" spellCheck={false} />
            </Form.Item>
            <Form.Item
              label={t("tokens.issue.expires")}
              field="expiresAt"
              extra={t("tokens.issue.expires.hint")}
            >
              <DatePicker style={{ width: "100%" }} />
            </Form.Item>
          </Form>
        )}
      </Modal>
    </PageShell>
  );
}
