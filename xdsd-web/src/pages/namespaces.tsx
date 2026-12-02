/**
 * 空间列表 / 新建
 *
 * 列表数据来自 `GET /namespaces`，新建走 `POST /namespaces`（服务端会顺手把创建者
 * 绑成该空间管理员）。删除放在行操作里——它是**对空间这个实体**的动作，不是进到
 * 空间内部才做的事；而且删除是异步作业，进度要能在离开该空间之后还看得见。
 *
 * 状态呈现的三条硬规则：
 * - 加载中是**表头 + 静态骨架行**，不用全屏 Spin（Spin 只留给会话探测）；
 * - 刷新失败**不清空列表**，只在表格上方加一条提示，附带重试；
 * - 状态标签是自绘 20px pill，不用 Arco `Tag`（它的色族和项目 tone 不是一族）。
 */

import {
  Button,
  Form,
  Input,
  Message,
  Modal,
  Table,
  type TableColumnProps,
} from "@arco-design/web-react";
import type { RefInputType } from "@arco-design/web-react/es/Input";
import { IconExclamationCircle, IconPlus, IconRefresh } from "@arco-design/web-react/icon";
import { type ReactNode, useRef, useState } from "react";
import { useNavigate } from "react-router";

import type { CreateNamespaceRequest, NamespaceView } from "#/bindings";
import DeleteNamespaceDialog from "@/components/DeleteNamespaceDialog";
import NoneValue from "@/components/NoneValue";
import PageShell from "@/components/PageShell";
import RenameNamespaceDialog from "@/components/RenameNamespaceDialog";
import { refreshNamespaces, useNamespaces } from "@/hooks/useNamespaces";
import { useI18n } from "@/i18n";
import { can, canSystem } from "@/iam";
import { API_PREFIX } from "@/infra/env";
import { errorMessage, HttpError, postJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

/** 空间名：小写字母/数字开头结尾，中间允许连字符，总长 1~32 */
const NAME_PATTERN = /^[a-z0-9]([a-z0-9-]{0,30}[a-z0-9])?$/;

/** 选择器每一项必须是 `key=value` */
const SELECTOR_PART = /^[^=,\s]+=[^=,\s]+$/;

type Tone = "brand" | "ok" | "warn" | "danger" | "idle";

const TONE_CLASS: Record<Tone, string> = {
  // 唯一允许彩色文字的标签：`默认空间` 自解释，且 brand-ink 在 brand-soft 上有 5.7:1
  brand: "bg-brand-soft text-brand-ink",
  ok: "bg-ok-soft text-ink-1",
  // 其余一律中性文字：彩色文字压在 10% 同色底上只有约 4.0:1，11px 不过 AA
  warn: "bg-warn-soft text-ink-1",
  danger: "bg-danger-soft text-ink-1",
  idle: "bg-idle-soft text-ink-1",
};

/** 语义色只由圆点承担：圆点是图形，3:1 即可（亮 4.0 / 暗 6.5） */
const TONE_DOT: Record<Tone, string> = {
  brand: "bg-brand",
  ok: "bg-ok",
  warn: "bg-warn",
  danger: "bg-danger",
  idle: "bg-idle",
};

/** 20px 属性标签：字号 11、4px 圆角、左右 6px 内边距 */
function Pill({ tone, dot = true, children }: { tone: Tone; dot?: boolean; children: ReactNode }) {
  return (
    <span
      className={`inline-flex h-5 items-center gap-1 whitespace-nowrap rounded-tag px-1.5 text-micro font-medium ${TONE_CLASS[tone]}`}
    >
      {dot ? (
        <span className={`size-1.5 shrink-0 rounded-full ${TONE_DOT[tone]}`} aria-hidden />
      ) : null}
      {children}
    </span>
  );
}

/**
 * 表格里的状态：**行内形态**（6px 点 + 12px `text-ink-2`，无底色），
 * 与 chip 是两种不同形态，密度优先时用这个。
 */
/**
 * 状态值 → 语义色。**必须穷举**：给 `else → idle` 兜底会把「正在跑」的空间
 * 显示成灰点，与草稿态无法区分（灰点的含义是「不重要 / 无状态」）。
 */
const STATUS_TONE: Record<string, Tone> = {
  active: "ok",
  ready: "ok",
  connected: "ok",
  pending: "warn",
  paused: "warn",
  disabling: "warn",
  stale: "warn",
  deleting: "danger",
  error: "danger",
  unavailable: "danger",
  draft: "idle",
};

function StatusCell({ status }: { status: string | null | undefined }) {
  // 「没有值」与「值是 unknown」视觉都是 `—`，但读屏要能区分，交给 NoneValue
  if (!status) return <NoneValue />;
  if (status === "unknown") return <NoneValue raw={status} />;
  const tone = STATUS_TONE[status];
  // 认不出来的枚举：原样显示，不套语义色——套了就等于替后端宣布「这状态不重要」
  if (!tone) return <span className="text-meta text-ink-2">{status}</span>;
  return (
    <span className="inline-flex items-center gap-1.5 text-meta text-ink-2">
      <span className={`size-1.5 shrink-0 rounded-full ${TONE_DOT[tone]}`} aria-hidden />
      {status}
    </span>
  );
}

/** 骨架行的占位 id：静态列表，不需要按索引渲染 */
const SKELETON_ROWS = ["s1", "s2", "s3", "s4", "s5", "s6"] as const;

/** 加载骨架：静态、无动画，只表示「这里马上有行」 */
function SkeletonRows() {
  return (
    <div aria-hidden>
      {SKELETON_ROWS.map((row) => (
        <div
          key={row}
          className="flex h-10 items-center gap-5 border-b border-line-faint px-4 last:border-b-0"
        >
          <span className="h-3 w-[40%] rounded-tag bg-subtle" />
          <span className="h-3 w-12 rounded-tag bg-subtle" />
          <span className="h-3 w-16 rounded-tag bg-subtle" />
          <span className="h-3 w-10 rounded-tag bg-subtle" />
        </div>
      ))}
    </div>
  );
}

/** HH:mm:ss，本地时区；数字用 tnum 对齐（见 styles/index.css） */
function clockNow(): string {
  return new Date().toTimeString().slice(0, 8);
}

export default function NamespacesPage() {
  const { t } = useI18n();
  const navigate = useNavigate();
  const { namespaces, error, refresh } = useNamespaces();
  const permissions = useRuntimeStore((state) => state.permissions);
  const canCreate = canSystem(permissions, "namespace", "write");

  const [creating, setCreating] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [nameError, setNameError] = useState<string | null>(null);
  /** 正在准备删除的空间；`null` = 弹窗关闭 */
  const [deletingTarget, setDeletingTarget] = useState<NamespaceView | null>(null);
  /** 正在改名的空间；`null` = 弹窗关闭 */
  const [renamingTarget, setRenamingTarget] = useState<NamespaceView | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  const [refreshedAt, setRefreshedAt] = useState<string | null>(null);
  const [refreshError, setRefreshError] = useState<string | null>(null);
  const [form] = Form.useForm<CreateNamespaceRequest>();
  const nameRef = useRef<RefInputType>(null);

  const loading = namespaces === null && !error;

  /** 刷新：成功才更新时间戳；失败保留列表，只挂一条提示 */
  const refreshList = async () => {
    setRefreshing(true);
    setRefreshError(null);
    try {
      await refresh();
      setRefreshedAt(clockNow());
    } catch (err) {
      setRefreshError(errorMessage(err));
    } finally {
      setRefreshing(false);
    }
  };

  const openCreate = () => {
    setNameError(null);
    form.resetFields();
    setCreating(true);
  };

  const closeCreate = () => {
    setCreating(false);
    setNameError(null);
  };

  const submit = async () => {
    setNameError(null);
    let values: CreateNamespaceRequest;
    try {
      values = await form.validate();
    } catch {
      // 字段级错误已经由 Form 就地显示，这里不再重复提示
      return;
    }
    setSubmitting(true);
    try {
      const created = await postJson<NamespaceView>(`${API_PREFIX}/namespaces`, {
        name: values.name.trim(),
        selector: values.selector?.trim() || null,
      });
      Message.success(t("namespaces.create.done"));
      setCreating(false);
      form.resetFields();
      refreshNamespaces();
      // 建完直接进去（概览是空间的默认落点），省一次点击
      navigate(`/namespace/${created.id}/overview`);
    } catch (err) {
      if (err instanceof HttpError && err.status === 409) {
        // 重名是「名称这个字段」的问题：标在字段上，别弹一个和输入框无关的 toast
        setNameError(t("namespace.create.exists"));
      } else {
        Message.error(errorMessage(err));
      }
    } finally {
      setSubmitting(false);
    }
  };

  const columns: TableColumnProps<NamespaceView>[] = [
    {
      title: t("namespaces.col.name"),
      dataIndex: "name",
      render: (_: unknown, record: NamespaceView) => (
        <span className="flex items-center gap-2">
          <span className="whitespace-nowrap font-medium text-ink-1">{record.name}</span>
          {record.isDefault ? (
            <Pill tone="brand" dot={false}>
              {t("namespaces.default")}
            </Pill>
          ) : null}
          {record.pushPaused ? <Pill tone="warn">{t("namespaces.pushPaused")}</Pill> : null}
        </span>
      ),
    },
    {
      title: t("namespaces.col.status"),
      dataIndex: "status",
      width: 110,
      render: (status: string | null) => <StatusCell status={status} />,
    },
    {
      title: t("namespaces.col.selector"),
      dataIndex: "selector",
      width: 190,
      render: (selector: string | null) =>
        selector ? (
          <span className="block max-w-60 truncate font-mono text-meta text-ink-2" title={selector}>
            {selector}
          </span>
        ) : (
          <NoneValue />
        ),
    },
    {
      title: t("namespaces.col.version"),
      dataIndex: "version",
      width: 130,
      align: "right",
      render: (version: number) => (
        <span className="font-mono text-meta text-ink-2 tnum">{version}</span>
      ),
    },
    {
      title: t("namespaces.col.actions"),
      width: 200,
      render: (_: unknown, record: NamespaceView) => {
        const deleting = record.status === "deleting";
        // 删除要的是「该空间的管理员」：矩阵里 namespace:delete 只有 admin 有，
        // 而这条判定按空间走，所以系统管理员在别人的空间上也会是 false
        const canDelete = can(permissions, record.id, "namespace", "delete");
        // 改名要的是写权限（矩阵里 namespace:write 只给 admin），与删除同层
        const canRename = can(permissions, record.id, "namespace", "write");
        return (
          <span className="flex items-center gap-1">
            <Button
              type="text"
              size="small"
              disabled={deleting}
              aria-label={`${t("namespace.list.pick")} ${record.name}`}
              onClick={() => navigate(`/namespace/${record.id}/overview`)}
            >
              {deleting ? t("namespaces.deleting") : t("namespaces.enter")}
            </Button>
            {canRename ? (
              <Button
                type="text"
                size="small"
                disabled={deleting}
                onClick={() => setRenamingTarget(record)}
              >
                {t("nsRename.action")}
              </Button>
            ) : null}
            {canDelete ? (
              <Button
                type="text"
                size="small"
                status="danger"
                disabled={record.isDefault || deleting}
                title={record.isDefault ? t("nsDelete.defaultBlocked") : undefined}
                onClick={() => setDeletingTarget(record)}
              >
                {t("nsDelete.action")}
              </Button>
            ) : null}
          </span>
        );
      },
    },
  ];

  /** 空态：不用 Arco Empty 的插画，给一句能照着做的说明 */
  const emptyState = (
    <div className="flex flex-col items-center px-6 py-12 text-center">
      <p className="text-body font-medium text-ink-1">{t("namespace.list.empty.title")}</p>
      <p className="mt-2 max-w-105 text-meta text-ink-2">{t("namespace.list.empty.hint")}</p>
      {canCreate ? (
        <Button className="mt-4" type="primary" icon={<IconPlus />} onClick={openCreate}>
          {t("namespaces.create.title")}
        </Button>
      ) : (
        <p className="mt-3 max-w-105 text-meta text-ink-2">{t("namespace.list.empty.denied")}</p>
      )}
    </div>
  );

  return (
    <PageShell
      title={t("namespaces.title")}
      description={t("namespaces.description")}
      actions={
        <>
          {refreshedAt ? (
            <span className="text-micro text-ink-2 tnum">
              {t("namespace.list.updated")} {refreshedAt}
            </span>
          ) : null}
          <Button
            icon={<IconRefresh />}
            size="small"
            aria-label={t("common.refreshList")}
            loading={refreshing}
            onClick={refreshList}
          />
          <Button
            size="small"
            type="primary"
            icon={<IconPlus />}
            disabled={!canCreate}
            onClick={openCreate}
          >
            {t("common.create")}
          </Button>
        </>
      }
    >
      {error && namespaces === null ? (
        // 只有「一次都没成功过」才整页变错误面板；已经有列表时刷新失败，
        // 走表格上方的提示行（列表不清空），见下面 refreshError 分支。
        // 两种形态结构不同：错误面板左对齐 + 红竖条 + h2 标题；空态是居中、无线条、无标题标签。
        <div className="rounded-panel border border-line bg-panel p-8 shadow-[inset_3px_0_0_var(--tone-danger)]">
          <h2 className="title-section text-ink-1">{t("namespace.list.error.title")}</h2>
          <p className="mt-1 max-w-130 truncate text-meta text-ink-2" title={error}>
            {error}
          </p>
          <Button className="mt-3" size="small" onClick={refreshList} loading={refreshing}>
            {t("common.retry")}
          </Button>
        </div>
      ) : (
        <>
          {/*
            失败提示行放在卡片**之外**、内容区顶部：贴着表格第一行、又与行 hover 同色系，
            会被读成「这行被选中」。竖条用 inset shadow——border-left 会在圆角处露直角，
            绝对定位 + overflow-hidden 会把行尾 ghost 的 focus outline 裁掉。
          */}
          {refreshError ? (
            <div
              role="status"
              className="mb-3 flex h-8 items-center justify-between gap-3 rounded-control bg-subtle px-3 text-meta text-ink-1 shadow-[inset_3px_0_0_var(--tone-danger)]"
            >
              <span className="flex min-w-0 items-center gap-2">
                <IconExclamationCircle className="shrink-0 text-danger" style={{ fontSize: 14 }} />
                <span className="truncate">{t("namespace.list.refreshFailed")}</span>
              </span>
              <Button
                className="ghost-btn"
                type="text"
                size="small"
                onClick={refreshList}
                loading={refreshing}
              >
                {t("common.retry")}
              </Button>
            </div>
          ) : null}
          <div className="overflow-x-auto rounded-panel border border-line bg-panel">
            <Table
              rowKey="id"
              size="small"
              border={false}
              pagination={false}
              data={namespaces ?? []}
              columns={columns}
              noDataElement={loading ? <SkeletonRows /> : emptyState}
            />
          </div>
        </>
      )}

      <Modal
        title={t("namespaces.create.title")}
        visible={creating}
        onCancel={closeCreate}
        onOk={submit}
        okText={t("namespaces.create.submit")}
        cancelText={t("common.cancel")}
        autoFocus={false}
        style={{ width: 520 }}
        afterOpen={() => nameRef.current?.focus()}
        okButtonProps={{ loading: submitting, disabled: submitting }}
        cancelButtonProps={{ disabled: submitting }}
      >
        <Form form={form} layout="vertical">
          <Form.Item
            label={t("namespaces.create.name")}
            field="name"
            extra={t("namespaces.create.name.hint")}
            validateStatus={nameError ? "error" : undefined}
            help={
              nameError ? <span className="text-meta text-danger">{nameError}</span> : undefined
            }
            rules={[
              { required: true, message: t("namespaces.create.name.required") },
              { match: NAME_PATTERN, message: t("namespace.create.name.invalid") },
            ]}
          >
            <Input
              ref={nameRef}
              placeholder="dev"
              autoComplete="off"
              spellCheck={false}
              disabled={submitting}
              allowClear
              onChange={() => setNameError(null)}
            />
          </Form.Item>
          <Form.Item
            label={t("namespaces.create.selector")}
            field="selector"
            extra={t("namespaces.create.selector.hint")}
            rules={[
              {
                validator: (value: string | undefined, callback: (error?: string) => void) => {
                  const text = value?.trim();
                  if (!text) return callback();
                  const ok = text.split(",").every((part) => SELECTOR_PART.test(part.trim()));
                  if (!ok) callback(t("namespace.create.selector.invalid"));
                },
              },
            ]}
          >
            <Input
              placeholder="tag=dev"
              autoComplete="off"
              spellCheck={false}
              disabled={submitting}
              allowClear
            />
          </Form.Item>
        </Form>
      </Modal>

      <RenameNamespaceDialog
        namespace={renamingTarget}
        onClose={() => setRenamingTarget(null)}
        onRenamed={() => {
          setRenamingTarget(null);
          void refresh();
        }}
      />

      <DeleteNamespaceDialog
        namespace={deletingTarget}
        onClose={() => setDeletingTarget(null)}
        onDeleted={() => void refresh()}
      />
    </PageShell>
  );
}
