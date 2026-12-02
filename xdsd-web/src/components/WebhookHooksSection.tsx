/**
 * 全局 Webhook Hook（设置页的独立 tab）
 *
 * hook 由管理员自由创建：从服务端下发的事件目录里选事件订阅。列表按卡片
 * 排布，每张卡片带启用开关、最近一次投递的结果；展开可看投递历史（时间、
 * 状态、HTTP 码、失败原因），失败记录可手动重投。
 *
 * 新建 / 编辑抽屉分三段：
 * - **订阅**：名称 + 事件卡片多选。每张事件卡片下直接列出该事件可用的
 *   上下文变量（`${{ctx.*}}`），点变量即复制。
 * - **目标**：请求方式 + 回调地址 + 自定义请求头。
 * - **高级**（默认折叠）：跟随重定向与次数、冷却窗口（合并窗口）、
 *   请求体模板。
 *
 * 「模拟发送」与「复制命令」都走真实投递路径（同一条 curl 组装逻辑、
 * 事件样例上下文代入）：复制出来的命令就是服务端会执行的那条，所见即
 * 所执行。签名密钥只在创建与轮换的响应里出现一次，弹窗展示。
 */

import {
  Button,
  Collapse,
  Drawer,
  Dropdown,
  Input,
  InputNumber,
  Message,
  Modal,
  Popconfirm,
  Select,
  Switch,
  Table,
  Tag,
  Tooltip,
} from "@arco-design/web-react";
import {
  IconCopy,
  IconEdit,
  IconPlus,
  IconRefresh,
  IconSend,
  IconThunderbolt,
} from "@arco-design/web-react/icon";
import { useCallback, useEffect, useMemo, useState } from "react";

import type { WebhookDeliveryView, WebhookEventDef, WebhookHookView } from "#/bindings";
import type { Language, MessageKey } from "@/i18n";
import { useI18n } from "@/i18n";
import { canSystem } from "@/iam";
import { API_PREFIX } from "@/infra/env";
import { deleteJson, errorMessage, getJson, postJson, putJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

/** 表单草稿（结构与服务端的 config 视图一致） */
interface Draft {
  name: string;
  events: string[];
  url: string;
  method: string;
  headers: Array<{ id: string; name: string; value: string }>;
  followRedirects: boolean;
  maxRedirects: number;
  cooldownSecs: number | null;
  body: string;
}

/** 行标识：键值对可能整行空白或重名，数组下标不能当 key */
let headerRowSeq = 0;

function nextHeaderId(): string {
  headerRowSeq += 1;
  return `h${headerRowSeq}`;
}

const METHODS = ["GET", "POST", "PUT"] as const;

function emptyDraft(): Draft {
  return {
    name: "",
    events: [],
    url: "",
    method: "POST",
    headers: [],
    followRedirects: true,
    maxRedirects: 3,
    cooldownSecs: null,
    body: "",
  };
}

function toDraft(view: WebhookHookView): Draft {
  return {
    name: view.name,
    events: view.events,
    url: view.config.url,
    method: view.config.method,
    headers: view.config.headers.map((h) => ({ id: nextHeaderId(), name: h.name, value: h.value })),
    followRedirects: view.config.followRedirects,
    maxRedirects: view.config.maxRedirects,
    cooldownSecs: view.config.cooldownSecs ?? null,
    body: view.config.body ?? "",
  };
}

/** 表单草稿 → 创建请求体 */
function draftToCreate(draft: Draft) {
  return {
    name: draft.name.trim(),
    events: draft.events,
    url: draft.url.trim(),
    method: draft.method,
    headers: draft.headers
      .filter((h) => h.name.trim())
      .map((h) => ({ name: h.name.trim(), value: h.value })),
    followRedirects: draft.followRedirects,
    maxRedirects: draft.maxRedirects,
    cooldownSecs: draft.cooldownSecs,
    body: draft.body.trim() ? draft.body : null,
  };
}

/** 表单草稿 + 开关 → 编辑请求体（结构同创建，多 disabled） */
function draftToUpdate(draft: Draft, disabled: boolean) {
  return { ...draftToCreate(draft), disabled };
}

function formatTime(value: string | null, language: Language): string {
  if (!value) return "";
  // RFC3339 → 本地时间展示
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return value;
  return date.toLocaleString(language === "zh-CN" ? "zh-CN" : "en-US");
}

/** 已选事件的默认冷却建议值（取最小值，展示在冷却输入框的占位里）。 */
function suggestedCooldown(events: string[], catalog: WebhookEventDef[]): number | null {
  const values = events
    .map((key) => catalog.find((item) => item.key === key)?.defaultCooldownSecs)
    .filter((value): value is number => value !== undefined);
  return values.length ? Math.min(...values) : null;
}

/** 已选事件的上下文变量并集（同名只留一条，说明取首个事件的）。 */
function mergedVariables(events: string[], catalog: WebhookEventDef[]) {
  const seen = new Map<string, { name: string; description: string }>();
  for (const key of events) {
    const def = catalog.find((item) => item.key === key);
    for (const variable of def?.variables ?? []) {
      if (!seen.has(variable.name)) seen.set(variable.name, variable);
    }
  }
  return [...seen.values()];
}

/** 模板里可用的变量占位符文本（单花括号写法，渲染器两种都认）。 */
function variableToken(name: string): string {
  return `\${ctx.${name}}`;
}

function showSecret(
  title: string,
  secret: string,
  copyText: string,
  copied: string,
  copyFailed: string,
) {
  Modal.confirm({
    title,
    content: (
      <div className="flex flex-col gap-2">
        <code className="rounded-tag bg-subtle px-2 py-1 font-mono text-micro break-all">
          {secret}
        </code>
        <Button
          size="mini"
          type="text"
          icon={<IconCopy />}
          onClick={() => {
            navigator.clipboard
              .writeText(secret)
              .then(() => Message.success(copied))
              .catch(() => Message.error(copyFailed));
          }}
        >
          {copyText}
        </Button>
      </div>
    ),
    footer: null,
  });
}

interface EditorState {
  /** `null` = 新建 */
  view: WebhookHookView | null;
  draft: Draft;
  saving: boolean;
  testing: boolean;
  /** 模拟发送用的事件；默认取第一个订阅事件 */
  testEvent: string;
}

function HookEditor({
  state,
  catalog,
  onClose,
  onSaved,
}: {
  state: EditorState;
  catalog: WebhookEventDef[];
  onClose: () => void;
  onSaved: (view: WebhookHookView, secret: string | null) => void;
}) {
  const { t } = useI18n();
  const [stateLocal, setStateLocal] = useState(state);
  // 表单要读写本地 state：直接用 props 里的 draft 的话，输入框永远回显初值
  const { view, draft } = stateLocal;
  /** 哪些事件展开了变量表（只有选中的事件才看得到变量） */
  const [showVars, setShowVars] = useState<Record<string, boolean>>({});

  const update = (patch: Partial<Draft>) =>
    setStateLocal((prev) => ({ ...prev, draft: { ...prev.draft, ...patch } }));

  const cooldownHint = suggestedCooldown(draft.events, catalog);
  const variables = useMemo(() => mergedVariables(draft.events, catalog), [draft.events, catalog]);

  const eventsDirty = draft.events.length === 0;
  // 名称不限制字符集（中文、空格都行），只挡空名与超长名
  const nameInvalid = draft.name.trim().length === 0 || [...draft.name.trim()].length > 128;

  /** 复制一个上下文变量到剪贴板 */
  const copyVariable = (name: string) => {
    navigator.clipboard
      .writeText(variableToken(name))
      .then(() => Message.success(t("webhookHooks.variableCopied")))
      .catch(() => Message.error(t("webhookHooks.copyFailed")));
  };

  /** 把变量占位符追加到请求体模板末尾 */
  const insertVariable = (name: string) => {
    update({ body: `${draft.body}${variableToken(name)}` });
  };

  /** 选中事件才允许看它的变量；取消选中即收起 */
  const toggleEvent = (key: string, checked: boolean) => {
    const next = checked ? [...draft.events, key] : draft.events.filter((item) => item !== key);
    update({ events: next });
    setShowVars((prev) => ({ ...prev, [key]: checked }));
    setStateLocal((prev) => ({
      ...prev,
      testEvent: checked && !prev.testEvent ? key : prev.testEvent === key ? "" : prev.testEvent,
    }));
  };

  const save = async () => {
    if (eventsDirty) {
      Message.warning(t("webhookHooks.eventsRequired"));
      return;
    }
    if (nameInvalid) {
      Message.warning(t("webhookHooks.nameInvalid"));
      return;
    }
    setStateLocal((prev) => ({ ...prev, saving: true }));
    try {
      if (view === null) {
        const created = await postJson<WebhookHookView & { secret: string }>(
          `${API_PREFIX}/webhook-hooks`,
          draftToCreate(draft),
        );
        const { secret, ...saved } = created;
        onSaved(saved, secret);
        showSecret(
          t("webhookHooks.created"),
          secret,
          t("webhookHooks.copy"),
          t("webhookHooks.copied"),
          t("webhookHooks.copyFailed"),
        );
      } else {
        const saved = await putJson<WebhookHookView>(
          `${API_PREFIX}/webhook-hooks/${encodeURIComponent(view.id)}`,
          draftToUpdate(draft, view.disabledAt !== null),
        );
        onSaved(saved, null);
      }
      onClose();
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setStateLocal((prev) => ({ ...prev, saving: false }));
    }
  };

  /** 抽屉里模拟发送：用选中的订阅事件，要求已保存（编辑态） */
  const sendTest = async (): Promise<string | null> => {
    if (view === null) return null;
    const event = stateLocal.testEvent || view.events[0];
    if (!event) return null;
    setStateLocal((prev) => ({ ...prev, testing: true }));
    try {
      const result = await postJson<{
        ok: boolean;
        error: string | null;
        httpCode: number | null;
        missingVars: string[];
        command: string;
      }>(`${API_PREFIX}/webhook-hooks/${encodeURIComponent(view.id)}/test`, { event });
      if (result.missingVars.length > 0) {
        Message.warning(t("webhookHooks.missingVars", { vars: result.missingVars.join(", ") }));
      }
      if (result.ok) {
        Message.success(t("webhookHooks.testOk"));
      } else {
        const detail = result.httpCode
          ? t("webhookHooks.testFailedWithCode", {
              error: result.error ?? "",
              code: result.httpCode,
            })
          : t("webhookHooks.testFailed", { error: result.error ?? "" });
        Message.warning(detail);
      }
      return result.command;
    } catch (err) {
      Message.error(errorMessage(err));
      return null;
    } finally {
      setStateLocal((prev) => ({ ...prev, testing: false }));
    }
  };

  const copyCommand = async () => {
    const command = await sendTest();
    if (command === null) return;
    try {
      await navigator.clipboard.writeText(command);
      Message.success(t("webhookHooks.copied"));
    } catch {
      Message.error(t("webhookHooks.copyFailed"));
    }
  };

  return (
    <Drawer
      visible
      onCancel={onClose}
      title={view === null ? t("webhookHooks.createTitle") : t("webhookHooks.editTitle")}
      width={720}
      footer={
        <div className="flex items-center gap-2">
          <Button
            type="primary"
            loading={stateLocal.saving}
            icon={<IconThunderbolt />}
            onClick={() => void save()}
          >
            {t("webhookHooks.save")}
          </Button>
          {view !== null ? (
            <>
              <Select
                size="small"
                value={stateLocal.testEvent || view.events[0]}
                disabled={view.events.length === 0}
                aria-label={t("webhookHooks.testEvent")}
                style={{ width: 160 }}
                options={view.events.map((event) => ({ label: event, value: event }))}
                onChange={(next: string) => setStateLocal((prev) => ({ ...prev, testEvent: next }))}
              />
              <Button
                loading={stateLocal.testing}
                icon={<IconSend />}
                onClick={() => void sendTest()}
              >
                {t("webhookHooks.test")}
              </Button>
              <Button
                loading={stateLocal.testing}
                icon={<IconCopy />}
                onClick={() => void copyCommand()}
              >
                {t("webhookHooks.copyCommand")}
              </Button>
            </>
          ) : null}
        </div>
      }
    >
      <div className="flex flex-col gap-5">
        {/* ① 订阅 */}
        <section className="flex flex-col gap-3">
          <div>
            <span className="mb-1 block text-meta font-medium text-ink-2">
              {t("webhookHooks.name")}
            </span>
            <Input
              value={draft.name}
              disabled={stateLocal.saving}
              placeholder="ops-alert"
              aria-label={t("webhookHooks.name")}
              status={nameInvalid ? "error" : undefined}
              onChange={(next) => update({ name: next })}
            />
            <span className="mt-1 block text-micro text-ink-3">{t("webhookHooks.nameHint")}</span>
          </div>

          <div>
            <span className="mb-1 block text-meta font-medium text-ink-2">
              {t("webhookHooks.events")}
            </span>
            <div className="flex max-h-64 flex-col gap-1 overflow-y-auto pr-1">
              {catalog.map((def) => {
                const checked = draft.events.includes(def.key);
                const varsOpen = checked && showVars[def.key] === true;
                return (
                  <div
                    key={def.key}
                    className={`rounded-control border px-3 py-2 ${
                      checked ? "border-primary bg-primary-1" : "border-line bg-panel"
                    }`}
                  >
                    <div className="flex items-center gap-2">
                      <Switch
                        size="small"
                        checked={checked}
                        disabled={stateLocal.saving}
                        aria-label={def.key}
                        onChange={(next) => toggleEvent(def.key, next)}
                      />
                      <span className="text-meta font-medium text-ink-1">{def.name}</span>
                      <span className="font-mono text-micro text-ink-3">{def.key}</span>
                      {checked ? (
                        <Button
                          size="mini"
                          type="text"
                          className="ml-auto"
                          aria-label={t("webhookHooks.variables")}
                          onClick={() =>
                            setShowVars((prev) => ({ ...prev, [def.key]: !prev[def.key] }))
                          }
                        >
                          {varsOpen
                            ? t("webhookHooks.variables.hide")
                            : t("webhookHooks.variables.show")}
                        </Button>
                      ) : null}
                    </div>
                    {checked ? (
                      <div className="mt-1 pl-6">
                        <p className="text-micro text-ink-3">{def.description}</p>
                        {varsOpen && def.variables.length > 0 ? (
                          <table className="mt-2 w-full border-collapse text-left text-micro">
                            <thead>
                              <tr className="text-ink-3">
                                <th className="py-0.5 pr-2 font-normal">
                                  {t("webhookHooks.variableColumn")}
                                </th>
                                <th className="py-0.5 font-normal">
                                  {t("webhookHooks.variableDescColumn")}
                                </th>
                              </tr>
                            </thead>
                            <tbody>
                              {def.variables.map((variable) => (
                                <tr key={variable.name} className="align-top">
                                  <td className="py-0.5 pr-2">
                                    <Button
                                      size="mini"
                                      type="text"
                                      className="px-1! font-mono"
                                      aria-label={variableToken(variable.name)}
                                      onClick={() => copyVariable(variable.name)}
                                    >
                                      {variableToken(variable.name)}
                                    </Button>
                                  </td>
                                  <td className="py-1 text-ink-2">{variable.description}</td>
                                </tr>
                              ))}
                            </tbody>
                          </table>
                        ) : null}
                      </div>
                    ) : null}
                  </div>
                );
              })}
            </div>
          </div>
        </section>

        {/* ② 目标 */}
        <section className="flex flex-col gap-3">
          <span className="text-meta font-medium text-ink-2">{t("webhookHooks.target")}</span>
          <div className="flex flex-wrap items-center gap-3">
            <Select
              value={draft.method}
              disabled={stateLocal.saving}
              aria-label={t("webhookHooks.method")}
              style={{ width: 110 }}
              options={METHODS.map((method) => ({ label: method, value: method }))}
              onChange={(next: string) => update({ method: next })}
            />
            <Input
              value={draft.url}
              disabled={stateLocal.saving}
              placeholder="https://"
              aria-label={t("webhookHooks.url")}
              className="min-w-60 flex-1"
              onChange={(next) => update({ url: next })}
            />
          </div>
          <p className="-mt-1 text-micro text-ink-3">{t("webhookHooks.urlHint")}</p>
          <p className="text-micro text-ink-3">{t("webhookHooks.commandHint")}</p>

          <div>
            <div className="mb-1 flex items-center justify-between">
              <span className="text-meta text-ink-2">{t("webhookHooks.headers")}</span>
              <Button
                size="mini"
                type="text"
                disabled={stateLocal.saving}
                onClick={() =>
                  update({
                    headers: [...draft.headers, { id: nextHeaderId(), name: "", value: "" }],
                  })
                }
              >
                {t("webhookHooks.addHeader")}
              </Button>
            </div>
            {draft.headers.length === 0 ? (
              <p className="text-micro text-ink-3">{t("webhookHooks.headersEmpty")}</p>
            ) : (
              <div className="flex flex-col gap-2">
                {draft.headers.map((header, index) => (
                  <div key={header.id} className="flex items-center gap-2">
                    <Input
                      value={header.name}
                      disabled={stateLocal.saving}
                      placeholder="Header-Name"
                      aria-label={t("webhookHooks.headerName")}
                      style={{ width: 180 }}
                      onChange={(next) =>
                        update({
                          headers: draft.headers.map((item, i) =>
                            i === index ? { ...item, name: next } : item,
                          ),
                        })
                      }
                    />
                    <Input
                      value={header.value}
                      disabled={stateLocal.saving}
                      placeholder="value"
                      aria-label={t("webhookHooks.headerValue")}
                      className="min-w-32 flex-1"
                      onChange={(next) =>
                        update({
                          headers: draft.headers.map((item, i) =>
                            i === index ? { ...item, value: next } : item,
                          ),
                        })
                      }
                    />
                    <Button
                      size="mini"
                      type="text"
                      status="danger"
                      disabled={stateLocal.saving}
                      aria-label={t("webhookHooks.removeHeader")}
                      onClick={() =>
                        update({ headers: draft.headers.filter((_, i) => i !== index) })
                      }
                    >
                      ×
                    </Button>
                  </div>
                ))}
              </div>
            )}
          </div>
        </section>

        {/* ③ 高级 */}
        <section>
          <Collapse
            defaultActiveKey={[]}
            expandIconPosition="right"
            className="rounded-control border border-line"
          >
            <Collapse.Item header={t("webhookHooks.advanced")} name="advanced">
              <div className="flex flex-col gap-3">
                <div className="flex flex-wrap items-center gap-x-6 gap-y-2">
                  <span className="flex items-center gap-2 text-meta text-ink-2">
                    <Switch
                      size="small"
                      checked={draft.followRedirects}
                      disabled={stateLocal.saving}
                      aria-label={t("webhookHooks.followRedirects")}
                      onChange={(checked) => update({ followRedirects: checked })}
                    />
                    {t("webhookHooks.followRedirects")}
                  </span>
                  {draft.followRedirects ? (
                    <span className="flex items-center gap-2 text-meta text-ink-2">
                      {t("webhookHooks.maxRedirects")}
                      <InputNumber
                        size="small"
                        min={0}
                        max={20}
                        value={draft.maxRedirects}
                        disabled={stateLocal.saving}
                        aria-label={t("webhookHooks.maxRedirects")}
                        style={{ width: 90 }}
                        onChange={(next) => update({ maxRedirects: Number(next ?? 0) })}
                      />
                    </span>
                  ) : null}
                  <span className="flex items-center gap-2 text-meta text-ink-2">
                    {t("webhookHooks.cooldown")}
                    <InputNumber
                      size="small"
                      min={0}
                      max={86400}
                      value={draft.cooldownSecs ?? undefined}
                      placeholder={cooldownHint !== null ? String(cooldownHint) : undefined}
                      disabled={stateLocal.saving}
                      aria-label={t("webhookHooks.cooldown")}
                      style={{ width: 110 }}
                      onChange={(next) =>
                        update({ cooldownSecs: next === undefined ? null : Number(next) })
                      }
                    />
                  </span>
                </div>
                <p className="text-micro text-ink-3">{t("webhookHooks.cooldownHint")}</p>

                {draft.method !== "GET" ? (
                  <div>
                    <span className="mb-1 block text-meta text-ink-2">
                      {t("webhookHooks.body")}
                    </span>
                    <Input.TextArea
                      value={draft.body}
                      rows={3}
                      disabled={stateLocal.saving}
                      placeholder={t("webhookHooks.bodyPlaceholder")}
                      aria-label={t("webhookHooks.body")}
                      onChange={(next) => update({ body: next })}
                    />
                    {variables.length > 0 ? (
                      <div className="mt-2 flex flex-wrap items-center gap-2">
                        <span className="text-micro text-ink-3">
                          {t("webhookHooks.insertVariable")}
                        </span>
                        {variables.map((variable) => (
                          <Button
                            key={variable.name}
                            size="mini"
                            type="text"
                            className="font-mono"
                            aria-label={variableToken(variable.name)}
                            onClick={() => insertVariable(variable.name)}
                          >
                            {variableToken(variable.name)}
                          </Button>
                        ))}
                      </div>
                    ) : null}
                  </div>
                ) : null}
              </div>
            </Collapse.Item>
          </Collapse>
        </section>
      </div>
    </Drawer>
  );
}

/** 投递状态标签 */
function deliveryTag(
  delivery: WebhookDeliveryView | null | undefined,
  t: (key: MessageKey) => string,
) {
  if (!delivery) {
    return (
      <Tag size="small" color="gray">
        {t("webhookHooks.delivery.none")}
      </Tag>
    );
  }
  if (delivery.status === "delivered") {
    return (
      <Tag size="small" color="arcogreen">
        {t("webhookHooks.delivery.delivered")}
      </Tag>
    );
  }
  if (delivery.status === "failed") {
    return (
      <Tag size="small" color="red">
        {t("webhookHooks.delivery.failed")}
        {delivery.httpCode ? ` ${delivery.httpCode}` : ""}
      </Tag>
    );
  }
  return (
    <Tag size="small" color="orange">
      {t("webhookHooks.delivery.pending")}
    </Tag>
  );
}

export default function WebhookHooksSection() {
  const { language, t } = useI18n();
  const permissions = useRuntimeStore((state) => state.permissions);
  const canWrite = canSystem(permissions, "webhook_hook", "write");

  const [hooks, setHooks] = useState<WebhookHookView[] | null>(null);
  const [catalog, setCatalog] = useState<WebhookEventDef[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [editor, setEditor] = useState<EditorState | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  /** 展开了投递记录的 hook */
  const [expandedId, setExpandedId] = useState<string | null>(null);
  const [deliveries, setDeliveries] = useState<Record<string, WebhookDeliveryView[]>>({});

  const load = useCallback(async () => {
    setError(null);
    try {
      const payload = await getJson<{ hooks: WebhookHookView[]; events: WebhookEventDef[] }>(
        `${API_PREFIX}/webhook-hooks`,
      );
      setHooks(payload.hooks);
      setCatalog(payload.events);
    } catch (err) {
      setError(errorMessage(err));
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const replaceHook = (view: WebhookHookView) =>
    setHooks((prev) => prev?.map((item) => (item.id === view.id ? view : item)) ?? prev);

  /** 启用开关走独立端点：不回传配置，配置坏了也不会被抹掉 */
  const toggleEnabled = async (view: WebhookHookView, enabled: boolean) => {
    setBusyId(view.id);
    try {
      const saved = await postJson<WebhookHookView>(
        `${API_PREFIX}/webhook-hooks/${encodeURIComponent(view.id)}/state`,
        { disabled: !enabled },
      );
      replaceHook(saved);
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setBusyId(null);
    }
  };

  /** 行级模拟发送：订阅多个事件时下拉选一个 */
  const sendTest = async (view: WebhookHookView, event: string): Promise<string | null> => {
    setBusyId(view.id);
    try {
      const result = await postJson<{
        ok: boolean;
        error: string | null;
        httpCode: number | null;
        missingVars: string[];
        command: string;
      }>(`${API_PREFIX}/webhook-hooks/${encodeURIComponent(view.id)}/test`, { event });
      if (result.missingVars.length > 0) {
        Message.warning(t("webhookHooks.missingVars", { vars: result.missingVars.join(", ") }));
      }
      if (result.ok) {
        Message.success(t("webhookHooks.testOk"));
      } else {
        const detail = result.httpCode
          ? t("webhookHooks.testFailedWithCode", {
              error: result.error ?? "",
              code: result.httpCode,
            })
          : t("webhookHooks.testFailed", { error: result.error ?? "" });
        Message.warning(detail);
      }
      return result.command;
    } catch (err) {
      Message.error(errorMessage(err));
      return null;
    } finally {
      setBusyId(null);
    }
  };

  const copyCommand = async (view: WebhookHookView, event: string) => {
    const command = await sendTest(view, event);
    if (command === null) return;
    try {
      await navigator.clipboard.writeText(command);
      Message.success(t("webhookHooks.copied"));
    } catch {
      Message.error(t("webhookHooks.copyFailed"));
    }
  };

  const rotateSecret = async (view: WebhookHookView) => {
    setBusyId(view.id);
    try {
      const result = await postJson<{ secret: string }>(
        `${API_PREFIX}/webhook-hooks/${encodeURIComponent(view.id)}/secret`,
        null,
      );
      showSecret(
        t("webhookHooks.rotated"),
        result.secret,
        t("webhookHooks.copy"),
        t("webhookHooks.copied"),
        t("webhookHooks.copyFailed"),
      );
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setBusyId(null);
    }
  };

  const removeHook = async (view: WebhookHookView) => {
    setBusyId(view.id);
    try {
      await deleteJson(`${API_PREFIX}/webhook-hooks/${encodeURIComponent(view.id)}`);
      setHooks((prev) => prev?.filter((item) => item.id !== view.id) ?? prev);
      Message.success(t("webhookHooks.deleted"));
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setBusyId(null);
    }
  };

  /** 展开/收起投递历史 */
  const toggleDeliveries = async (view: WebhookHookView) => {
    if (expandedId === view.id) {
      setExpandedId(null);
      return;
    }
    setExpandedId(view.id);
    try {
      const payload = await getJson<{ deliveries: WebhookDeliveryView[] }>(
        `${API_PREFIX}/webhook-hooks/${encodeURIComponent(view.id)}/deliveries?limit=20`,
      );
      setDeliveries((prev) => ({ ...prev, [view.id]: payload.deliveries }));
    } catch (err) {
      Message.error(errorMessage(err));
    }
  };

  /** 手动重投一条失败的投递 */
  const retryDelivery = async (view: WebhookHookView, delivery: WebhookDeliveryView) => {
    setBusyId(view.id);
    try {
      await postJson(
        `${API_PREFIX}/webhook-hooks/${encodeURIComponent(view.id)}/deliveries/${encodeURIComponent(
          delivery.id,
        )}/retry`,
        null,
      );
      Message.success(t("webhookHooks.retried"));
      const payload = await getJson<{ deliveries: WebhookDeliveryView[] }>(
        `${API_PREFIX}/webhook-hooks/${encodeURIComponent(view.id)}/deliveries?limit=20`,
      );
      setDeliveries((prev) => ({ ...prev, [view.id]: payload.deliveries }));
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setBusyId(null);
    }
  };

  if (error && hooks === null) {
    return (
      <div className="rounded-panel border border-line bg-panel p-8 shadow-[inset_3px_0_0_var(--tone-danger)]">
        <p className="text-meta text-ink-2">{error}</p>
      </div>
    );
  }

  if (hooks === null) {
    return (
      <div className="rounded-panel border border-line bg-panel">
        <div aria-hidden className="flex flex-col gap-3 p-5">
          <span className="h-4 w-40 rounded-tag bg-subtle" />
          <span className="h-3 w-72 rounded-tag bg-subtle" />
          <span className="h-3 w-64 rounded-tag bg-subtle" />
        </div>
      </div>
    );
  }

  const deliveryColumns = [
    {
      title: t("webhookHooks.deliveries.time"),
      dataIndex: "createdAt",
      render: (_: unknown, record: WebhookDeliveryView) => (
        <span className="font-mono text-micro">{formatTime(record.createdAt, language)}</span>
      ),
    },
    {
      title: t("webhookHooks.deliveries.event"),
      dataIndex: "event",
      render: (_: unknown, record: WebhookDeliveryView) => (
        <span className="font-mono text-micro">{record.event}</span>
      ),
    },
    {
      title: t("webhookHooks.deliveries.status"),
      dataIndex: "status",
      render: (_: unknown, record: WebhookDeliveryView) => deliveryTag(record, t),
    },
    {
      title: t("webhookHooks.deliveries.httpCode"),
      dataIndex: "httpCode",
      render: (_: unknown, record: WebhookDeliveryView) =>
        record.httpCode ? (
          <span className="font-mono text-micro">{record.httpCode}</span>
        ) : (
          <span className="text-micro text-ink-3">—</span>
        ),
    },
    {
      title: t("webhookHooks.deliveries.error"),
      dataIndex: "lastError",
      render: (_: unknown, record: WebhookDeliveryView) => (
        <span className="text-micro text-ink-2">{record.lastError ?? "—"}</span>
      ),
    },
    {
      title: t("webhookHooks.deliveries.attempts"),
      dataIndex: "attempts",
      render: (_: unknown, record: WebhookDeliveryView) => (
        <span className="font-mono text-micro">
          {record.attempts}
          {record.occurrences > 1 ? ` / ${record.occurrences}` : ""}
        </span>
      ),
    },
    {
      title: "",
      dataIndex: "id",
      render: (_: unknown, record: WebhookDeliveryView) =>
        record.status === "delivered" ? null : (
          <Button
            size="mini"
            type="text"
            icon={<IconRefresh />}
            aria-label={t("webhookHooks.retry")}
            onClick={() => {
              const hook = hooks.find((item) => item.id === expandedId);
              if (hook) void retryDelivery(hook, record);
            }}
          >
            {t("webhookHooks.retry")}
          </Button>
        ),
    },
  ];

  return (
    <div className="flex flex-col gap-4">
      {canWrite ? (
        <div className="flex items-center justify-end">
          <Button
            type="primary"
            size="small"
            icon={<IconPlus />}
            onClick={() =>
              setEditor({
                view: null,
                draft: emptyDraft(),
                saving: false,
                testing: false,
                testEvent: "",
              })
            }
          >
            {t("webhookHooks.create")}
          </Button>
        </div>
      ) : (
        <div role="status" className="rounded-control bg-subtle px-3 py-2 text-meta text-ink-2">
          {language === "zh-CN"
            ? "当前账号没有修改 Webhook 的权限，以下内容仅供查看。"
            : "You do not have permission to modify webhooks. The following is read-only."}
        </div>
      )}

      {hooks.length === 0 ? (
        <div className="rounded-panel border border-line bg-panel p-8 text-center text-meta text-ink-3">
          {t("webhookHooks.empty")}
        </div>
      ) : (
        <div className="flex flex-col gap-3">
          {hooks.map((hook) => {
            const enabled = hook.disabledAt === null;
            const busy = busyId === hook.id;
            const expanded = expandedId === hook.id;
            const records = deliveries[hook.id];
            return (
              <section key={hook.id} className="rounded-panel border border-line bg-panel">
                <div className="flex flex-wrap items-center gap-x-4 gap-y-2 px-5 py-3">
                  <div className="min-w-0 flex-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-body font-medium text-ink-1">{hook.name}</span>
                      {hook.events.map((event) => (
                        <Tag key={event} size="small" color="arcoblue" className="font-mono">
                          {event}
                        </Tag>
                      ))}
                      {hook.config.parseError ? (
                        <Tooltip content={hook.config.parseError}>
                          <Tag size="small" color="red">
                            {t("webhookHooks.parseError")}
                          </Tag>
                        </Tooltip>
                      ) : null}
                      {!enabled ? (
                        <Tag size="small" color="gray">
                          {t("webhookHooks.disabled")}
                        </Tag>
                      ) : null}
                    </div>
                    <div className="mt-1 flex flex-wrap items-center gap-x-4 gap-y-1 text-micro text-ink-3">
                      {hook.config.url ? (
                        <span className="font-mono">{hook.config.url}</span>
                      ) : (
                        <span>{t("webhookHooks.urlMissing")}</span>
                      )}
                      {hook.lastTriggeredAt ? (
                        <span>
                          {t("webhookHooks.lastTriggered", {
                            time: formatTime(hook.lastTriggeredAt, language),
                          })}
                        </span>
                      ) : (
                        <span>{t("webhookHooks.neverTriggered")}</span>
                      )}
                      <span className="flex items-center gap-1">
                        {t("webhookHooks.lastDelivery")}
                        {deliveryTag(hook.lastDelivery, t)}
                      </span>
                    </div>
                    {!enabled ? (
                      <p className="mt-1 text-micro text-ink-3">{t("webhookHooks.disabledHint")}</p>
                    ) : null}
                  </div>

                  <div className="flex shrink-0 items-center gap-2">
                    <Switch
                      checked={enabled}
                      loading={busy}
                      disabled={!canWrite}
                      aria-label={hook.name}
                      onChange={(checked) => void toggleEnabled(hook, checked)}
                    />
                    {canWrite ? (
                      <Button
                        size="mini"
                        type="text"
                        icon={<IconEdit />}
                        disabled={busy}
                        aria-label={t("webhookHooks.edit")}
                        onClick={() =>
                          setEditor({
                            view: hook,
                            draft: toDraft(hook),
                            saving: false,
                            testing: false,
                            testEvent: hook.events[0] ?? "",
                          })
                        }
                      >
                        {t("webhookHooks.edit")}
                      </Button>
                    ) : null}
                    <Dropdown
                      droplist={
                        <div className="flex flex-col p-1">
                          {hook.events.map((event) => (
                            <Button
                              key={event}
                              size="mini"
                              type="text"
                              className="justify-start"
                              onClick={() => void sendTest(hook, event)}
                            >
                              <span className="font-mono">{event}</span>
                            </Button>
                          ))}
                        </div>
                      }
                    >
                      <Button size="mini" type="text" loading={busy} icon={<IconSend />}>
                        {t("webhookHooks.test")}
                      </Button>
                    </Dropdown>
                    <Button
                      size="mini"
                      type="text"
                      loading={busy}
                      disabled={hook.events.length === 0}
                      icon={<IconCopy />}
                      aria-label={t("webhookHooks.copyCommand")}
                      onClick={() => void copyCommand(hook, hook.events[0] ?? "")}
                    />
                    {canWrite ? (
                      <>
                        <Popconfirm
                          title={t("webhookHooks.rotateConfirm")}
                          onOk={() => void rotateSecret(hook)}
                        >
                          <Button
                            size="mini"
                            type="text"
                            loading={busy}
                            icon={<IconRefresh />}
                            aria-label={t("webhookHooks.rotate")}
                          />
                        </Popconfirm>
                        <Popconfirm
                          title={t("webhookHooks.deleteConfirm")}
                          onOk={() => void removeHook(hook)}
                        >
                          <Button
                            size="mini"
                            type="text"
                            status="danger"
                            loading={busy}
                            aria-label={t("webhookHooks.delete")}
                          >
                            {t("webhookHooks.delete")}
                          </Button>
                        </Popconfirm>
                      </>
                    ) : null}
                  </div>
                </div>

                <div className="border-t border-line px-5 py-2">
                  <Button
                    size="mini"
                    type="text"
                    loading={busy && expanded}
                    onClick={() => void toggleDeliveries(hook)}
                  >
                    {expanded
                      ? t("webhookHooks.deliveries.hide")
                      : t("webhookHooks.deliveries.show")}
                  </Button>
                </div>

                {expanded ? (
                  <div className="border-t border-line px-5 py-3">
                    {records === undefined ? (
                      <p className="text-meta text-ink-3">{t("webhookHooks.deliveries.loading")}</p>
                    ) : records.length === 0 ? (
                      <p className="text-meta text-ink-3">{t("webhookHooks.deliveries.empty")}</p>
                    ) : (
                      <Table
                        size="small"
                        pagination={false}
                        columns={deliveryColumns}
                        data={records}
                        rowKey="id"
                      />
                    )}
                  </div>
                ) : null}
              </section>
            );
          })}
        </div>
      )}

      {editor !== null ? (
        <HookEditor
          key={editor.view?.id ?? "new"}
          state={editor}
          catalog={catalog}
          onClose={() => setEditor(null)}
          onSaved={(view, secret) => {
            if (secret === null) {
              replaceHook(view);
            } else {
              // 新建：补进列表
              setHooks((prev) => [view, ...(prev ?? [])]);
            }
          }}
        />
      ) : null}
    </div>
  );
}
