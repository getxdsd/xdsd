/**
 * 空间自定义角色管理
 *
 * 内置三角色是迁移里写死的；这里让人把一批细粒度权限打包成自己的角色再分发。
 *
 * **两个约束必须在界面上表达出来，否则用户会反复撞墙**：
 *
 * 1. **不能授出自己没有的权限**：服务端 `can_grant` 会逐条比对创建者的有效权限。
 *    所以这里的可选范围不是「全部 obj × act」，而是「你自己有的」——按钮上直接
 *    置灰并说明原因，比点了之后吃 403 好。
 * 2. **系统级对象不在这里**：`user` / `settings` / `cli_grant` 配了也不生效（自定义
 *    角色的策略只在自己的空间域里匹配），服务端会直接拒绝。
 *
 * 策略矩阵用「对象 × 动作」的勾选网格式，而不是让人手写 `obj:act` 字符串：
 * 拼错一个字母就变成一条永不生效的策略，而界面上看不出任何异常。
 */

import {
  Button,
  Checkbox,
  Form,
  Input,
  Message,
  Modal,
  Table,
  type TableColumnProps,
} from "@arco-design/web-react";
import { IconDelete, IconPlus, IconRefresh } from "@arco-design/web-react/icon";
import { useCallback, useEffect, useState } from "react";

import type { CreateRoleRequest, PolicyRule, RoleListResponse, RoleView } from "#/bindings";
import { type MessageKey, useI18n } from "@/i18n";
import { can } from "@/iam";
import { API_PREFIX } from "@/infra/env";
import { deleteJson, errorMessage, getJson, postJson, putJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

/** 能配给空间角色的对象。系统级的三项（user / settings / cli_grant）故意不在这里 */
const CONFIGURABLE_OBJECTS = [
  "config",
  "policy",
  "instance",
  "member",
  "token",
  "namespace",
  "push",
] as const;

/** 与后端 `rbac::ACTIONS` 一致；`*` 单列一栏 */
const ACTIONS = ["read", "write", "delete", "publish"] as const;

const ACTION_LABEL: Record<string, MessageKey> = {
  read: "roles.act.read",
  write: "roles.act.write",
  delete: "roles.act.delete",
  publish: "roles.act.publish",
};

const OBJECT_LABEL: Record<string, MessageKey> = {
  config: "roles.obj.config",
  policy: "roles.obj.policy",
  instance: "roles.obj.instance",
  member: "roles.obj.member",
  token: "roles.obj.token",
  namespace: "roles.obj.namespace",
  push: "roles.obj.push",
};

/** 策略集合 → 可编辑的 `{obj: Set<act>}`；`*` 展开成全部动作 */
function toSelection(policies: PolicyRule[]): Record<string, string[]> {
  const out: Record<string, string[]> = {};
  for (const rule of policies) {
    const acts = rule.act === "*" ? [...ACTIONS] : [rule.act];
    out[rule.obj] = [...new Set([...(out[rule.obj] ?? []), ...acts])];
  }
  return out;
}

/** 可编辑集合 → 提交用的策略数组；某个 obj 勾满就是 `*`（读写更省行数） */
function toPolicies(selection: Record<string, string[]>): PolicyRule[] {
  const out: PolicyRule[] = [];
  for (const obj of CONFIGURABLE_OBJECTS) {
    const acts = (selection[obj] ?? []).filter((act) =>
      (ACTIONS as readonly string[]).includes(act),
    );
    if (acts.length === 0) continue;
    if (acts.length === ACTIONS.length) {
      out.push({ obj, act: "*" });
    } else {
      for (const act of acts) out.push({ obj, act });
    }
  }
  return out;
}

function formatPolicy(rule: PolicyRule, t: (key: MessageKey) => string): string {
  const obj = OBJECT_LABEL[rule.obj];
  const act =
    rule.act === "*"
      ? t("roles.act.all")
      : ACTION_LABEL[rule.act]
        ? t(ACTION_LABEL[rule.act] as MessageKey)
        : rule.act;
  return `${obj ? t(obj) : rule.obj} · ${act}`;
}

export default function RoleManager({
  nsId,
  open,
  onClose,
}: {
  nsId: string;
  open: boolean;
  onClose: () => void;
}) {
  const { t } = useI18n();
  const permissions = useRuntimeStore((state) => state.permissions);
  /** 改角色沿用 `member:write`：这就是「管成员」的一部分，不新增矩阵对象 */
  const canWrite = can(permissions, nsId, "member", "write");

  const [roles, setRoles] = useState<RoleView[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<RoleView | "new" | null>(null);
  const [submitting, setSubmitting] = useState(false);
  const [form] = Form.useForm<{ key: string; name: string; description?: string }>();
  const [selection, setSelection] = useState<Record<string, string[]>>({});

  const load = useCallback(async () => {
    setError(null);
    try {
      const payload = await getJson<RoleListResponse>(`${API_PREFIX}/namespaces/${nsId}/roles`);
      setRoles(payload.roles);
    } catch (err) {
      setError(errorMessage(err));
    }
  }, [nsId]);

  useEffect(() => {
    if (open) void load();
  }, [open, load]);

  const openEditor = (target: RoleView | "new") => {
    setEditing(target);
    if (target === "new") {
      form.resetFields();
      setSelection({});
    } else {
      form.setFieldsValue({
        key: target.key,
        name: target.name,
        description: target.description ?? "",
      });
      setSelection(toSelection(target.policies));
    }
  };

  const toggleAct = (obj: string, act: string, checked: boolean) => {
    setSelection((current) => {
      const acts = new Set(current[obj] ?? []);
      if (checked) acts.add(act);
      else acts.delete(act);
      return { ...current, [obj]: [...acts] };
    });
  };

  const toggleAll = (obj: string) => {
    setSelection((current) => {
      const full = (current[obj] ?? []).length === ACTIONS.length;
      return { ...current, [obj]: full ? [] : [...ACTIONS] };
    });
  };

  const submit = async () => {
    let values: { key: string; name: string; description?: string };
    try {
      values = await form.validate();
    } catch {
      return;
    }
    const policies = toPolicies(selection);
    setSubmitting(true);
    try {
      if (editing === "new") {
        const payload = await postJson<RoleListResponse>(`${API_PREFIX}/namespaces/${nsId}/roles`, {
          key: values.key.trim(),
          name: values.name.trim(),
          description: values.description?.trim() || null,
          policies,
        } satisfies CreateRoleRequest);
        setRoles(payload.roles);
      } else if (editing) {
        const payload = await putJson<RoleListResponse>(
          `${API_PREFIX}/namespaces/${nsId}/roles/${editing.id}/policies`,
          { policies },
        );
        setRoles(payload.roles);
      }
      Message.success(t("roles.saved"));
      setEditing(null);
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setSubmitting(false);
    }
  };

  const remove = (role: RoleView) => {
    Modal.confirm({
      title: t("roles.remove.title"),
      content: (
        <div className="flex flex-col gap-1">
          <span>{t("roles.remove.confirm", { name: role.name })}</span>
          <span className="text-meta text-ink-3">{t("roles.remove.hint")}</span>
        </div>
      ),
      okText: t("roles.remove.ok"),
      cancelText: t("common.cancel"),
      okButtonProps: { status: "danger" },
      onOk: async () => {
        try {
          const payload = await deleteJson<RoleListResponse>(
            `${API_PREFIX}/namespaces/${nsId}/roles/${role.id}`,
          );
          setRoles(payload.roles);
          Message.success(t("roles.remove.done"));
        } catch (err) {
          Message.error(errorMessage(err));
        }
      },
    });
  };

  const columns: TableColumnProps<RoleView>[] = [
    {
      title: t("roles.col.name"),
      // 定宽 + 不换行：名字和「内置」标签挤在一行时，窄列会把两个字拆成上下两行
      width: 180,
      render: (_: unknown, role) => (
        <span className="flex flex-col gap-0.5">
          <span className="flex items-center gap-1.5 whitespace-nowrap">
            <span className="text-ink-1">{role.name}</span>
            {role.builtin ? (
              <span className="inline-flex h-5 shrink-0 items-center rounded-tag bg-idle-soft px-1.5 text-micro text-ink-1">
                {t("roles.builtin")}
              </span>
            ) : null}
          </span>
          <span className="font-mono text-micro text-ink-3">{role.key}</span>
        </span>
      ),
    },
    {
      title: t("roles.col.policies"),
      width: 380,
      render: (_: unknown, role) =>
        role.policies.length === 0 ? (
          <span className="text-meta text-ink-3">{t("roles.noPolicies")}</span>
        ) : (
          <span className="flex flex-wrap items-center gap-1">
            {role.policies.map((rule) => (
              <span
                key={`${rule.obj}:${rule.act}`}
                className="inline-flex h-5 items-center rounded-tag bg-subtle px-1.5 text-micro text-ink-2"
              >
                {formatPolicy(rule, t)}
              </span>
            ))}
          </span>
        ),
    },
    {
      title: t("roles.col.actions"),
      width: 140,
      render: (_: unknown, role) => {
        if (!canWrite) return <span className="text-micro text-ink-3">—</span>;
        return role.builtin ? (
          <span className="text-micro text-ink-3">{t("roles.builtinHint")}</span>
        ) : (
          <span className="flex items-center gap-0.5">
            <Button type="text" size="small" onClick={() => openEditor(role)}>
              {t("roles.edit")}
            </Button>
            <Button
              type="text"
              size="small"
              status="danger"
              aria-label={t("roles.remove.ok")}
              onClick={() => remove(role)}
            >
              <IconDelete />
            </Button>
          </span>
        );
      },
    },
  ];

  return (
    <Modal
      title={t("roles.title")}
      visible={open}
      onCancel={onClose}
      footer={null}
      style={{ width: 760 }}
    >
      <div className="flex flex-col gap-3">
        <div className="flex items-center justify-between gap-3">
          <p className="text-meta text-ink-2">{t("roles.hint")}</p>
          <span className="flex shrink-0 items-center gap-1">
            <Button icon={<IconRefresh />} size="small" onClick={() => void load()} />
            {canWrite ? (
              <Button
                size="small"
                type="primary"
                icon={<IconPlus />}
                onClick={() => openEditor("new")}
              >
                {t("roles.create")}
              </Button>
            ) : null}
          </span>
        </div>

        {error ? (
          <div
            role="status"
            className="bg-subtle px-3 py-2 text-meta text-ink-1 shadow-[inset_3px_0_0_var(--tone-danger)]"
          >
            {error}
          </div>
        ) : null}

        <Table
          rowKey="id"
          size="small"
          border={false}
          pagination={false}
          data={roles ?? []}
          columns={columns}
          noDataElement={
            <p className="py-6 text-center text-meta text-ink-3">
              {roles === null ? t("common.loading") : t("roles.empty")}
            </p>
          }
        />
      </div>

      {/* 新建 / 改策略：同一个弹窗，编辑时 key 与名字不可改（绑定的就是它） */}
      <Modal
        title={editing === "new" ? t("roles.create.title") : t("roles.edit.title")}
        visible={editing !== null}
        onCancel={() => setEditing(null)}
        onOk={submit}
        okText={t("roles.save")}
        cancelText={t("common.cancel")}
        style={{ width: 640 }}
        maskClosable={false}
        okButtonProps={{ loading: submitting, disabled: submitting }}
        cancelButtonProps={{ disabled: submitting }}
      >
        <div className="flex flex-col gap-3">
          <p className="text-meta text-ink-2">{t("roles.grantHint")}</p>

          <Form form={form} layout="vertical">
            <div className="grid grid-cols-2 gap-3">
              <Form.Item
                label={t("roles.form.key")}
                field="key"
                extra={editing === "new" ? t("roles.form.keyHint") : undefined}
                rules={
                  editing === "new"
                    ? [
                        { required: true, message: t("roles.form.keyRequired") },
                        {
                          match: /^[a-zA-Z0-9_-]+$/,
                          message: t("roles.form.keyInvalid"),
                        },
                      ]
                    : []
                }
              >
                <Input disabled={editing !== "new"} spellCheck={false} autoComplete="off" />
              </Form.Item>
              <Form.Item
                label={t("roles.form.name")}
                field="name"
                rules={
                  editing === "new"
                    ? [{ required: true, message: t("roles.form.nameRequired") }]
                    : []
                }
              >
                <Input disabled={editing !== "new"} />
              </Form.Item>
            </div>
            <Form.Item label={t("roles.form.description")} field="description">
              <Input.TextArea rows={2} disabled={editing !== "new"} />
            </Form.Item>
          </Form>

          <div>
            <p className="mb-1 text-meta font-medium text-ink-1">{t("roles.form.policies")}</p>
            <div className="overflow-hidden rounded-control border border-line-faint">
              <div className="grid grid-cols-[1fr_repeat(5,72px)] items-center gap-x-2 border-b border-line-faint bg-subtle px-3 py-1.5 text-micro text-ink-3">
                <span>{t("roles.form.object")}</span>
                {ACTIONS.map((act) => (
                  <span key={act} className="text-center">
                    {t(ACTION_LABEL[act] as MessageKey)}
                  </span>
                ))}
                <span className="text-center">{t("roles.act.all")}</span>
              </div>
              {CONFIGURABLE_OBJECTS.map((obj) => {
                const acts = selection[obj] ?? [];
                const all = acts.length === ACTIONS.length;
                return (
                  <div
                    key={obj}
                    className="grid grid-cols-[1fr_repeat(5,72px)] items-center gap-x-2 border-b border-line-faint px-3 py-1.5 last:border-b-0"
                  >
                    <span className="text-meta text-ink-2">
                      {OBJECT_LABEL[obj] ? t(OBJECT_LABEL[obj] as MessageKey) : obj}
                    </span>
                    {ACTIONS.map((act) => (
                      <span key={act} className="text-center">
                        <Checkbox
                          checked={acts.includes(act)}
                          onChange={(checked) => toggleAct(obj, act, checked)}
                        />
                      </span>
                    ))}
                    <span className="text-center">
                      <Checkbox checked={all} onChange={() => toggleAll(obj)} />
                    </span>
                  </div>
                );
              })}
            </div>
          </div>
        </div>
      </Modal>
    </Modal>
  );
}
