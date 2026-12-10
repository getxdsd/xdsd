/**
 * 配置 · 基础 tab
 *
 * 一个 base 配置就是「key + 一段任意 YAML」。系统**只校验语法、不解读字段**：
 * 存进去是什么含义由使用方决定，所以编辑器里不做 schema 提示，只回答「能不能解析」。
 *
 * 三个动作分开，别混在一个弹窗里：
 * - **改内容**：`PUT` 带 `rev` 乐观锁，冲突就刷新让人重来；
 * - **改窗口**：`/window`，不动 `rev`——它不是内容修改，不该撞掉别人的编辑；
 * - **回滚**：用历史版本内容重新发布，生成**新版本**，旧版本原样保留。
 */

import {
  Button,
  DatePicker,
  Drawer,
  Form,
  Input,
  Message,
  Modal,
  Table,
  type TableColumnProps,
} from "@arco-design/web-react";
import {
  IconClockCircle,
  IconDelete,
  IconHistory,
  IconPlus,
  IconRefresh,
  IconSearch,
} from "@arco-design/web-react/icon";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import type {
  ConfigDiffResponse,
  ConfigListResponse,
  ConfigVersionListResponse,
  ConfigVersionSummary,
  ConfigView,
  CreateConfigRequest,
  UpdateConfigRequest,
} from "#/bindings";
import { YamlField } from "@/components/CodeEditor";
import { useI18n } from "@/i18n";
import { can } from "@/iam";
import { formatStamp, isPast, toRfc3339 } from "@/infra/datetime";
import { API_PREFIX } from "@/infra/env";
import { deleteJson, errorMessage, getJson, HttpError, postJson, putJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

/** 语法校验的防抖窗口：边打字边预检，但不能每敲一个字打一次接口 */
const PREVIEW_DEBOUNCE_MS = 500;

// 「生效窗口」的两个时间字段：空值 = 立即生效 / 永不过期

type ConfigState = "active" | "pending" | "expired";

function stateOf(config: ConfigView): ConfigState {
  if (config.expired) return "expired";
  if (config.pending) return "pending";
  return "active";
}

export default function BaseConfigsTab({
  nsId,
  focusId,
}: {
  nsId: string;
  focusId: string | null;
}) {
  const { t } = useI18n();
  const permissions = useRuntimeStore((state) => state.permissions);
  const canWrite = can(permissions, nsId, "config", "write");

  const [configs, setConfigs] = useState<ConfigView[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [keyword, setKeyword] = useState("");

  /** 编辑中的目标：`"new"` = 新建，ConfigView = 编辑，null = 关闭 */
  const [editing, setEditing] = useState<ConfigView | "new" | null>(null);
  const [saving, setSaving] = useState(false);
  // 窗口两项只在新建时可填，且值来自 DatePicker（字符串 / Date 都可能），所以不收窄
  const [form] = Form.useForm<{
    key: string;
    source: string;
    publishedAt?: unknown;
    expiresAt?: unknown;
  }>();

  /** 新建时把过期时间选在了过去：允许保存，但要提示后果 */
  const [editorExpiresPast, setEditorExpiresPast] = useState(false);

  /** 语法预检结果：null = 还没检 / 校验中 */
  const [parsable, setParsable] = useState<{ ok: boolean; errors: string[] } | null>(null);
  const previewTimer = useRef<number | null>(null);
  /** 预检请求序号：连打时只认最后一次，旧结果不能盖掉新内容 */
  const previewSeq = useRef(0);

  /** 窗口调整 */
  const [windowing, setWindowing] = useState<ConfigView | null>(null);
  // 值来自 DatePicker：Arco 在 Form 里给的是字符串，回填时可能是 Date，所以不收窄
  const [windowForm] = Form.useForm<{ publishedAt?: unknown; expiresAt?: unknown }>();
  /** 过期时间选在了过去：允许保存，但要在选择器下方提示后果 */
  const [windowExpiresPast, setWindowExpiresPast] = useState(false);
  const [windowSaving, setWindowSaving] = useState(false);

  /** 版本历史 */
  const [historyOf, setHistoryOf] = useState<ConfigView | null>(null);
  const [versions, setVersions] = useState<ConfigVersionSummary[] | null>(null);
  const [historyError, setHistoryError] = useState<string | null>(null);
  const [diff, setDiff] = useState<ConfigDiffResponse | null>(null);
  const [diffFrom, setDiffFrom] = useState<number | null>(null);
  const focusedId = useRef<string | null>(null);

  const load = useCallback(async () => {
    setError(null);
    try {
      const payload = await getJson<ConfigListResponse>(`${API_PREFIX}/namespaces/${nsId}/configs`);
      setConfigs(payload.configs);
    } catch (err) {
      setError(errorMessage(err));
    }
  }, [nsId]);

  useEffect(() => {
    void load();
  }, [load]);

  // === 编辑 ===

  const openEditor = (target: ConfigView | "new") => {
    // 换一条配置：在飞的预检作废，别让它把结果写到新表单上
    previewSeq.current += 1;
    if (previewTimer.current !== null) window.clearTimeout(previewTimer.current);
    setEditing(target);
    setParsable(null);
    const source = target === "new" ? "" : target.source;
    form.setFieldsValue({
      source,
      // 编辑态不显示这两项（改窗口走独立入口，且 `PUT` 只收 source + rev），
      // 但残留值要清掉，免得下次新建时莫名其妙带出来
      publishedAt: undefined,
      expiresAt: undefined,
    });
    setEditorExpiresPast(false);
  };

  /** 内容变化 → 防抖预检语法 */
  const schedulePreview = (source: string) => {
    if (previewTimer.current !== null) window.clearTimeout(previewTimer.current);
    const seq = ++previewSeq.current;
    previewTimer.current = window.setTimeout(async () => {
      try {
        const result = await postJson<{ parsable: boolean; errors: string[] }>(
          `${API_PREFIX}/namespaces/${nsId}/configs/preview`,
          { key: "preview", source, publishedAt: null, expiresAt: null },
        );
        // 打字快过往返时，先发的请求可能后到：只认最新一次
        if (seq !== previewSeq.current) return;
        setParsable({ ok: result.parsable, errors: result.errors });
      } catch {
        // 预检失败不打断编辑：保存时后端还会再校验一次
        if (seq === previewSeq.current) setParsable(null);
      }
    }, PREVIEW_DEBOUNCE_MS);
  };

  // 卸载时既清定时器也作废在飞的请求：抽屉关了就不该再有状态写入
  useEffect(
    () => () => {
      if (previewTimer.current !== null) window.clearTimeout(previewTimer.current);
      previewSeq.current += 1;
    },
    [],
  );

  const submitEditor = async () => {
    let values: { key: string; source: string; publishedAt?: unknown; expiresAt?: unknown };
    try {
      values = await form.validate();
    } catch {
      return;
    }
    setSaving(true);
    try {
      if (editing === "new") {
        await postJson<ConfigView>(`${API_PREFIX}/namespaces/${nsId}/configs`, {
          source: values.source,
          // 留空 = 立即生效 / 永不过期
          publishedAt: toRfc3339(values.publishedAt),
          expiresAt: toRfc3339(values.expiresAt),
        } satisfies CreateConfigRequest);
        Message.success(t("configs.base.save.done"));
      } else if (editing) {
        await putJson<ConfigView>(`${API_PREFIX}/namespaces/${nsId}/configs/${editing.id}`, {
          source: values.source,
          rev: editing.rev,
        } satisfies UpdateConfigRequest);
        Message.success(t("configs.base.save.done"));
      }
      setEditing(null);
      void load();
    } catch (err) {
      if (err instanceof HttpError && err.status === 409) {
        Message.error(t("configs.base.conflict"));
        setEditing(null);
        void load();
      } else {
        Message.error(errorMessage(err));
      }
    } finally {
      setSaving(false);
    }
  };

  // === 窗口 ===

  const openWindow = (config: ConfigView) => {
    setWindowing(config);
    // 两个字段都要回填：`set_window` 是**整体设置**，漏传到期时间等于把它清掉。
    // 直接给 RFC3339 字符串，DatePicker 内部会解析（不必先转 Date 再交给它）
    windowForm.setFieldsValue({
      publishedAt: config.publishedAt || undefined,
      expiresAt: config.expiresAt ?? undefined,
    });
    // `setFieldsValue` 不触发 `onValuesChange`，所以要按回填值单独算一次
    setWindowExpiresPast(isPast(config.expiresAt));
  };

  const submitWindow = async () => {
    if (!windowing) return;
    const values = await windowForm.getFieldsValue();
    setWindowSaving(true);
    try {
      await postJson<ConfigView>(
        `${API_PREFIX}/namespaces/${nsId}/configs/${windowing.id}/window`,
        {
          publishedAt: toRfc3339(values.publishedAt),
          expiresAt: toRfc3339(values.expiresAt),
        },
      );
      Message.success(t("configs.base.window.done"));
      setWindowing(null);
      void load();
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setWindowSaving(false);
    }
  };

  // === 版本 ===

  const openHistory = useCallback(
    async (config: ConfigView) => {
      setHistoryOf(config);
      setVersions(null);
      setHistoryError(null);
      setDiff(null);
      setDiffFrom(null);
      try {
        const payload = await getJson<ConfigVersionListResponse>(
          `${API_PREFIX}/namespaces/${nsId}/configs/${config.id}/versions`,
        );
        setVersions(payload.versions);
      } catch (err) {
        setHistoryError(errorMessage(err));
      }
    },
    [nsId],
  );

  useEffect(() => {
    if (!focusId || !configs || focusedId.current === focusId) return;
    const config = configs.find((item) => item.id === focusId);
    if (!config) return;
    focusedId.current = focusId;
    void openHistory(config);
  }, [configs, focusId, openHistory]);

  const loadDiff = async (version: number) => {
    if (!historyOf) return;
    setDiffFrom(version);
    setDiff(null);
    try {
      const payload = await getJson<ConfigDiffResponse>(
        `${API_PREFIX}/namespaces/${nsId}/configs/${historyOf.id}/diff?from=${version}&to=current`,
      );
      setDiff(payload);
    } catch (err) {
      Message.error(errorMessage(err));
    }
  };

  const rollback = (version: number) => {
    if (!historyOf) return;
    Modal.confirm({
      title: t("configs.base.versions.rollback"),
      content: (
        <div className="flex flex-col gap-1">
          <span>{t("configs.base.versions.rollback.confirm", { version })}</span>
          <span className="text-meta text-ink-3">{t("configs.base.versions.rollback.hint")}</span>
        </div>
      ),
      okText: t("configs.base.versions.rollback"),
      cancelText: t("common.cancel"),
      onOk: async () => {
        try {
          const result = await postJson<{ version: number }>(
            `${API_PREFIX}/namespaces/${nsId}/configs/${historyOf.id}/rollback`,
            { version },
          );
          Message.success(t("configs.base.versions.rollback.done", { version: result.version }));
          void openHistory(historyOf);
          void load();
        } catch (err) {
          Message.error(errorMessage(err));
        }
      },
    });
  };

  const remove = (config: ConfigView) => {
    Modal.confirm({
      title: t("configs.base.remove.title"),
      content: (
        <div className="flex flex-col gap-1">
          <span>{t("configs.base.remove.confirm", { key: config.key })}</span>
          <span className="text-meta text-ink-3">{t("configs.base.remove.hint")}</span>
        </div>
      ),
      okText: t("configs.base.remove"),
      cancelText: t("common.cancel"),
      okButtonProps: { status: "danger" },
      onOk: async () => {
        try {
          await deleteJson<null>(`${API_PREFIX}/namespaces/${nsId}/configs/${config.id}`);
          Message.success(t("configs.base.remove.done"));
          void load();
        } catch (err) {
          Message.error(errorMessage(err));
        }
      },
    });
  };

  const filtered = useMemo(() => {
    if (!configs) return null;
    const needle = keyword.trim().toLowerCase();
    if (!needle) return configs;
    return configs.filter((config) => config.key.toLowerCase().includes(needle));
  }, [configs, keyword]);

  const columns: TableColumnProps<ConfigView>[] = [
    {
      title: t("configs.base.col.key"),
      dataIndex: "key",
      width: 260,
      render: (key: string, record) => (
        <button
          type="button"
          className="text-left font-mono text-body text-brand hover:underline"
          onClick={() => openEditor(record)}
        >
          {key}
        </button>
      ),
    },
    {
      title: t("configs.base.col.state"),
      width: 120,
      render: (_: unknown, record) => {
        const state = stateOf(record);
        const tone =
          state === "active" ? "bg-ok-soft" : state === "pending" ? "bg-warn-soft" : "bg-idle-soft";
        const dot = state === "active" ? "bg-ok" : state === "pending" ? "bg-warn" : "bg-idle";
        // 状态名只说「哪种状态」，具体时刻放进 title：列宽只有 120px，
        // 但「即将生效」到底什么时候、已过期的是哪天，都是排障时会问的
        const detail =
          state === "pending"
            ? t("configs.base.state.pendingAt", { at: formatStamp(record.publishedAt) })
            : state === "expired" && record.expiresAt
              ? t("configs.base.state.expiredAt", { at: formatStamp(record.expiresAt) })
              : undefined;
        return (
          <span
            title={detail}
            className={`inline-flex h-5 items-center gap-1 whitespace-nowrap rounded-tag px-1.5 text-micro font-medium text-ink-1 ${tone}`}
          >
            <span className={`size-1.5 rounded-full ${dot}`} aria-hidden />
            {t(`configs.base.state.${state}`)}
          </span>
        );
      },
    },
    {
      title: t("configs.base.col.rev"),
      dataIndex: "rev",
      width: 90,
      render: (rev: number) => <span className="tnum text-meta text-ink-2">r{rev}</span>,
    },
    {
      title: t("configs.base.col.published"),
      dataIndex: "publishedAt",
      width: 168,
      render: (value: string) => (
        <span className="tnum text-meta text-ink-2">{formatStamp(value)}</span>
      ),
    },
    {
      title: t("configs.base.col.updated"),
      dataIndex: "updatedAt",
      width: 168,
      render: (value: string) => (
        <span className="tnum text-meta text-ink-2">{formatStamp(value)}</span>
      ),
    },
    {
      title: t("configs.base.col.actions"),
      width: 210,
      render: (_: unknown, record) => (
        <span className="flex items-center gap-0.5">
          <Button
            type="text"
            size="small"
            icon={<IconHistory />}
            onClick={() => void openHistory(record)}
          >
            {t("configs.base.versions")}
          </Button>
          <Button
            type="text"
            size="small"
            icon={<IconClockCircle />}
            disabled={!canWrite}
            onClick={() => openWindow(record)}
          >
            {t("configs.base.window")}
          </Button>
          <Button
            type="text"
            size="small"
            status="danger"
            disabled={!canWrite}
            onClick={() => remove(record)}
            aria-label={t("configs.base.remove")}
          >
            <IconDelete />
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
            placeholder={t("configs.base.search")}
            value={keyword}
            onChange={setKeyword}
          />
          <span className="text-micro text-ink-3">
            {filtered ? t("configs.base.count", { count: filtered.length }) : ""}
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
                {t("configs.base.create")}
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
                {configs === null ? t("common.loading") : t("configs.base.empty")}
              </p>
              {configs !== null ? (
                <p className="mt-1 text-micro text-ink-3">{t("configs.base.emptyHint")}</p>
              ) : null}
            </div>
          }
        />
      </div>

      {/* YAML 编辑器 */}
      <Drawer
        visible={editing !== null}
        title={
          editing === "new" || editing === null
            ? t("configs.base.create.title")
            : t("configs.base.edit.title", { key: editing.key })
        }
        width={760}
        unmountOnExit
        onCancel={() => setEditing(null)}
        footer={
          <div className="flex items-center justify-between gap-3">
            <span className="text-micro text-ink-3">
              {parsable === null
                ? ""
                : parsable.ok
                  ? t("configs.base.parsable")
                  : t("configs.base.unparsable")}
            </span>
            <span className="flex gap-2">
              <Button onClick={() => setEditing(null)} disabled={saving}>
                {t("common.cancel")}
              </Button>
              <Button type="primary" loading={saving} onClick={submitEditor}>
                {t("configs.base.save")}
              </Button>
            </span>
          </div>
        }
      >
        <Form
          form={form}
          layout="vertical"
          onValuesChange={(changed, all) => {
            setEditorExpiresPast(isPast(all.expiresAt));
            if (typeof changed.source === "string") schedulePreview(changed.source);
          }}
        >
          {editing === "new" ? (
            // 「名称下方」就是这里：新建时顺手把生效窗口定了，省得建完再点一次「窗口」。
            // 编辑态不显示——改窗口走列表行上的独立入口，且内容更新不碰窗口
            <div className="grid grid-cols-2 gap-3">
              <Form.Item
                label={t("configs.base.window.published")}
                field="publishedAt"
                extra={t("configs.base.create.window.hint")}
              >
                <DatePicker showTime style={{ width: "100%" }} />
              </Form.Item>
              <Form.Item
                label={t("configs.base.window.expires")}
                field="expiresAt"
                extra={
                  editorExpiresPast ? (
                    <span className="text-meta text-warn">{t("configs.base.expiresInPast")}</span>
                  ) : undefined
                }
              >
                <DatePicker showTime style={{ width: "100%" }} />
              </Form.Item>
            </div>
          ) : null}
          <Form.Item
            label={t("configs.base.source")}
            field="source"
            extra={t("configs.base.source.hint")}
            rules={[{ required: true, message: t("configs.base.source.required") }]}
          >
            <YamlField height="320px" placeholder={t("configs.base.source.placeholder")} />
          </Form.Item>
          {parsable && !parsable.ok ? (
            <div className="rounded-control border border-line bg-subtle px-3 py-2">
              {parsable.errors.map((item) => (
                <p key={item} className="font-mono text-micro text-danger">
                  {item}
                </p>
              ))}
            </div>
          ) : null}
        </Form>
      </Drawer>

      {/* 生效窗口 */}
      <Modal
        title={windowing ? t("configs.base.window.title", { key: windowing.key }) : ""}
        visible={windowing !== null}
        onCancel={() => setWindowing(null)}
        onOk={submitWindow}
        okText={t("configs.base.window.save")}
        cancelText={t("common.cancel")}
        style={{ width: 520 }}
        okButtonProps={{ loading: windowSaving, disabled: windowSaving }}
        cancelButtonProps={{ disabled: windowSaving }}
      >
        <Form
          form={windowForm}
          layout="vertical"
          onValuesChange={(_, all) => setWindowExpiresPast(isPast(all.expiresAt))}
        >
          <Form.Item label={t("configs.base.window.published")} field="publishedAt">
            <DatePicker showTime style={{ width: "100%" }} />
          </Form.Item>
          <Form.Item
            label={t("configs.base.window.expires")}
            field="expiresAt"
            extra={
              // 警告与常驻说明并列，而不是互相顶替：原说明里「改窗口不动修订号」
              // 是操作前需要知道的事实，不该因为选了过去的日期就消失
              <span className="flex flex-col gap-0.5">
                {windowExpiresPast ? (
                  <span className="text-meta text-warn">{t("configs.base.expiresInPast")}</span>
                ) : null}
                <span>{t("configs.base.window.hint")}</span>
              </span>
            }
          >
            <DatePicker showTime style={{ width: "100%" }} />
          </Form.Item>
        </Form>
      </Modal>

      {/* 版本历史 + 对比 + 回滚 */}
      <Modal
        title={historyOf ? t("configs.base.versions.title", { key: historyOf.key }) : ""}
        visible={historyOf !== null}
        onCancel={() => setHistoryOf(null)}
        footer={null}
        style={{ width: 820 }}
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
              title: t("configs.base.versions.col.version"),
              dataIndex: "version",
              width: 130,
              render: (version: number, record) => (
                <span className="tnum text-meta text-ink-1">
                  v{version}
                  {record.rolledBackFrom !== null ? (
                    <span className="ml-1 text-micro text-ink-3">
                      {t("configs.base.versions.rollbackFrom", {
                        version: record.rolledBackFrom,
                      })}
                    </span>
                  ) : null}
                </span>
              ),
            },
            {
              title: t("configs.base.versions.col.time"),
              dataIndex: "createdAt",
              width: 180,
              render: (value: string) => (
                <span className="tnum text-meta text-ink-2">{formatStamp(value)}</span>
              ),
            },
            {
              title: t("configs.base.col.actions"),
              render: (_: unknown, record) => (
                <span className="flex items-center gap-1">
                  <Button type="text" size="small" onClick={() => void loadDiff(record.version)}>
                    {t("configs.base.versions.diff")}
                  </Button>
                  <Button
                    type="text"
                    size="small"
                    status="danger"
                    disabled={!canWrite || record.version === versions?.[0]?.version}
                    onClick={() => rollback(record.version)}
                  >
                    {t("configs.base.versions.rollback")}
                  </Button>
                </span>
              ),
            },
          ]}
          noDataElement={
            <p className="px-5 py-8 text-center text-meta text-ink-3">
              {versions === null ? t("common.loading") : t("configs.base.versions.empty")}
            </p>
          }
        />

        {diffFrom !== null ? (
          <section className="mt-4 flex flex-col gap-2 border-t border-line-faint pt-3">
            <h3 className="text-body font-medium text-ink-1">
              {t("configs.base.diff.title", { from: diffFrom })}
            </h3>
            {diff === null ? (
              <p className="text-meta text-ink-3">{t("common.loading")}</p>
            ) : diff.changes.length === 0 ? (
              <p className="text-meta text-ink-3">{t("configs.base.diff.empty")}</p>
            ) : (
              <ul className="flex flex-col gap-1">
                {diff.changes.map((change) => (
                  <li key={change.path} className="flex items-baseline gap-2 text-meta">
                    <span className="w-16 shrink-0 text-micro text-ink-3">
                      {t(`configs.base.diff.${change.kind}`)}
                    </span>
                    <span className="font-mono text-ink-1">{change.path}</span>
                    <span className="min-w-0 flex-1 truncate font-mono text-micro text-ink-3">
                      {JSON.stringify(change.from)} → {JSON.stringify(change.to)}
                    </span>
                  </li>
                ))}
              </ul>
            )}
          </section>
        ) : null}
      </Modal>
    </>
  );
}
