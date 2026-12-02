/**
 * 0.x 阶段的公开 Beta 标记。
 *
 * 这里只做展示，不参与权限或功能开关；文案统一放在 i18n 的 `beta.*` 下。
 */

import { useI18n } from "@/i18n";

export function BetaBadge({ className = "" }: { className?: string }) {
  const { t } = useI18n();
  return (
    <span
      className={`inline-flex items-center rounded-tag bg-warn-soft px-1.5 py-0.5 text-micro font-semibold text-warn ${className}`}
      title={t("beta.notice")}
    >
      {t("beta.badge")}
    </span>
  );
}
