/**
 * 缺值占位
 *
 * 视觉恒为一个破折号，但**读屏要能区分两种「没有」**：
 * - 接口压根没给（`null` / 空串）→ 念「无」，且**不给** `title`（否则部分读屏会把
 *   title 当描述再念一遍，变成「无，无」）；
 * - 接口给了个怪值（例如枚举 `unknown`）→ 念原值，并给 `title` 供鼠标悬停。
 * 排查时这两种含义完全不同，不能都退化成一个破折号了事。
 *
 * **故意不接受 `className` / `color` / `size`**：一旦能接外观参数，同一个组件就会
 * 长出四种变体，「收敛到一处」也就白做了。尺寸归容器、颜色归组件。
 */

import { useI18n } from "@/i18n";

interface Props {
  /** 原始值；给了就念它（`unknown` 这类），不给就念「无」 */
  raw?: string | null;
}

export default function NoneValue({ raw }: Props) {
  const { t } = useI18n();
  // 空白串、零宽空格、零宽连接符都算「没给」：后端偶尔会返回 `" "` / `"\u200b"`，
  // 只判 length 会念出一个空白，读屏听到的其实是静默
  const cleaned = typeof raw === "string" ? raw.replace(/[\s\u200b-\u200d\ufeff]/g, "") : "";
  const hasRaw = cleaned.length > 0;

  return (
    <span className="text-ink-3" title={hasRaw ? cleaned : undefined}>
      <span aria-hidden>—</span>
      <span className="sr-only">{hasRaw ? cleaned : t("common.none.spoken")}</span>
    </span>
  );
}
