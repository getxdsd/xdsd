/**
 * 策略模板与字段速查
 *
 * 策略 YAML 是**严格校验**的（`deny_unknown_fields`，`match` 四选一互斥），写错一个
 * 字段名或混用两种匹配方式都会被整份拒掉。对第一次写的人来说，这等于「先背下 schema
 * 才能动手」。所以这里给两样东西：
 *
 * - **模板**：能直接存下的最小可用样例，改两个值就是自己的策略；
 * - **速查**：字段与取值范围，省得为了一个上限去翻文档。
 *
 * 模板只放**真实存在**的字段（照 `xdsd_core::policy` 的定义抄），宁可少给也不给错的——
 * 一份「看着能用但保存报错」的模板比没有模板更打击人。
 */

import { useState } from "react";

import { type MessageKey, useI18n } from "@/i18n";

export type PolicyTemplate = {
  /** 模板标题的 i18n key */
  label: MessageKey;
  /** 一句话说明适用场景 */
  hint: MessageKey;
  source: string;
};

/**
 * 常用模板。`match` 的四种类型各一个（这是新手最先要选的东西），再加灰度与健康检查
 * 两个高频单项。
 */
export const POLICY_TEMPLATES: PolicyTemplate[] = [
  {
    label: "policyTpl.explicit.label",
    hint: "policyTpl.explicit.hint",
    source: `# 给指定的几个服务加超时与重试
# services 里写服务名（就是「服务」页里那一列）
priority: 100
match:
  type: explicit
  services:
    - orders
    - payments
timeout_ms: 3000
retry:
  attempts: 3
  per_try_timeout_ms: 1000
`,
  },
  {
    label: "policyTpl.label.label",
    hint: "policyTpl.label.hint",
    source: `# 按服务标签批量命中（实例上报时带的标签）
priority: 100
match:
  type: label
  selector:
    team: pay
timeout_ms: 2000
`,
  },
  {
    label: "policyTpl.prefix.label",
    hint: "policyTpl.prefix.hint",
    source: `# 服务名前缀匹配（字面量，不是通配符）
priority: 100
match:
  type: prefix
  prefix: order-
timeout_ms: 1500
`,
  },
  {
    label: "policyTpl.all.label",
    hint: "policyTpl.all.hint",
    source: `# 整个空间兜底：优先级给大一点，让具体策略压过它
priority: 1000
match:
  type: all
timeout_ms: 5000
`,
  },
  {
    label: "policyTpl.gray.label",
    hint: "policyTpl.gray.hint",
    source: `# 灰度：把一部分流量导到打了 tag 的实例
priority: 50
match:
  type: explicit
  services:
    - orders
gray:
  tag: canary
  weight: 10
`,
  },
  {
    label: "policyTpl.health.label",
    hint: "policyTpl.health.hint",
    source: `# 主动健康检查：不健康实例被摘掉
priority: 100
match:
  type: label
  selector:
    tier: backend
health_check:
  path: /healthz
  interval_ms: 5000
  timeout_ms: 1000
  unhealthy_threshold: 3
  healthy_threshold: 2
`,
  },
];

/** 字段速查的一行 */
type CheatRow = { field: string; detail: MessageKey };

const CHEAT_SHEET: CheatRow[] = [
  { field: "match.type", detail: "policyCheat.matchType" },
  { field: "priority", detail: "policyCheat.priority" },
  { field: "timeout_ms", detail: "policyCheat.timeout" },
  { field: "retry", detail: "policyCheat.retry" },
  { field: "lb", detail: "policyCheat.lb" },
  { field: "connect_pool", detail: "policyCheat.pool" },
  { field: "health_check", detail: "policyCheat.health" },
  { field: "gray", detail: "policyCheat.gray" },
  { field: "raw", detail: "policyCheat.raw" },
];

export default function PolicyTemplates({
  current,
  onApply,
}: {
  /** 编辑器当前内容，用来决定要不要二次确认 */
  current: string;
  onApply: (source: string) => void;
}) {
  const { t } = useI18n();
  const [openCheat, setOpenCheat] = useState(false);
  /** 已点过但还没确认覆盖的模板 */
  const [pending, setPending] = useState<PolicyTemplate | null>(null);

  const pick = (template: PolicyTemplate) => {
    // 直接替换的两种情况：内容为空、或当前内容**正好是某个模板**（说明用户还没动过）。
    // 其余一律先问——覆盖掉别人写了半小时的内容是最招人烦的操作
    const untitled =
      current.trim() === "" || POLICY_TEMPLATES.some((known) => known.source === current);
    if (untitled) {
      onApply(template.source);
      return;
    }
    setPending(template);
  };

  return (
    <div className="flex flex-col gap-2">
      <div className="flex flex-wrap items-center gap-1.5">
        <span className="text-micro text-ink-3">{t("policyTpl.title")}</span>
        {POLICY_TEMPLATES.map((template) => (
          <button
            key={template.label}
            type="button"
            title={t(template.hint)}
            className="inline-flex h-6 items-center rounded-tag border border-line-faint bg-subtle px-2 text-micro text-ink-2 hover:border-line-strong hover:text-ink-1"
            onClick={() => pick(template)}
          >
            {t(template.label)}
          </button>
        ))}
        <button
          type="button"
          className="inline-flex h-6 items-center rounded-tag px-2 text-micro text-brand hover:underline"
          onClick={() => setOpenCheat((value) => !value)}
        >
          {openCheat ? t("policyCheat.hide") : t("policyCheat.show")}
        </button>
      </div>

      {pending ? (
        <div className="flex flex-wrap items-center gap-2 rounded-control bg-warn-soft px-2 py-1.5">
          <span className="text-micro text-ink-1">
            {t("policyTpl.overwrite", { name: t(pending.label) })}
          </span>
          <button
            type="button"
            className="text-micro font-medium text-brand hover:underline"
            onClick={() => {
              onApply(pending.source);
              setPending(null);
            }}
          >
            {t("policyTpl.overwriteOk")}
          </button>
          <button
            type="button"
            className="text-micro text-ink-3 hover:underline"
            onClick={() => setPending(null)}
          >
            {t("common.cancel")}
          </button>
        </div>
      ) : null}

      {openCheat ? (
        <div className="rounded-control border border-line-faint bg-subtle px-3 py-2">
          <dl className="flex flex-col gap-1">
            {CHEAT_SHEET.map((row) => (
              <div key={row.field} className="flex gap-2 text-micro">
                <dt className="w-[110px] shrink-0 font-mono text-ink-2">{row.field}</dt>
                <dd className="text-ink-3">{t(row.detail)}</dd>
              </div>
            ))}
          </dl>
        </div>
      ) : null}
    </div>
  );
}
