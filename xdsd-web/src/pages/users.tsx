/**
 * 人员管理：系统级账号清单
 *
 * 这是**全局页**，不挂在任何空间下面：账号本身是系统级对象（`/users`），
 * 空间只决定「他在哪个空间里有什么角色」。所以权限按 `canSystem(permissions, "user", …)`
 * 判，而不是 `can(permissions, nsId, …)`。
 *
 * 三条与后端对齐的行为：
 * - 列表只有 `GET /users` 一个来源，账号没有单独的详情接口；
 * - 路径里的 `{key}` 既可以是 id 也可以是邮箱，这里统一用 id（改邮箱不影响请求）；
 * - 改口令/禁用都会吊销该账号的会话，所以操作成功后必须重新拉列表（`online` 会变）。
 *
 * 没有 read 权限时整页只有一句话：不渲染空表，也不发一次注定 404 的请求。
 * 没有 write 权限时**整个操作列都不渲染**，而不是给一排 disabled 按钮。
 */

import {
  Button,
  Checkbox,
  Dropdown,
  Form,
  Input,
  Menu,
  Message,
  Modal,
  Table,
  type TableColumnProps,
} from "@arco-design/web-react";
import { IconMore, IconPlus, IconRefresh, IconSearch } from "@arco-design/web-react/icon";
import { type ReactNode, useCallback, useEffect, useMemo, useState } from "react";

import type {
  CreateUserRequest,
  NewPasswordRequest,
  SetRolesRequest,
  SetStateRequest,
  UserDetailView,
  UserListResponse,
  UserRolesResponse,
} from "#/bindings";
import PageShell from "@/components/PageShell";
import { type MessageKey, useI18n } from "@/i18n";
import { canSystem } from "@/iam";
import { API_PREFIX } from "@/infra/env";
import { deleteJson, errorMessage, getJson, postJson, putJson } from "@/infra/http";
import { refreshPermissions } from "@/infra/session";
import { useRuntimeStore } from "@/stores/runtime";

/** 与后端 `auth::MIN_PASSWORD_LEN` 对齐；只做提前提示，最终仍以服务端校验为准 */
const MIN_PASSWORD_LEN = 8;

/** 够用就行的邮箱形态校验：真正的判据在服务端 */
const EMAIL_PATTERN = /^[^\s@]+@[^\s@]+\.[^\s@]+$/;

/** 内置系统角色。空间自定义角色不能绑到系统级，所以这里是固定三项 */
const SYSTEM_ROLES = ["admin", "operator", "viewer"] as const;

const ROLE_LABEL: Record<string, MessageKey> = {
  admin: "role.admin",
  operator: "role.operator",
  viewer: "role.viewer",
};

/** 新建账号表单：`nickname` 空串在提交时折成 `null` */
type CreateFormValues = { email: string; password: string; nickname?: string };

/** RFC3339 → 本地时间，精确到分钟 */
function formatStamp(value: string): string {
  const time = new Date(value);
  if (Number.isNaN(time.getTime())) return value;
  return time.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

/** 20px 状态标签：与空间概览同款（圆点承担语义色，文字保持中性） */
function Pill({ tone, children }: { tone: "ok" | "warn" | "idle"; children: ReactNode }) {
  const toneClass = { ok: "bg-ok-soft", warn: "bg-warn-soft", idle: "bg-idle-soft" }[tone];
  const dotClass = { ok: "bg-ok", warn: "bg-warn", idle: "bg-idle" }[tone];
  return (
    <span
      className={`inline-flex h-5 items-center gap-1 whitespace-nowrap rounded-tag px-1.5 text-micro font-medium text-ink-1 ${toneClass}`}
    >
      <span className={`size-1.5 shrink-0 rounded-full ${dotClass}`} aria-hidden />
      {children}
    </span>
  );
}

export default function UsersPage() {
  const { t } = useI18n();
  const permissions = useRuntimeStore((state) => state.permissions);
  const canRead = canSystem(permissions, "user", "read");
  const canWrite = canSystem(permissions, "user", "write");

  const [users, setUsers] = useState<UserDetailView[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [keyword, setKeyword] = useState("");
  /** 正在切换状态的那一行：只锁这一行的按钮，不锁整张表 */
  const [busyId, setBusyId] = useState<string | null>(null);

  // === 新建 ===
  const [creating, setCreating] = useState(false);
  const [createSubmitting, setCreateSubmitting] = useState(false);
  const [createForm] = Form.useForm<CreateFormValues>();

  // === 重置口令 ===
  const [resetTarget, setResetTarget] = useState<UserDetailView | null>(null);
  const [resetSubmitting, setResetSubmitting] = useState(false);
  const [resetForm] = Form.useForm<{ password: string }>();

  // === 系统角色 ===
  const [roleTarget, setRoleTarget] = useState<UserDetailView | null>(null);
  const [roleSelection, setRoleSelection] = useState<string[]>([]);
  const [roleSubmitting, setRoleSubmitting] = useState(false);

  const load = useCallback(async () => {
    if (!canRead) return;
    setError(null);
    try {
      const payload = await getJson<UserListResponse>(`${API_PREFIX}/users`);
      setUsers(payload.users);
    } catch (err) {
      setError(errorMessage(err));
    }
  }, [canRead]);

  useEffect(() => {
    void load();
  }, [load]);

  const openCreate = () => {
    createForm.resetFields();
    setCreating(true);
  };

  const submitCreate = async () => {
    let values: CreateFormValues;
    try {
      values = await createForm.validate();
    } catch {
      // 字段级错误已由 Form 就地显示
      return;
    }
    setCreateSubmitting(true);
    try {
      await postJson<UserDetailView>(`${API_PREFIX}/users`, {
        email: values.email.trim(),
        nickname: values.nickname?.trim() || null,
        password: values.password,
      } satisfies CreateUserRequest);
      setCreating(false);
      createForm.resetFields();
      Message.success(t("users.create.done"));
      void load();
    } catch (err) {
      // 409（邮箱/昵称重复）的 message 已经是谁都能看懂的一句话，直接用它
      Message.error(errorMessage(err));
    } finally {
      setCreateSubmitting(false);
    }
  };

  const openReset = (user: UserDetailView) => {
    resetForm.resetFields();
    setResetTarget(user);
  };

  const closeReset = () => {
    setResetTarget(null);
    resetForm.resetFields();
  };

  const submitReset = async () => {
    if (!resetTarget) return;
    let values: { password: string };
    try {
      values = await resetForm.validate();
    } catch {
      return;
    }
    setResetSubmitting(true);
    try {
      await postJson<null>(`${API_PREFIX}/users/${encodeURIComponent(resetTarget.id)}/password`, {
        password: values.password,
      } satisfies NewPasswordRequest);
      Message.success(t("users.reset.done"));
      closeReset();
      // 口令改了 = 他的会话全被吊销，`online` 该归零
      void load();
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setResetSubmitting(false);
    }
  };

  /** 启停：禁用走后端会顺手把该账号踢下线 */
  const changeState = async (user: UserDetailView, disabled: boolean) => {
    setBusyId(user.id);
    try {
      await postJson<null>(`${API_PREFIX}/users/${encodeURIComponent(user.id)}/state`, {
        disabled,
      } satisfies SetStateRequest);
      Message.success(disabled ? t("users.disable.done") : t("users.enable.done"));
      void load();
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setBusyId(null);
    }
  };

  const openRoles = (user: UserDetailView) => {
    setRoleTarget(user);
    setRoleSelection([...user.systemRoles]);
  };

  /**
   * 提交系统角色：**整体替换**。
   *
   * 后端收的是最终集合而不是「加一个 / 减一个」——系统角色是「这个人是不是管理员」
   * 的集合，勾选框提交的就是终态。空集合等于收回全部权限（他会立刻进不来）。
   */
  const submitRoles = async () => {
    if (!roleTarget) return;
    setRoleSubmitting(true);
    try {
      const payload = await putJson<UserRolesResponse>(
        `${API_PREFIX}/users/${roleTarget.id}/roles`,
        { roles: roleSelection } satisfies SetRolesRequest,
      );
      // 就地更新那一行：重新拉全表没必要，而且会让在线状态闪一下
      setUsers(
        (current) =>
          current?.map((item) =>
            item.id === payload.userId ? { ...item, systemRoles: payload.systemRoles } : item,
          ) ?? null,
      );
      setRoleTarget(null);
      Message.success(t("users.roles.done"));
      // 改的可能就是自己：权限集变了，顶栏/菜单要跟着变
      void refreshPermissions();
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setRoleSubmitting(false);
    }
  };

  /**
   * 重置某个人的两步验证：设备与恢复码一起作废，全部会话立刻失效。
   *
   * 必须有这个入口——手机丢了、恢复码也用光了的话，本人自己走不出来，
   * 只能由管理员在这里把第二因子清掉，让他下次登录重新绑定。
   */
  const resetTotp = (user: UserDetailView) => {
    Modal.confirm({
      title: t("users.totp.title"),
      content: (
        <div className="flex flex-col gap-1">
          <span>{t("users.totp.confirm", { email: user.email })}</span>
          <span className="text-meta text-ink-3">{t("users.totp.hint")}</span>
        </div>
      ),
      okText: t("users.totp.reset"),
      cancelText: t("common.cancel"),
      okButtonProps: { status: "danger" },
      onOk: async () => {
        setBusyId(user.id);
        try {
          await deleteJson<null>(`${API_PREFIX}/users/${encodeURIComponent(user.id)}/totp`);
          Message.success(t("users.totp.done"));
          void load();
        } catch (err) {
          Message.error(errorMessage(err));
        } finally {
          setBusyId(null);
        }
      },
    });
  };

  /** 解除登录锁定：把失败计数清零，让人立刻能再登（不清的话得等几分钟） */
  const unlock = async (user: UserDetailView) => {
    setBusyId(user.id);
    try {
      await postJson<null>(`${API_PREFIX}/users/${encodeURIComponent(user.id)}/unlock`, {});
      Message.success(t("users.unlock.done"));
      void load();
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setBusyId(null);
    }
  };

  const toggleState = (user: UserDetailView) => {
    if (!user.disabled) {
      Modal.confirm({
        title: t("users.disable.title"),
        content: (
          <div className="flex flex-col gap-1">
            <span>{t("users.disable.confirm", { email: user.email })}</span>
            <span className="text-meta text-ink-3">{t("users.disable.hint")}</span>
          </div>
        ),
        okText: t("users.disable"),
        cancelText: t("common.cancel"),
        okButtonProps: { status: "danger" },
        onOk: () => changeState(user, true),
      });
      return;
    }
    // 启用是可逆的好事，不必再挡一层确认
    void changeState(user, false);
  };

  const remove = (user: UserDetailView) => {
    Modal.confirm({
      title: t("users.delete.title"),
      content: (
        <div className="flex flex-col gap-1">
          <span>{t("users.delete.confirm", { email: user.email })}</span>
          <span className="text-meta text-ink-3">{t("users.delete.hint")}</span>
        </div>
      ),
      okText: t("users.delete"),
      cancelText: t("common.cancel"),
      okButtonProps: { status: "danger" },
      onOk: async () => {
        try {
          await deleteJson<null>(`${API_PREFIX}/users/${encodeURIComponent(user.id)}`);
          Message.success(t("users.delete.done"));
          void load();
        } catch (err) {
          Message.error(errorMessage(err));
        }
      },
    });
  };

  const filtered = useMemo(() => {
    if (!users) return null;
    const needle = keyword.trim().toLowerCase();
    if (!needle) return users;
    return users.filter(
      (user) =>
        user.email.toLowerCase().includes(needle) ||
        (user.nickname ?? "").toLowerCase().includes(needle),
    );
  }, [users, keyword]);

  const columns: TableColumnProps<UserDetailView>[] = [
    {
      title: t("users.col.email"),
      width: 280,
      render: (_: unknown, record: UserDetailView) => (
        <span className="flex min-w-0 flex-col gap-0.5">
          <span className="font-medium break-all text-ink-1">{record.email}</span>
          {/* 昵称与创建时间并到副行：单独两列会把表格撑出横向滚动 */}
          <span className="flex flex-wrap items-center gap-x-2 text-micro text-ink-3">
            {record.nickname ? <span>{record.nickname}</span> : null}
            <span className="tnum" title={formatStamp(record.createdAt)}>
              {formatStamp(record.createdAt)}
            </span>
          </span>
        </span>
      ),
    },
    {
      title: t("users.col.roles"),
      width: 150,
      render: (_: unknown, record: UserDetailView) =>
        record.systemRoles.length === 0 ? (
          // 没有系统角色 = 登录后什么都看不到，这是最常见的「为什么他打不开」的原因，
          // 所以给一句能直接照着做的说明，而不是空白
          <span className="text-meta text-ink-3" title={t("users.roles.noneHint")}>
            {t("users.roles.none")}
          </span>
        ) : (
          <span className="flex flex-wrap items-center gap-1">
            {record.systemRoles.map((role) => {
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
      title: t("users.col.status"),
      width: 150,
      render: (_: unknown, record: UserDetailView) => (
        <span className="flex flex-wrap items-center gap-1">
          {record.disabled ? (
            <Pill tone="warn">{t("users.status.disabled")}</Pill>
          ) : (
            <Pill tone="ok">{t("users.status.enabled")}</Pill>
          )}
          {record.online ? <Pill tone="ok">{t("users.online")}</Pill> : null}
          {record.locked ? <Pill tone="warn">{t("users.locked")}</Pill> : null}
        </span>
      ),
    },
  ];

  // 没有写权限就不出现操作列：不是「渲染成 disabled 然后等 404」
  if (canWrite) {
    columns.push({
      title: t("users.col.actions"),
      width: 200,
      render: (_: unknown, record: UserDetailView) => {
        const busy = busyId === record.id;
        return (
          <div className="flex items-center gap-1">
            <Button type="text" size="small" disabled={busy} onClick={() => openRoles(record)}>
              {t("users.roles.change")}
            </Button>
            <Button type="text" size="small" disabled={busy} onClick={() => openReset(record)}>
              {t("users.reset")}
            </Button>
            <Button
              type="text"
              size="small"
              status={record.disabled ? undefined : "danger"}
              disabled={busy}
              onClick={() => toggleState(record)}
            >
              {record.disabled ? t("users.enable") : t("users.disable")}
            </Button>
            <Button
              type="text"
              size="small"
              status="danger"
              disabled={busy}
              onClick={() => remove(record)}
            >
              {t("users.delete")}
            </Button>
            {/* 低频的两个动作收进「更多」：一行摆六个按钮，误点的代价太大 */}
            <Dropdown
              trigger="click"
              position="br"
              droplist={
                <Menu
                  onClickMenuItem={(key) => {
                    if (key === "totp") resetTotp(record);
                    else if (key === "unlock") void unlock(record);
                  }}
                >
                  <Menu.Item key="totp">{t("users.totp.reset")}</Menu.Item>
                  <Menu.Item key="unlock" disabled={!record.locked}>
                    {t("users.unlock")}
                  </Menu.Item>
                </Menu>
              }
            >
              <Button
                type="text"
                size="small"
                disabled={busy}
                icon={<IconMore />}
                aria-label={t("users.more")}
              />
            </Dropdown>
          </div>
        );
      },
    });
  }

  if (!canRead) {
    return (
      <PageShell title={t("users.title")} description={t("users.description")}>
        <div className="rounded-panel border border-line bg-panel p-8 shadow-panel">
          <p className="text-meta text-ink-2">{t("users.noPermission")}</p>
        </div>
      </PageShell>
    );
  }

  const emptyState = (
    <div className="px-5 py-10 text-center">
      <p className="text-meta text-ink-2">
        {users === null
          ? t("common.loading")
          : keyword.trim()
            ? t("users.emptyFiltered")
            : t("users.empty")}
      </p>
      {users !== null && !keyword.trim() ? (
        <p className="mt-1 text-micro text-ink-3">{t("users.emptyHint")}</p>
      ) : null}
    </div>
  );

  return (
    <PageShell
      title={t("users.title")}
      description={t("users.description")}
      actions={
        <>
          <Button
            icon={<IconRefresh />}
            size="small"
            aria-label={t("common.refresh")}
            onClick={() => void load()}
          />
          {canWrite ? (
            <Button size="small" type="primary" icon={<IconPlus />} onClick={openCreate}>
              {t("users.create")}
            </Button>
          ) : null}
        </>
      }
    >
      <div className="rounded-panel border border-line bg-panel shadow-panel">
        <div className="flex items-center justify-between gap-3 border-b border-line-faint px-5 py-3">
          <Input
            allowClear
            size="small"
            style={{ width: 280 }}
            prefix={<IconSearch />}
            placeholder={t("users.search")}
            value={keyword}
            onChange={setKeyword}
          />
          <span className="text-micro text-ink-3">
            {filtered ? t("users.count", { count: filtered.length }) : ""}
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

        <Table
          rowKey="id"
          size="small"
          border={false}
          pagination={false}
          data={filtered ?? []}
          columns={columns}
          noDataElement={emptyState}
        />
      </div>

      {/* 新建账号：口令在这里一次写完，明文不落任何地方 */}
      <Modal
        title={t("users.create.title")}
        visible={creating}
        onCancel={() => setCreating(false)}
        onOk={submitCreate}
        okText={t("users.create.submit")}
        cancelText={t("common.cancel")}
        style={{ width: 480 }}
        maskClosable={false}
        okButtonProps={{ loading: createSubmitting, disabled: createSubmitting }}
        cancelButtonProps={{ disabled: createSubmitting }}
      >
        <Form form={createForm} layout="vertical">
          <Form.Item
            label={t("users.create.email")}
            field="email"
            rules={[
              { required: true, message: t("users.create.email.required") },
              { match: EMAIL_PATTERN, message: t("users.create.email.invalid") },
            ]}
          >
            <Input
              placeholder="ops@example.com"
              autoComplete="off"
              spellCheck={false}
              disabled={createSubmitting}
            />
          </Form.Item>
          <Form.Item
            label={t("users.create.password")}
            field="password"
            extra={t("users.create.password.hint", { min: MIN_PASSWORD_LEN })}
            rules={[
              { required: true, message: t("users.password.required") },
              {
                minLength: MIN_PASSWORD_LEN,
                message: t("users.password.tooShort", { min: MIN_PASSWORD_LEN }),
              },
            ]}
          >
            <Input.Password
              autoComplete="new-password"
              disabled={createSubmitting}
              placeholder={t("users.create.password.placeholder", { min: MIN_PASSWORD_LEN })}
            />
          </Form.Item>
          <Form.Item label={t("users.create.nickname")} field="nickname">
            <Input
              placeholder={t("users.create.nickname.placeholder")}
              autoComplete="off"
              spellCheck={false}
              disabled={createSubmitting}
            />
          </Form.Item>
        </Form>
      </Modal>

      {/* 重置口令：保存即吊销该账号全部会话 */}
      <Modal
        title={t("users.reset.title")}
        visible={resetTarget !== null}
        onCancel={closeReset}
        onOk={submitReset}
        okText={t("users.reset.submit")}
        cancelText={t("common.cancel")}
        style={{ width: 480 }}
        maskClosable={false}
        okButtonProps={{ loading: resetSubmitting, disabled: resetSubmitting }}
        cancelButtonProps={{ disabled: resetSubmitting }}
      >
        <div className="flex flex-col gap-3">
          <p className="text-meta text-ink-2">
            {t("users.reset.hint", { email: resetTarget?.email ?? "" })}
          </p>
          <Form form={resetForm} layout="vertical">
            <Form.Item
              label={t("users.reset.password")}
              field="password"
              rules={[
                { required: true, message: t("users.password.required") },
                {
                  minLength: MIN_PASSWORD_LEN,
                  message: t("users.password.tooShort", { min: MIN_PASSWORD_LEN }),
                },
              ]}
            >
              <Input.Password
                autoComplete="new-password"
                disabled={resetSubmitting}
                placeholder={t("users.create.password.placeholder", { min: MIN_PASSWORD_LEN })}
              />
            </Form.Item>
          </Form>
        </div>
      </Modal>

      {/* 系统角色：勾选框提交的是最终集合，不是「加一个」 */}
      <Modal
        title={t("users.roles.title", { email: roleTarget?.email ?? "" })}
        visible={roleTarget !== null}
        onCancel={() => setRoleTarget(null)}
        onOk={submitRoles}
        okText={t("users.roles.submit")}
        cancelText={t("common.cancel")}
        style={{ width: 460 }}
        maskClosable={false}
        okButtonProps={{ loading: roleSubmitting, disabled: roleSubmitting }}
        cancelButtonProps={{ disabled: roleSubmitting }}
      >
        <div className="flex flex-col gap-3">
          <p className="text-meta text-ink-2">{t("users.roles.hint")}</p>
          <Checkbox.Group
            value={roleSelection}
            onChange={(value) => setRoleSelection(value as string[])}
          >
            <div className="flex flex-col gap-2">
              {SYSTEM_ROLES.map((role) => {
                const label = ROLE_LABEL[role];
                return (
                  <Checkbox key={role} value={role}>
                    <span className="flex flex-col">
                      <span className="text-meta text-ink-1">{label ? t(label) : role}</span>
                      <span className="text-micro text-ink-3">{t(`users.roles.desc.${role}`)}</span>
                    </span>
                  </Checkbox>
                );
              })}
            </div>
          </Checkbox.Group>
          {roleSelection.length === 0 ? (
            <p className="text-meta text-danger">{t("users.roles.emptyWarn")}</p>
          ) : null}
        </div>
      </Modal>
    </PageShell>
  );
}
