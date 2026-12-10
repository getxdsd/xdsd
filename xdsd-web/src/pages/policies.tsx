/**
 * 策略：草稿 / 发布两态 + 版本历史
 *
 * 策略是**治理层**：一段 YAML 描述「匹配谁、给什么值」，发布时展开成目标服务清单
 * 并推进配置层版本。所以界面上有两个必须分清的态：
 *
 * - **草稿**：随便改，不影响线上。`draftRev` 做乐观锁。
 * - **发布态**：数据面看到的东西。发布时把草稿固化成新版本，`publishedVersion` 指向它。
 *
 * 「命中哪些服务」是发布时算出来的**派生结果**，不是手填字段——所以只展示数量，
 * 不提供编辑入口：改 `match` 才能改目标。
 */

import {
  Button,
  Drawer,
  Form,
  Input,
  Message,
  Modal,
  Table,
  type TableColumnProps,
} from "@arco-design/web-react";
import {
  IconDelete,
  IconEye,
  IconHistory,
  IconPlus,
  IconRefresh,
  IconSearch,
  IconSend,
} from "@arco-design/web-react/icon";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { useParams, useSearchParams } from "react-router";

import type {
  CreatePolicyRequest,
  PolicyListResponse,
  PolicyPreviewResponse,
  PolicyVersionListResponse,
  PolicyVersionSummary,
  PolicyView,
  PreviewPolicyRequest,
  SavePolicyDraftRequest,
} from "#/bindings";
import { YamlField } from "@/components/CodeEditor";
import PageShell from "@/components/PageShell";
import PolicyTemplates, { POLICY_TEMPLATES } from "@/components/PolicyTemplates";
import { useI18n } from "@/i18n";
import { can } from "@/iam";
import { API_PREFIX } from "@/infra/env";
import { deleteJson, errorMessage, getJson, HttpError, postJson, putJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

function formatStamp(value: string): string {
  const time = new Date(value);
  if (Number.isNaN(time.getTime())) return value;
  return time.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

type PolicyState = "published" | "draft" | "disabled" | "expired";

/** 状态推导顺序有讲究：禁用优先于过期，过期优先于「已发布」 */
function stateOf(policy: PolicyView): PolicyState {
  if (policy.disabledAt !== null) return "disabled";
  if (policy.expired) return "expired";
  if (policy.publishedAt === null) return "draft";
  return "published";
}

const STATE_TONE: Record<PolicyState, { wrap: string; dot: string }> = {
  published: { wrap: "bg-ok-soft", dot: "bg-ok" },
  draft: { wrap: "bg-warn-soft", dot: "bg-warn" },
  disabled: { wrap: "bg-idle-soft", dot: "bg-idle" },
  expired: { wrap: "bg-danger-soft", dot: "bg-danger" },
};

/** 版本行的动作：后端给的是 `publish` / `rollback` / `disable` / `delete` */
const VERSION_ACTIONS = ["publish", "rollback", "disable", "delete"] as const;
type VersionAction = (typeof VERSION_ACTIONS)[number];

function versionAction(action: string): VersionAction {
  return (VERSION_ACTIONS as readonly string[]).includes(action)
    ? (action as VersionAction)
    : "publish";
}

export default function PoliciesPage() {
  const { nsId = "" } = useParams();
  const [searchParams] = useSearchParams();
  const focusId = searchParams.get("focusId");
  const { t } = useI18n();
  const permissions = useRuntimeStore((state) => state.permissions);
  const canWrite = can(permissions, nsId, "policy", "write");

  const [policies, setPolicies] = useState<PolicyView[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [keyword, setKeyword] = useState("");

  const [editing, setEditing] = useState<PolicyView | "new" | null>(null);
  const [saving, setSaving] = useState(false);
  const [previewing, setPreviewing] = useState(false);
  const [preview, setPreview] = useState<PolicyPreviewResponse | null>(null);
  const [form] = Form.useForm<{ name: string; source: string }>();
  // 模板区要判断「用户是否已经改过内容」，所以必须拿实时值而不是渲染时的快照
  const sourceDraft = Form.useWatch("source", form) ?? "";

  const [historyOf, setHistoryOf] = useState<PolicyView | null>(null);
  const [versions, setVersions] = useState<PolicyVersionSummary[] | null>(null);
  const [historyError, setHistoryError] = useState<string | null>(null);
  const focusedId = useRef<string | null>(null);

  const load = useCallback(async () => {
    setError(null);
    try {
      const payload = await getJson<PolicyListResponse>(
        `${API_PREFIX}/namespaces/${nsId}/policies`,
      );
      // 软删的不该占据列表
      setPolicies(payload.policies.filter((policy) => policy.deletedAt === null));
    } catch (err) {
      setError(errorMessage(err));
    }
  }, [nsId]);

  useEffect(() => {
    void load();
  }, [load]);

  const openEditor = (target: PolicyView | "new") => {
    setEditing(target);
    setPreview(null);
    form.setFieldsValue(
      target === "new"
        ? // 原来这里写的是 `type: all_in_namespace`，而合法取值只有 all——新建后直接保存
          // 必然 400。现在直接给一份能存下的最小模板
          { name: "", source: POLICY_TEMPLATES[0]?.source ?? "match:\n  type: all\n" }
        : { name: target.name, source: target.draftSource },
    );
  };

  const runPreview = async () => {
    if (!editing || editing === "new") return;
    const source = form.getFieldValue("source") ?? "";
    if (!source.trim()) {
      Message.error(t("policies.source.required"));
      return;
    }
    setPreviewing(true);
    setPreview(null);
    try {
      const payload = await postJson<PolicyPreviewResponse>(
        `${API_PREFIX}/namespaces/${nsId}/policies/${editing.id}/preview`,
        { source } satisfies PreviewPolicyRequest,
      );
      setPreview(payload);
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setPreviewing(false);
    }
  };

  /** 保存草稿：只改草稿，不动发布态 */
  const saveDraft = async () => {
    let values: { name: string; source: string };
    try {
      values = await form.validate();
    } catch {
      return;
    }
    setSaving(true);
    try {
      if (editing === "new") {
        await postJson<PolicyView>(`${API_PREFIX}/namespaces/${nsId}/policies`, {
          name: values.name.trim(),
          source: values.source,
        } satisfies CreatePolicyRequest);
      } else if (editing) {
        await putJson<PolicyView>(`${API_PREFIX}/namespaces/${nsId}/policies/${editing.id}/draft`, {
          source: values.source,
          rev: editing.draftRev,
        } satisfies SavePolicyDraftRequest);
      }
      Message.success(t("policies.draft.saved"));
      setEditing(null);
      void load();
    } catch (err) {
      if (err instanceof HttpError && err.status === 409) {
        Message.error(t("policies.conflict"));
        setEditing(null);
        void load();
      } else {
        Message.error(errorMessage(err));
      }
    } finally {
      setSaving(false);
    }
  };

  /** 发布：把草稿固化成新版本，并展开目标清单 */
  const publish = (policy: PolicyView) => {
    Modal.confirm({
      title: t("policies.publish"),
      content: (
        <div className="flex flex-col gap-1">
          <span>{t("policies.publish.confirm", { name: policy.name })}</span>
          <span className="text-meta text-ink-3">{t("policies.publish.hint")}</span>
        </div>
      ),
      okText: t("policies.publish"),
      cancelText: t("common.cancel"),
      onOk: async () => {
        try {
          await postJson<PolicyView>(
            `${API_PREFIX}/namespaces/${nsId}/policies/${policy.id}/publish`,
            { rev: policy.draftRev },
          );
          Message.success(t("policies.publish.done"));
          void load();
        } catch (err) {
          Message.error(errorMessage(err));
        }
      },
    });
  };

  const toggleDisabled = async (policy: PolicyView) => {
    try {
      await postJson<PolicyView>(`${API_PREFIX}/namespaces/${nsId}/policies/${policy.id}/disable`, {
        disabled: policy.disabledAt === null,
      });
      Message.success(
        policy.disabledAt === null ? t("policies.disable.done") : t("policies.enable.done"),
      );
      void load();
    } catch (err) {
      Message.error(errorMessage(err));
    }
  };

  const openHistory = useCallback(
    async (policy: PolicyView) => {
      setHistoryOf(policy);
      setVersions(null);
      setHistoryError(null);
      try {
        const payload = await getJson<PolicyVersionListResponse>(
          `${API_PREFIX}/namespaces/${nsId}/policies/${policy.id}/versions`,
        );
        setVersions(payload.versions);
      } catch (err) {
        setHistoryError(errorMessage(err));
      }
    },
    [nsId],
  );

  useEffect(() => {
    if (!focusId || !policies || focusedId.current === focusId) return;
    const policy = policies.find((item) => item.id === focusId);
    if (!policy) return;
    focusedId.current = focusId;
    void openHistory(policy);
  }, [focusId, openHistory, policies]);

  const rollback = (version: number) => {
    if (!historyOf) return;
    Modal.confirm({
      title: t("policies.rollback"),
      content: <span>{t("policies.rollback.confirm", { version, name: historyOf.name })}</span>,
      okText: t("policies.rollback"),
      cancelText: t("common.cancel"),
      onOk: async () => {
        try {
          await postJson<PolicyView>(
            `${API_PREFIX}/namespaces/${nsId}/policies/${historyOf.id}/rollback`,
            { version },
          );
          Message.success(t("policies.rollback.done"));
          void openHistory(historyOf);
          void load();
        } catch (err) {
          Message.error(errorMessage(err));
        }
      },
    });
  };

  const remove = (policy: PolicyView) => {
    Modal.confirm({
      title: t("policies.remove"),
      content: (
        <div className="flex flex-col gap-1">
          <span>{t("policies.remove.confirm", { name: policy.name })}</span>
          <span className="text-meta text-ink-3">{t("policies.remove.hint")}</span>
        </div>
      ),
      okText: t("policies.remove"),
      cancelText: t("common.cancel"),
      okButtonProps: { status: "danger" },
      onOk: async () => {
        try {
          await deleteJson<null>(`${API_PREFIX}/namespaces/${nsId}/policies/${policy.id}`);
          Message.success(t("policies.remove.done"));
          void load();
        } catch (err) {
          Message.error(errorMessage(err));
        }
      },
    });
  };

  const filtered = useMemo(() => {
    if (!policies) return null;
    const needle = keyword.trim().toLowerCase();
    if (!needle) return policies;
    return policies.filter((policy) => policy.name.toLowerCase().includes(needle));
  }, [policies, keyword]);

  const columns: TableColumnProps<PolicyView>[] = [
    {
      title: t("policies.col.name"),
      dataIndex: "name",
      width: 200,
      render: (name: string, record) => (
        <button
          type="button"
          className="text-left font-medium text-brand hover:underline"
          onClick={() => openEditor(record)}
        >
          {name}
        </button>
      ),
    },
    {
      title: t("policies.col.state"),
      width: 140,
      render: (_: unknown, record) => {
        const state = stateOf(record);
        const tone = STATE_TONE[state];
        return (
          <span
            className={`inline-flex h-5 items-center gap-1 whitespace-nowrap rounded-tag px-1.5 text-micro font-medium text-ink-1 ${tone.wrap}`}
          >
            <span className={`size-1.5 rounded-full ${tone.dot}`} aria-hidden />
            {t(`policies.state.${state}`)}
            {record.valueSource !== null && record.draftSource !== record.valueSource ? (
              <span className="text-ink-3">· {t("policies.state.dirty")}</span>
            ) : null}
          </span>
        );
      },
    },
    {
      title: t("policies.col.priority"),
      dataIndex: "priority",
      width: 100,
      render: (priority: number | null) =>
        priority === null ? (
          <span className="text-meta text-ink-3">—</span>
        ) : (
          <span className="tnum text-meta text-ink-2">{priority}</span>
        ),
    },
    {
      title: t("policies.col.targets"),
      width: 110,
      render: (_: unknown, record) => (
        <span className="tnum text-meta text-ink-2">
          {t("policies.col.targets.count", { count: record.targets.length })}
        </span>
      ),
    },
    {
      title: t("policies.col.publishedVersion"),
      dataIndex: "publishedVersion",
      width: 110,
      render: (version: number) =>
        version > 0 ? (
          <span className="tnum text-meta text-ink-2">v{version}</span>
        ) : (
          <span className="text-meta text-ink-3">{t("policies.neverPublished")}</span>
        ),
    },
    {
      title: t("policies.col.updated"),
      dataIndex: "updatedAt",
      width: 168,
      render: (value: string) => (
        <span className="tnum text-meta text-ink-2">{formatStamp(value)}</span>
      ),
    },
    {
      title: t("policies.col.actions"),
      width: 240,
      render: (_: unknown, record) => (
        <span className="flex items-center gap-0.5">
          <Button
            type="text"
            size="small"
            icon={<IconSend />}
            disabled={!canWrite || !record.draftSource.trim()}
            onClick={() => publish(record)}
          >
            {t("policies.publish")}
          </Button>
          <Button
            type="text"
            size="small"
            icon={<IconHistory />}
            onClick={() => void openHistory(record)}
          >
            {t("policies.versions")}
          </Button>
          <Button
            type="text"
            size="small"
            disabled={!canWrite}
            onClick={() => void toggleDisabled(record)}
          >
            {record.disabledAt === null ? t("policies.disable") : t("policies.enable")}
          </Button>
          <Button
            type="text"
            size="small"
            status="danger"
            disabled={!canWrite}
            onClick={() => remove(record)}
            aria-label={t("policies.remove")}
          >
            <IconDelete />
          </Button>
        </span>
      ),
    },
  ];

  return (
    <PageShell title={t("policies.title")} description={t("policies.description")}>
      <div className="rounded-panel border border-line bg-panel shadow-panel">
        <div className="flex flex-wrap items-center gap-3 border-b border-line-faint px-5 py-3">
          <Input
            allowClear
            size="small"
            style={{ width: 240 }}
            prefix={<IconSearch />}
            placeholder={t("policies.search")}
            value={keyword}
            onChange={setKeyword}
          />
          <span className="text-micro text-ink-3">
            {filtered ? t("policies.count", { count: filtered.length }) : ""}
          </span>
          <span className="ml-auto flex items-center gap-2">
            <Button
              icon={<IconRefresh />}
              size="small"
              aria-label={t("common.refresh")}
              onClick={() => void load()}
            />
            {canWrite ? (
              <Button
                size="small"
                type="primary"
                icon={<IconPlus />}
                onClick={() => openEditor("new")}
              >
                {t("policies.create")}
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
                {policies === null ? t("common.loading") : t("policies.empty")}
              </p>
              {policies !== null ? (
                <p className="mt-1 text-micro text-ink-3">{t("policies.emptyHint")}</p>
              ) : null}
            </div>
          }
        />
      </div>

      {/* 草稿编辑器 */}
      <Drawer
        visible={editing !== null}
        title={
          editing === "new" || editing === null
            ? t("policies.create")
            : t("policies.edit.title", { name: editing.name })
        }
        width={760}
        unmountOnExit
        onCancel={() => setEditing(null)}
        footer={
          <div className="flex justify-between gap-2">
            {editing && editing !== "new" ? (
              <Button
                icon={<IconEye />}
                loading={previewing}
                disabled={!canWrite || saving}
                onClick={() => void runPreview()}
              >
                {t("policies.preview")}
              </Button>
            ) : (
              <span />
            )}
            <div className="flex gap-2">
              <Button onClick={() => setEditing(null)} disabled={saving}>
                {t("common.cancel")}
              </Button>
              <Button type="primary" loading={saving} onClick={saveDraft}>
                {t("policies.draft.save")}
              </Button>
            </div>
          </div>
        }
      >
        <Form
          form={form}
          layout="vertical"
          // 内容一改，上一轮预演结论就不再对应当前草稿
          onValuesChange={() => setPreview(null)}
        >
          <Form.Item
            label={t("policies.col.name")}
            field="name"
            rules={[{ required: true, message: t("policies.name.required") }]}
          >
            <Input
              placeholder="orders-timeout"
              disabled={editing !== "new"}
              autoComplete="off"
              spellCheck={false}
            />
          </Form.Item>
          <PolicyTemplates
            current={sourceDraft}
            onApply={(source) => form.setFieldsValue({ source })}
          />
          <Form.Item
            label={t("policies.source")}
            field="source"
            extra={t("policies.source.hint")}
            rules={[{ required: true, message: t("policies.source.required") }]}
          >
            <YamlField height="360px" />
          </Form.Item>
        </Form>
        {preview ? (
          <section
            aria-live="polite"
            className={`mt-4 rounded-panel border p-4 ${
              preview.valid ? "border-line bg-subtle" : "border-danger/30 bg-danger-soft"
            }`}
          >
            <h3 className="text-meta font-semibold text-ink-1">
              {preview.valid ? t("policies.preview.valid") : t("policies.preview.invalid")}
            </h3>
            {preview.errors.length ? (
              <ul className="mt-2 list-disc pl-5 text-meta text-danger">
                {preview.errors.map((message) => (
                  <li key={message}>{message}</li>
                ))}
              </ul>
            ) : (
              <>
                <p className="mt-1 text-meta text-ink-2">
                  {t("policies.preview.summary", {
                    targets: preview.targetsTotal,
                    changes: preview.totalChanges,
                  })}
                  {preview.changesTruncated ? ` · ${t("policies.preview.truncated")}` : ""}
                </p>
                <p className="mt-2 text-micro text-ink-3">
                  {t("policies.preview.buildReport", {
                    invalidEndpoints: preview.buildReport.invalidEndpoints,
                    duplicateEndpoints: preview.buildReport.duplicateEndpoints,
                    ignoredFields: preview.buildReport.ignoredPolicyFields,
                    truncatedTags: preview.buildReport.tagVariantsTruncated,
                    nameCollisions: preview.buildReport.nameCollisions,
                  })}
                </p>
                {preview.targets.length ? (
                  <div className="mt-3">
                    <h4 className="text-micro font-medium text-ink-2">
                      {t("policies.preview.targets", { count: preview.targetsTotal })}
                      {preview.targetsTruncated ? ` · ${t("policies.preview.truncated")}` : ""}
                    </h4>
                    <ul className="mt-1 flex flex-wrap gap-1">
                      {preview.targets.map((target) => (
                        <li
                          key={target.serviceId}
                          className="rounded-tag bg-panel px-2 py-0.5 text-micro text-ink-2"
                        >
                          {target.serviceName} · {target.matchedBy}
                        </li>
                      ))}
                    </ul>
                  </div>
                ) : null}
                {preview.effectiveFields.length ? (
                  <div className="mt-3">
                    <h4 className="text-micro font-medium text-ink-2">
                      {t("policies.preview.effectiveFields", {
                        count: preview.effectiveFieldsTotal,
                      })}
                      {preview.effectiveFieldsTruncated
                        ? ` · ${t("policies.preview.truncated")}`
                        : ""}
                    </h4>
                    <ul className="mt-1 max-h-48 divide-y divide-line-faint overflow-auto rounded-panel border border-line bg-panel">
                      {preview.effectiveFields.map((field) => (
                        <li
                          key={`${field.serviceName}:${field.field}`}
                          className="flex flex-wrap items-baseline gap-x-2 gap-y-1 px-3 py-1.5 text-micro"
                        >
                          <span className="text-ink-3">{field.serviceName}</span>
                          <code className="text-ink-1">{field.field}</code>
                          <code className="text-ink-2">{JSON.stringify(field.value)}</code>
                          <span className="text-ink-3">
                            {t("policies.preview.fieldSource", {
                              policy: field.policyName,
                              source: field.fromDraft
                                ? t("policies.preview.candidate")
                                : t("policies.preview.published"),
                            })}
                          </span>
                        </li>
                      ))}
                    </ul>
                  </div>
                ) : null}
                {preview.changes.length ? (
                  <ul className="mt-3 max-h-48 divide-y divide-line-faint overflow-auto rounded-panel border border-line bg-panel">
                    {preview.changes.map((change) => (
                      <li
                        key={`${change.resourceType}:${change.name}`}
                        className="flex items-center gap-2 px-3 py-1.5 text-micro"
                      >
                        <span className="w-16 shrink-0 text-ink-3">
                          {t(`policies.preview.change.${change.kind}`)}
                        </span>
                        <span className="shrink-0 text-ink-3">{change.resourceType}</span>
                        <code className="truncate text-ink-1">{change.name}</code>
                      </li>
                    ))}
                  </ul>
                ) : null}
              </>
            )}
          </section>
        ) : null}
      </Drawer>

      {/* 版本历史 */}
      <Modal
        title={historyOf ? t("policies.versions.title", { name: historyOf.name }) : ""}
        visible={historyOf !== null}
        onCancel={() => setHistoryOf(null)}
        footer={null}
        style={{ width: 760 }}
      >
        {historyError ? <p className="mb-3 text-meta text-danger">{historyError}</p> : null}
        <Table
          rowKey="version"
          size="small"
          border={false}
          pagination={false}
          data={versions ?? []}
          columns={[
            {
              title: t("policies.versions.col.version"),
              dataIndex: "version",
              width: 120,
              render: (version: number) => (
                <span className="tnum text-meta text-ink-1">v{version}</span>
              ),
            },
            {
              title: t("policies.versions.col.action"),
              dataIndex: "action",
              width: 140,
              render: (action: string) => (
                <span className="text-micro text-ink-2">
                  {t(`policies.versions.action.${versionAction(action)}`)}
                </span>
              ),
            },
            {
              title: t("policies.versions.col.time"),
              dataIndex: "createdAt",
              render: (value: string) => (
                <span className="tnum text-meta text-ink-2">{formatStamp(value)}</span>
              ),
            },
            {
              title: t("policies.col.actions"),
              width: 140,
              render: (_: unknown, record) => (
                <Button
                  type="text"
                  size="small"
                  status="danger"
                  disabled={!canWrite || record.version === versions?.[0]?.version}
                  onClick={() => rollback(record.version)}
                >
                  {t("policies.rollback")}
                </Button>
              ),
            },
          ]}
          noDataElement={
            <p className="px-5 py-8 text-center text-meta text-ink-3">
              {versions === null ? t("common.loading") : t("policies.versions.empty")}
            </p>
          }
        />
      </Modal>
    </PageShell>
  );
}
