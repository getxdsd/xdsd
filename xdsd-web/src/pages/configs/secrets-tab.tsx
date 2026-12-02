/**
 * 配置 · 密文 tab
 *
 * 密文与基础配置同构（key + 内容 + 修订号），区别只有一个：**值读不回来**。
 * 库里存的是 AEAD 密文，任何响应都不回明文，所以这一页只展示元数据，
 * 值的唯一入口是「写入」，且写入是全量覆盖。
 *
 * 修订号 `rev` 是乐观锁：PUT 必须带回读到的值，别人先改过就 409。冲突时不假装
 * 成功——列表静默刷新一次，让用户看到现状再重来。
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
import { IconPlus, IconRefresh, IconSearch } from "@arco-design/web-react/icon";
import { useCallback, useEffect, useMemo, useState } from "react";

import type {
  CreateSecretRequest,
  SecretListResponse,
  SecretView,
  UpdateSecretRequest,
} from "#/bindings";
import { useI18n } from "@/i18n";
import { can } from "@/iam";
import { API_PREFIX } from "@/infra/env";
import { deleteJson, errorMessage, getJson, HttpError, postJson, putJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

/** 值上限与后端一致：64 KiB（按 UTF-8 字节算） */
const VALUE_LIMIT = 64 * 1024;

function byteLength(text: string): number {
  return new TextEncoder().encode(text).length;
}

/** RFC3339 → 本地时间，精确到分钟 */
function formatStamp(value: string): string {
  const time = new Date(value);
  if (Number.isNaN(time.getTime())) return value;
  return time.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

export default function SecretsTab({ nsId }: { nsId: string }) {
  const { t } = useI18n();
  const permissions = useRuntimeStore((state) => state.permissions);
  const canWrite = can(permissions, nsId, "config", "write");

  const [secrets, setSecrets] = useState<SecretView[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [keyword, setKeyword] = useState("");

  const [creating, setCreating] = useState(false);
  const [creatingSubmitting, setCreatingSubmitting] = useState(false);
  const [createForm] = Form.useForm<CreateSecretRequest>();

  /** 正在替换值的那一条；null = 弹窗关闭 */
  const [replacing, setReplacing] = useState<SecretView | null>(null);
  const [replacingSubmitting, setReplacingSubmitting] = useState(false);
  const [replaceForm] = Form.useForm<{ key: string; value: string }>();

  const load = useCallback(async () => {
    setError(null);
    try {
      const payload = await getJson<SecretListResponse>(`${API_PREFIX}/namespaces/${nsId}/secrets`);
      setSecrets(payload.secrets);
    } catch (err) {
      setError(errorMessage(err));
    }
  }, [nsId]);

  useEffect(() => {
    void load();
  }, [load]);

  const openCreate = () => {
    createForm.resetFields();
    setCreating(true);
  };

  const submitCreate = async () => {
    let values: CreateSecretRequest;
    try {
      values = await createForm.validate();
    } catch {
      return;
    }
    if (values.value && byteLength(values.value) > VALUE_LIMIT) {
      Message.error(t("configs.secrets.tooLarge"));
      return;
    }
    setCreatingSubmitting(true);
    try {
      await postJson<unknown>(`${API_PREFIX}/namespaces/${nsId}/secrets`, {
        key: values.key.trim(),
        value: values.value,
      } satisfies CreateSecretRequest);
      setCreating(false);
      Message.success(t("configs.secrets.create.done"));
      void load();
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setCreatingSubmitting(false);
    }
  };

  const openReplace = (secret: SecretView) => {
    replaceForm.resetFields();
    // 值不回填（封存后只存密文），key 回填当前值让人可以只改名
    replaceForm.setFieldsValue({ key: secret.key });
    setReplacing(secret);
  };

  const submitReplace = async () => {
    if (!replacing) return;
    let values: { key: string; value?: string };
    try {
      values = await replaceForm.validate();
    } catch {
      return;
    }
    if (values.value && byteLength(values.value) > VALUE_LIMIT) {
      Message.error(t("configs.secrets.tooLarge"));
      return;
    }
    setReplacingSubmitting(true);
    try {
      // 值留空 = 只改名：密文封存后前端拿不到明文，强制重填不合理
      const nextValue = values.value && values.value.length > 0 ? values.value : null;
      await putJson<unknown>(`${API_PREFIX}/namespaces/${nsId}/secrets/${replacing.id}`, {
        key: values.key.trim(),
        value: nextValue,
        rev: replacing.rev,
      } satisfies UpdateSecretRequest);
      setReplacing(null);
      Message.success(t("configs.secrets.replace.done"));
      void load();
    } catch (err) {
      // 409 = 别人先改了：刷新列表让人看到现状，而不是让他对着旧修订号重试
      if (err instanceof HttpError && err.status === 409) {
        Message.error(t("configs.secrets.conflict"));
        setReplacing(null);
        void load();
      } else {
        Message.error(errorMessage(err));
      }
    } finally {
      setReplacingSubmitting(false);
    }
  };

  const remove = (secret: SecretView) => {
    Modal.confirm({
      title: t("configs.secrets.remove.title"),
      content: (
        <div className="flex flex-col gap-1">
          <span>{t("configs.secrets.remove.confirm", { key: secret.key })}</span>
          <span className="text-meta text-ink-3">{t("configs.secrets.remove.hint")}</span>
        </div>
      ),
      okText: t("configs.secrets.remove"),
      cancelText: t("common.cancel"),
      okButtonProps: { status: "danger" },
      onOk: async () => {
        try {
          await deleteJson<null>(`${API_PREFIX}/namespaces/${nsId}/secrets/${secret.id}`);
          Message.success(t("configs.secrets.remove.done"));
          void load();
        } catch (err) {
          Message.error(errorMessage(err));
        }
      },
    });
  };

  const filtered = useMemo(() => {
    if (!secrets) return null;
    const needle = keyword.trim().toLowerCase();
    if (!needle) return secrets;
    return secrets.filter((secret) => secret.key.toLowerCase().includes(needle));
  }, [secrets, keyword]);

  const columns: TableColumnProps<SecretView>[] = [
    {
      title: t("configs.secrets.col.key"),
      dataIndex: "key",
      width: 260,
      render: (key: string) => <span className="font-mono text-body text-ink-1">{key}</span>,
    },
    {
      title: t("configs.secrets.col.rev"),
      dataIndex: "rev",
      width: 96,
      render: (rev: number) => <span className="tnum text-meta text-ink-2">r{rev}</span>,
    },
    {
      title: t("configs.secrets.col.keyId"),
      dataIndex: "keyId",
      width: 150,
      render: (keyId: string) => <span className="font-mono text-micro text-ink-3">{keyId}</span>,
    },
    {
      title: t("configs.secrets.col.updated"),
      dataIndex: "updatedAt",
      width: 168,
      render: (value: string) => (
        <span className="tnum text-meta text-ink-2">{formatStamp(value)}</span>
      ),
    },
    {
      title: t("configs.secrets.col.actions"),
      width: 150,
      render: (_: unknown, record) => (
        <span className="flex items-center gap-1">
          <Button type="text" size="small" disabled={!canWrite} onClick={() => openReplace(record)}>
            {t("configs.secrets.replace")}
          </Button>
          <Button
            type="text"
            size="small"
            status="danger"
            disabled={!canWrite}
            onClick={() => remove(record)}
          >
            {t("configs.secrets.remove")}
          </Button>
        </span>
      ),
    },
  ];

  return (
    <>
      <div className="rounded-panel border border-line bg-panel shadow-panel">
        <div className="flex flex-wrap items-center gap-3 border-b border-line-faint px-5 py-3">
          <Input
            allowClear
            size="small"
            style={{ width: 240 }}
            prefix={<IconSearch />}
            placeholder={t("configs.secrets.search")}
            value={keyword}
            onChange={setKeyword}
          />
          <span className="text-micro text-ink-3">
            {filtered ? t("configs.secrets.count", { count: filtered.length }) : ""}
          </span>
          <span className="ml-auto flex items-center gap-2">
            <Button
              icon={<IconRefresh />}
              size="small"
              aria-label={t("common.refresh")}
              onClick={() => void load()}
            />
            {canWrite ? (
              <Button size="small" type="primary" icon={<IconPlus />} onClick={openCreate}>
                {t("configs.secrets.create")}
              </Button>
            ) : null}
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
          noDataElement={
            <div className="px-5 py-10 text-center">
              <p className="text-meta text-ink-2">
                {secrets === null ? t("common.loading") : t("configs.secrets.empty")}
              </p>
              {secrets !== null ? (
                <p className="mt-1 text-micro text-ink-3">{t("configs.secrets.emptyHint")}</p>
              ) : null}
            </div>
          }
        />
      </div>

      {/* 新建：key + 明文值，值的唯一入口 */}
      <Modal
        title={t("configs.secrets.create")}
        visible={creating}
        onCancel={() => setCreating(false)}
        onOk={submitCreate}
        okText={t("configs.secrets.create.submit")}
        cancelText={t("common.cancel")}
        style={{ width: 560 }}
        okButtonProps={{ loading: creatingSubmitting, disabled: creatingSubmitting }}
        cancelButtonProps={{ disabled: creatingSubmitting }}
        maskClosable={false}
      >
        <Form form={createForm} layout="vertical">
          <Form.Item
            label={t("configs.secrets.col.key")}
            field="key"
            extra={t("configs.secrets.create.key.hint")}
            rules={[{ required: true, message: t("configs.secrets.create.key.required") }]}
          >
            <Input placeholder="db_password" autoComplete="off" spellCheck={false} />
          </Form.Item>
          <Form.Item
            label={t("configs.secrets.create.value")}
            field="value"
            extra={t("configs.secrets.create.value.hint")}
            rules={[{ required: true, message: t("configs.secrets.create.value.required") }]}
          >
            <Input.TextArea rows={4} autoComplete="off" spellCheck={false} />
          </Form.Item>
        </Form>
      </Modal>

      {/* 替换值：全量覆盖 + 乐观锁 */}
      <Modal
        title={replacing ? t("configs.secrets.replace.title", { key: replacing.key }) : ""}
        visible={replacing !== null}
        onCancel={() => setReplacing(null)}
        onOk={submitReplace}
        okText={t("configs.secrets.replace.submit")}
        cancelText={t("common.cancel")}
        style={{ width: 560 }}
        okButtonProps={{ loading: replacingSubmitting, disabled: replacingSubmitting }}
        cancelButtonProps={{ disabled: replacingSubmitting }}
        maskClosable={false}
      >
        <Form form={replaceForm} layout="vertical">
          <Form.Item
            label={t("configs.secrets.col.key")}
            field="key"
            extra={t("configs.secrets.replace.keyHint")}
            rules={[{ required: true, message: t("configs.secrets.create.key.required") }]}
          >
            <Input autoComplete="off" spellCheck={false} />
          </Form.Item>
          <Form.Item
            label={t("configs.secrets.replace.value")}
            field="value"
            extra={
              replacing
                ? t("configs.secrets.replace.valueOptional", {
                    rev: replacing.rev,
                    next: replacing.rev + 1,
                  })
                : ""
            }
          >
            <Input.TextArea
              rows={4}
              autoComplete="off"
              spellCheck={false}
              placeholder={t("configs.secrets.replace.valuePlaceholder")}
            />
          </Form.Item>
        </Form>
      </Modal>
    </>
  );
}
