/**
 * CLI 通道授权：给「机器」发凭据
 *
 * CLI 不是某个人，所以它的凭据没有账号、默认长期有效，退役只能靠**吊销**。两种来源：
 *
 * - `autoCreated = true`：ctl 托管，每次启动自己轮换。吊销它没用——下次启动会重建，
 *   这里要如实说明，否则管理员会以为「吊销了就好了」。
 * - `autoCreated = false`：人工建给某台远程机器，各自独立吊销。
 *
 * 明文只在创建响应里出现一次（库里只有 sha256），所以成功态必须停在弹窗里把明文
 * 亮出来，关掉就再也拿不到——只能吊销重签。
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
import { IconCopy, IconPlus, IconRefresh } from "@arco-design/web-react/icon";
import { useCallback, useEffect, useState } from "react";

import type {
  CliGrantList,
  CliGrantView,
  CreateCliGrantRequest,
  CreateCliGrantResponse,
} from "#/bindings";
import { useI18n } from "@/i18n";
import { canSystem } from "@/iam";
import { API_PREFIX } from "@/infra/env";
import { deleteJson, errorMessage, getJson, postJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

function formatStamp(value: string | null): string | null {
  if (!value) return null;
  const time = new Date(value);
  if (Number.isNaN(time.getTime())) return value;
  return time.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

export default function CliGrantsSection() {
  const { t } = useI18n();
  const permissions = useRuntimeStore((state) => state.permissions);
  const canRead = canSystem(permissions, "cli_grant", "read");
  const canWrite = canSystem(permissions, "cli_grant", "write");

  const [grants, setGrants] = useState<CliGrantView[] | null>(null);
  const [acknowledged, setAcknowledged] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const [creating, setCreating] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [created, setCreated] = useState<CreateCliGrantResponse | null>(null);
  const [form] = Form.useForm<{ cidrs: string }>();

  const load = useCallback(async () => {
    if (!canRead) return;
    setError(null);
    try {
      const payload = await getJson<CliGrantList>(`${API_PREFIX}/auth/cli`);
      setGrants(payload.grants);
      setAcknowledged(payload.acknowledged);
    } catch (err) {
      setError(errorMessage(err));
    }
  }, [canRead]);

  useEffect(() => {
    void load();
  }, [load]);

  /** 确认「CLI 授权已开启」这条提示：签新凭据时后端会清掉它，届时会重新出现 */
  const acknowledge = async () => {
    try {
      await postJson<null>(`${API_PREFIX}/auth/cli/ack`, {});
      setAcknowledged(true);
    } catch (err) {
      Message.error(errorMessage(err));
    }
  };

  const openCreate = () => {
    form.resetFields();
    setCreated(null);
    setCreating(true);
  };

  const closeCreate = () => {
    // 关掉就丢掉明文：它不会再出现第二次，界面上不能留一份残留
    setCreating(false);
    setCreated(null);
  };

  const submit = async () => {
    let values: { cidrs: string };
    try {
      values = await form.validate();
    } catch {
      return;
    }
    // 逗号分隔的多行也接受：粘贴一份网段清单是常见操作
    const cidrs = (values.cidrs ?? "")
      .split(/[\s,]+/)
      .map((part) => part.trim())
      .filter(Boolean);
    setSubmitting(true);
    try {
      const response = await postJson<CreateCliGrantResponse>(`${API_PREFIX}/auth/cli`, {
        allowedCidrs: cidrs.length > 0 ? cidrs : null,
      } satisfies CreateCliGrantRequest);
      setCreated(response);
      void load();
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setSubmitting(false);
    }
  };

  const copyToken = async () => {
    if (!created) return;
    try {
      await navigator.clipboard.writeText(created.token);
      Message.success(t("cliGrants.created.copied"));
    } catch {
      // 非安全上下文拿不到剪贴板：让用户自己选中复制
      Message.warning(t("cliGrants.created.copyManual"));
    }
  };

  const revoke = (grant: CliGrantView) => {
    Modal.confirm({
      title: t("cliGrants.revoke.title"),
      content: (
        <div className="flex flex-col gap-1">
          <span>{t("cliGrants.revoke.confirm", { id: grant.id.slice(0, 8) })}</span>
          <span className="text-meta text-ink-3">
            {grant.autoCreated ? t("cliGrants.revoke.autoHint") : t("cliGrants.revoke.hint")}
          </span>
        </div>
      ),
      okText: t("cliGrants.revoke.ok"),
      cancelText: t("common.cancel"),
      okButtonProps: { status: "danger" },
      onOk: async () => {
        try {
          await deleteJson<null>(`${API_PREFIX}/auth/cli/${grant.id}`);
          Message.success(t("cliGrants.revoke.done"));
          void load();
        } catch (err) {
          Message.error(errorMessage(err));
        }
      },
    });
  };

  const columns: TableColumnProps<CliGrantView>[] = [
    {
      title: t("cliGrants.col.id"),
      dataIndex: "id",
      width: 120,
      render: (id: string) => (
        <span className="font-mono text-micro text-ink-2" title={id}>
          {id.slice(0, 8)}
        </span>
      ),
    },
    {
      title: t("cliGrants.col.origin"),
      dataIndex: "autoCreated",
      width: 130,
      render: (autoCreated: boolean) =>
        autoCreated ? (
          <span className="inline-flex h-5 items-center rounded-tag bg-idle-soft px-1.5 text-micro font-medium text-ink-1">
            {t("cliGrants.origin.auto")}
          </span>
        ) : (
          <span className="inline-flex h-5 items-center rounded-tag bg-brand-soft px-1.5 text-micro font-medium text-brand-ink">
            {t("cliGrants.origin.manual")}
          </span>
        ),
    },
    {
      title: t("cliGrants.col.cidrs"),
      dataIndex: "allowedCidrs",
      render: (cidrs: string[]) =>
        cidrs.length === 0 ? (
          <span className="text-meta text-ink-3">{t("cliGrants.cidrs.any")}</span>
        ) : (
          <span className="flex flex-wrap items-center gap-1">
            {cidrs.map((cidr) => (
              <span
                key={cidr}
                className="inline-flex h-5 items-center rounded-tag bg-subtle px-1.5 font-mono text-micro text-ink-2"
              >
                {cidr}
              </span>
            ))}
          </span>
        ),
    },
    {
      title: t("cliGrants.col.created"),
      dataIndex: "createdAt",
      width: 168,
      render: (value: string) => (
        <span className="tnum text-meta text-ink-2">{formatStamp(value) ?? value}</span>
      ),
    },
    {
      title: t("cliGrants.col.lastUsed"),
      dataIndex: "lastUsedAt",
      width: 168,
      render: (value: string | null) => {
        const label = formatStamp(value);
        return label ? (
          <span className="tnum text-meta text-ink-2">{label}</span>
        ) : (
          <span className="text-meta text-ink-3">{t("cliGrants.neverUsed")}</span>
        );
      },
    },
    {
      title: t("cliGrants.col.actions"),
      width: 90,
      render: (_: unknown, grant) =>
        canWrite ? (
          <Button type="text" size="small" status="danger" onClick={() => revoke(grant)}>
            {t("cliGrants.revoke.ok")}
          </Button>
        ) : null,
    },
  ];

  if (!canRead) return null;

  return (
    <section className="rounded-panel border border-line bg-panel">
      <header className="flex items-start justify-between gap-3 border-b border-line-faint px-5 py-3">
        <div>
          <h2 className="title-section text-ink-1">{t("cliGrants.title")}</h2>
          <p className="mt-1 max-w-[68ch] text-meta text-ink-3">{t("cliGrants.hint")}</p>
        </div>
        <div className="flex shrink-0 items-center gap-2">
          <Button
            icon={<IconRefresh />}
            size="small"
            aria-label={t("common.refresh")}
            onClick={() => void load()}
          />
          {canWrite ? (
            <Button size="small" type="primary" icon={<IconPlus />} onClick={openCreate}>
              {t("cliGrants.create")}
            </Button>
          ) : null}
        </div>
      </header>

      {acknowledged ? null : (
        <div className="flex items-center justify-between gap-3 border-b border-line-faint bg-subtle px-5 py-2">
          <span className="text-meta text-ink-2">{t("cliGrants.notAcknowledged")}</span>
          {/*
            确认是全局一条（`settings.cli.acknowledged_at`），所以任何人点都算数。
            没有这个按钮，这条提示会一直挂着——它本来只是「首次告知」。
          */}
          <Button type="text" size="small" onClick={() => void acknowledge()}>
            {t("cliGrants.ack")}
          </Button>
        </div>
      )}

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
        data={grants ?? []}
        columns={columns}
        noDataElement={
          <p className="px-5 py-8 text-center text-meta text-ink-3">
            {grants === null ? t("common.loading") : t("cliGrants.empty")}
          </p>
        }
      />

      <Modal
        visible={creating}
        title={created ? t("cliGrants.created.title") : t("cliGrants.create.title")}
        onCancel={closeCreate}
        maskClosable={false}
        style={{ width: 560 }}
        footer={
          created ? (
            <Button type="primary" onClick={closeCreate}>
              {t("common.close")}
            </Button>
          ) : (
            <div className="flex justify-end gap-2">
              <Button onClick={closeCreate} disabled={submitting}>
                {t("common.cancel")}
              </Button>
              <Button type="primary" loading={submitting} onClick={submit}>
                {t("cliGrants.create.submit")}
              </Button>
            </div>
          )
        }
      >
        {created ? (
          <div className="flex flex-col gap-3">
            <p className="text-meta text-ink-2">{t("cliGrants.created.warn")}</p>
            <div className="flex items-start gap-2">
              <code className="min-w-0 flex-1 rounded-control border border-line bg-subtle px-3 py-2 font-mono text-meta text-ink-1 break-all">
                {created.token}
              </code>
              <Button icon={<IconCopy />} onClick={() => void copyToken()} />
            </div>
            <p className="text-micro text-ink-3">
              {t("cliGrants.created.id", { id: created.id.slice(0, 8) })} ·{" "}
              {created.allowedCidrs.length === 0
                ? t("cliGrants.cidrs.any")
                : created.allowedCidrs.join(", ")}
            </p>
          </div>
        ) : (
          <Form form={form} layout="vertical">
            <Form.Item
              label={t("cliGrants.create.cidrs")}
              field="cidrs"
              extra={t("cliGrants.create.cidrs.hint")}
            >
              <Input.TextArea
                rows={3}
                placeholder="10.0.0.0/8, 192.168.1.0/24"
                spellCheck={false}
                className="font-mono"
              />
            </Form.Item>
          </Form>
        )}
      </Modal>
    </section>
  );
}
