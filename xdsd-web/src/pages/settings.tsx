/**
 * 系统设置
 *
 * 这一页不硬编码任何字段：`GET /settings` 把「怎么渲染」一起给出来了
 * （`kind` / `control` / `limits` / 双语文案），页面只做三件事——按 `control` 挑控件、
 * 按 `kind` 存值、把服务端的错误原话转给用户。后端加一项设置，只要 `control` 落在
 * 已知的六种里，这里不用改代码。
 *
 * 保存口径：**逐项即时保存**，没有「保存」按钮。设置项都是彼此独立的小开关，
 * 攒一批再提交只会让「到底哪项没存上」变得难查；失败就地回滚到上一次成功的值。
 *
 * 值的变化只认服务端回写：`PUT` 的响应是改完之后的完整 entry，拿它覆盖本地那份，
 * 免得前端自己拼出来的值和服务端落库的值各说各话（例如文本被 trim）。
 */

import {
  Button,
  Input,
  InputNumber,
  Message,
  Radio,
  Select,
  Switch,
  Tabs,
} from "@arco-design/web-react";
import { IconRefresh } from "@arco-design/web-react/icon";
import { useCallback, useEffect, useState } from "react";

import type {
  SettingDef,
  SettingEntry,
  SettingGroup,
  SettingOption,
  SettingsView,
} from "#/bindings";
import CliGrantsSection from "@/components/CliGrantsSection";
import PageShell from "@/components/PageShell";
import WebhookHooksSection from "@/components/WebhookHooksSection";
import type { Language } from "@/i18n";
import { useI18n } from "@/i18n";
import { canSystem } from "@/iam";
import { API_PREFIX } from "@/infra/env";
import { errorMessage, getJson, putJson } from "@/infra/http";
import { loadPublicSettings } from "@/infra/public-settings";
import { onSettingsChanged } from "@/infra/settings-sync";
import { useRuntimeStore } from "@/stores/runtime";

/** `SettingTexts` 的字段名与界面语言不是一套写法，映射一次，别在渲染里散落 */
const TEXTS_FIELD: Record<Language, "zhCn" | "enUs"> = {
  "zh-CN": "zhCn",
  "en-US": "enUs",
};

/** 标题与说明。不可见项本来不写文案，退回键名总比空标题强 */
function describe(def: SettingDef, language: Language): { title: string; desc: string } {
  const texts = def.texts?.[TEXTS_FIELD[language]];
  return { title: texts?.title ?? def.key, desc: texts?.desc ?? "" };
}

function optionLabel(option: SettingOption, language: Language): string {
  return language === "zh-CN" ? option.zhCn : option.enUs;
}

/**
 * 默认值的展示形态。空串、`null` 都不出标签——「默认 空」比不显示更让人困惑。
 * 布尔按键面写法给 `true` / `false`：这里给的是配置值，不是给人读的开关状态。
 */
function formatDefault(value: unknown): string | null {
  if (typeof value === "boolean") return value ? "true" : "false";
  if (typeof value === "number") return String(value);
  if (typeof value === "string" && value.trim()) return value;
  return null;
}

/**
 * 只读项的展示值：枚举翻译成当前语言，其余原样。
 *
 * 只读项没有控件可点，直接把库里的 `system_generated` 印在界面上，等于让运维
 * 去翻文档才知道那是「系统生成」。
 */
function displayValue(def: SettingDef, value: SettingEntry["value"], language: Language): string {
  if (def.kind === "enum" && typeof value === "string") {
    const option = def.limits.options.find((item) => item.value === value);
    if (option) return optionLabel(option, language);
  }
  return asDraft(value);
}

/**
 * 标量值 → 输入框里的字符串。
 *
 * 布尔值不给 `"true"` / `"false"`：文本控件收到布尔值说明后端的 `kind` 与 `control`
 * 不匹配，此时显示空串比显示一个像样的字符串更能暴露问题。
 */
function asDraft(value: SettingEntry["value"]): string {
  if (typeof value === "string") return value;
  if (typeof value === "number") return String(value);
  return "";
}

/** 骨架行：静态、无动画，只表示「这里马上有内容」 */
const SKELETON_ROWS = ["s1", "s2", "s3"] as const;

function SkeletonRows() {
  return (
    <div aria-hidden>
      {SKELETON_ROWS.map((row) => (
        <div
          key={row}
          className="flex items-start justify-between gap-6 border-b border-line-faint px-5 py-4 last:border-b-0"
        >
          <div className="flex flex-col gap-2">
            <span className="h-3.5 w-32 rounded-tag bg-subtle" />
            <span className="h-3 w-64 rounded-tag bg-subtle" />
          </div>
          <span className="h-6 w-28 rounded-control bg-subtle" />
        </div>
      ))}
    </div>
  );
}

/** 未在后端登记分组的项落到这个桶里，不随「组不存在」被默默丢掉 */
const OTHER_GROUP = "__orphans__";

interface Bucket {
  id: string;
  title: string;
  desc: string;
  items: SettingEntry[];
}

/**
 * 按分组切开。
 *
 * 顺序全部来自后端：组按 `groups` 数组的顺序，组内按 `settings` 的相对顺序。
 * 空组不出卡片（后端有测试保证不会定义空组，这里只是不让它变成一张白板）。
 */
function bucketize(
  entries: SettingEntry[],
  groups: SettingGroup[],
  language: Language,
  otherTitle: string,
): Bucket[] {
  const buckets: Bucket[] = [];
  const known = new Set<string>();
  for (const group of groups) {
    known.add(group.id);
    const items = entries.filter((entry) => entry.def.group === group.id);
    if (items.length === 0) continue;
    const texts = group.texts[TEXTS_FIELD[language]];
    buckets.push({ id: group.id, title: texts.title, desc: texts.desc, items });
  }
  const orphans = entries.filter((entry) => !known.has(entry.def.group));
  if (orphans.length > 0) {
    buckets.push({ id: OTHER_GROUP, title: otherTitle, desc: "", items: orphans });
  }
  return buckets;
}

interface RowProps {
  entry: SettingEntry;
  /** 账号没有写权限：控件全部置灰，但仍然展示当前值 */
  locked: boolean;
  language: Language;
  onSaved: (entry: SettingEntry) => void;
}

function SettingRow({ entry, locked, language, onSaved }: RowProps) {
  const { t } = useI18n();
  const { def, value } = entry;
  const { title, desc } = describe(def, language);
  const defaultText = formatDefault(def.default);

  const [pending, setPending] = useState(false);
  const [draft, setDraft] = useState(() => asDraft(value));

  // 保存成功后 value 换成服务端回写的值，输入框跟着对齐
  useEffect(() => {
    setDraft(asDraft(value));
  }, [value]);

  const readOnly = locked || !def.editable;

  const commit = async (next: SettingEntry["value"]) => {
    // 值没变就不发请求：文本框失焦也会走到这里
    if (next === value) return;
    setPending(true);
    try {
      const saved = await putJson<SettingEntry>(
        `${API_PREFIX}/settings/${encodeURIComponent(def.key)}`,
        { value: next },
      );
      onSaved(saved);
      // 服务端可能对值做了规整（例如去掉首尾空白），输入框跟着回写后的值走；
      // 不能只靠下面那个 effect：规整前后是同一个字符串时它不会触发
      setDraft(asDraft(saved.value));
      // 公开项（站名）在 store 里另有一份缓存，改完立刻让侧边栏跟上
      if (def.public) void loadPublicSettings();
    } catch (err) {
      Message.error(errorMessage(err));
      // 失败回到已保存的值：value 没变，上面那个 effect 不会触发，得手动回滚
      setDraft(asDraft(value));
    } finally {
      setPending(false);
    }
  };

  /** 文本 / 数字控件在失焦或回车时提交，不逐字符发请求 */
  const commitDraft = () => {
    if (def.kind === "int") {
      const text = draft.trim();
      const parsed = Number(text);
      if (!text || !Number.isInteger(parsed)) {
        Message.error(t("system.intInvalid"));
        setDraft(asDraft(value));
        return;
      }
      void commit(parsed);
      return;
    }
    if (def.required && !draft.trim()) {
      Message.error(t("system.requiredInvalid"));
      setDraft(asDraft(value));
      return;
    }
    void commit(draft);
  };

  const control = (() => {
    if (readOnly) {
      // 只读项不给禁用控件：灰掉的输入框看起来像「坏了」，给值 + 一个标签更直白
      const shown = displayValue(def, value, language);
      return (
        <span className="inline-flex items-center gap-2 text-meta text-ink-2">
          {shown ? <span className="font-mono break-all">{shown}</span> : null}
          <span className="inline-flex h-5 items-center rounded-tag bg-idle-soft px-1.5 text-micro text-ink-1">
            {t("system.readonly")}
          </span>
        </span>
      );
    }

    switch (def.control) {
      case "switch":
        return (
          <Switch
            checked={value === true}
            loading={pending}
            disabled={pending}
            aria-label={title}
            onChange={(checked) => void commit(checked)}
          />
        );
      case "select":
        return (
          <Select
            value={typeof value === "string" ? value : undefined}
            loading={pending}
            disabled={pending}
            aria-label={title}
            style={{ width: 240 }}
            options={def.limits.options.map((option) => ({
              label: optionLabel(option, language),
              value: option.value,
            }))}
            onChange={(next: string) => void commit(next)}
          />
        );
      case "radio":
        return (
          <Radio.Group
            value={typeof value === "string" ? value : undefined}
            disabled={pending}
            aria-label={title}
            onChange={(next) => void commit(next)}
          >
            {def.limits.options.map((option) => (
              <Radio key={option.value} value={option.value}>
                {optionLabel(option, language)}
              </Radio>
            ))}
          </Radio.Group>
        );
      case "number":
        return (
          <InputNumber
            value={draft === "" ? undefined : Number(draft)}
            min={def.limits.min ?? undefined}
            max={def.limits.max ?? undefined}
            disabled={pending}
            aria-label={title}
            style={{ width: 160 }}
            onChange={(next) => setDraft(next === undefined ? "" : String(next))}
            onBlur={commitDraft}
            onKeyDown={(event) => {
              // InputNumber 没有 onPressEnter，回车要自己判；
              // 它把事件标成 DOM `Event`，运行时给的其实是带 `key` 的键盘事件
              if ((event as unknown as KeyboardEvent).key === "Enter") commitDraft();
            }}
          />
        );
      case "textarea":
        return (
          <Input.TextArea
            value={draft}
            rows={3}
            disabled={pending}
            aria-label={title}
            maxLength={def.limits.maxLength ?? undefined}
            style={{ width: 320 }}
            onChange={(next) => setDraft(next)}
            onBlur={commitDraft}
          />
        );
      case "text":
        return (
          <Input
            value={draft}
            disabled={pending}
            aria-label={title}
            maxLength={def.limits.maxLength ?? undefined}
            style={{ width: 280 }}
            onChange={(next) => setDraft(next)}
            onBlur={commitDraft}
            onPressEnter={commitDraft}
          />
        );
    }
  })();

  return (
    <div className="flex items-start justify-between gap-6 px-5 py-4">
      <div className="min-w-0">
        <div className="flex items-center gap-2">
          <span className="text-body font-medium text-ink-1">{title}</span>
          {defaultText ? (
            <span className="inline-flex h-5 max-w-55 items-center rounded-tag bg-subtle px-1.5 font-mono text-micro text-ink-3">
              <span className="truncate">{t("system.defaultTag", { value: defaultText })}</span>
            </span>
          ) : null}
        </div>
        {desc ? (
          // 说明里可能有换行（例如「变更窗口」的分步解释），保留它
          <p className="mt-1 max-w-[64ch] whitespace-pre-line text-meta text-ink-3">{desc}</p>
        ) : null}
      </div>
      <div className="shrink-0">{control}</div>
    </div>
  );
}

export default function SystemSettingsPage() {
  const { t, language } = useI18n();
  const permissions = useRuntimeStore((state) => state.permissions);
  const canWrite = canSystem(permissions, "settings", "write");

  const [entries, setEntries] = useState<SettingEntry[] | null>(null);
  const [groups, setGroups] = useState<SettingGroup[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const [refreshing, setRefreshing] = useState(false);

  const load = useCallback(async () => {
    setError(null);
    try {
      const payload = await getJson<SettingsView>(`${API_PREFIX}/settings`);
      setEntries(payload.settings);
      // 老版本控制面不下发 groups：整体落进「其他」，页面照常可用而不是白屏
      setGroups(payload.groups ?? []);
    } catch (err) {
      // 已经有列表时不清空：刷新失败不该让整页变成错误面板
      setError(errorMessage(err));
    } finally {
      setLoading(false);
      setRefreshing(false);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  /**
   * 别的端改了设置：全局同步层（`infra/settings-sync`）收到服务端信号后通知这里重读。
   *
   * 不合并进 `load`：手动刷新要显示 loading 态（`refreshing`），而被动重读应该
   * 悄悄换掉内容——别人的操作不该让本页闪一下进度圈。
   */
  useEffect(() => onSettingsChanged(() => void load()), [load]);

  const refresh = () => {
    setRefreshing(true);
    void load();
  };

  const patch = (saved: SettingEntry) => {
    setEntries(
      (prev) => prev?.map((item) => (item.def.key === saved.def.key ? saved : item)) ?? null,
    );
  };

  const initialLoading = loading && entries === null && !error;

  return (
    <PageShell
      title={t("system.title")}
      description={t("system.description")}
      actions={
        <Button
          icon={<IconRefresh />}
          size="small"
          aria-label={t("common.refresh")}
          loading={refreshing}
          onClick={refresh}
        />
      }
    >
      {/*
        键值设置与 Webhook 是两类东西：前者是「控制面自己的开关」（键值、即时保存），
        后者是「事件往哪投」（按 hook 定义渲染卡片、表单化编辑）。共用一个菜单但
        分 tab，不拆成两个路由——它们的权限面不同（settings / webhook_hook），
        tab 内容自己按权限渲染，入口始终可见。
      */}
      <Tabs type="line" size="small">
        <Tabs.TabPane key="general" title={t("system.tab.general")}>
          {canWrite ? null : (
            <div
              role="status"
              className="mb-4 rounded-control bg-subtle px-3 py-2 text-meta text-ink-2"
            >
              {t("system.readonlyHint")}
            </div>
          )}

          {/* 已经有内容时刷新失败：只在顶部挂一条提示，列表原样留着 */}
          {error && entries !== null ? (
            <div
              role="status"
              className="flex h-8 items-center justify-between gap-3 rounded-control bg-subtle px-3 text-meta text-ink-1 shadow-[inset_3px_0_0_var(--tone-danger)]"
            >
              <span className="truncate">{error}</span>
              <Button
                className="ghost-btn"
                type="text"
                size="small"
                onClick={refresh}
                loading={refreshing}
              >
                {t("common.retry")}
              </Button>
            </div>
          ) : null}

          {error && entries === null ? (
            <div className="rounded-panel border border-line bg-panel p-8 shadow-[inset_3px_0_0_var(--tone-danger)]">
              <h2 className="title-section text-ink-1">{t("system.error.title")}</h2>
              <p className="mt-1 max-w-130 truncate text-meta text-ink-2" title={error}>
                {error}
              </p>
              <Button className="mt-3" size="small" onClick={refresh} loading={refreshing}>
                {t("common.retry")}
              </Button>
            </div>
          ) : null}

          {initialLoading ? (
            <div className="rounded-panel border border-line bg-panel">
              <SkeletonRows />
            </div>
          ) : null}

          {entries && entries.length > 0 ? (
            <div className="flex flex-col gap-4">
              {bucketize(entries, groups, language, t("system.group.other")).map((bucket) => (
                <section key={bucket.id} className="rounded-panel border border-line bg-panel">
                  <header className="border-b border-line-faint px-5 py-3">
                    <h2 className="title-section text-ink-1">{bucket.title}</h2>
                    {bucket.desc ? (
                      <p className="mt-1 text-meta text-ink-3">{bucket.desc}</p>
                    ) : null}
                  </header>
                  <div className="divide-y divide-line-faint">
                    {bucket.items.map((entry) => (
                      <SettingRow
                        key={entry.def.key}
                        entry={entry}
                        locked={!canWrite}
                        language={language}
                        onSaved={patch}
                      />
                    ))}
                  </div>
                </section>
              ))}
            </div>
          ) : null}

          {entries && entries.length === 0 ? (
            <div className="rounded-panel border border-line bg-panel p-8 text-center">
              <p className="text-meta text-ink-2">{t("system.empty")}</p>
            </div>
          ) : null}

          {/*
            CLI 通道授权：给「机器」发凭据，与上面那些键值设置不是一类东西，
            所以是独立区块而不是又一条设置项。它自己按 `cli_grant` 判权限，
            读不到就整块不渲染。
          */}
          <CliGrantsSection />
        </Tabs.TabPane>
        <Tabs.TabPane key="webhooks" title={t("system.tab.webhooks")}>
          <WebhookHooksSection />
        </Tabs.TabPane>
      </Tabs>
    </PageShell>
  );
}
