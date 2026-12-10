/**
 * 20px 属性标签（chip）
 *
 * 语义色只由**圆点**承担，文字一律中性：彩色文字压在 10% 同色底上只有约 4.0:1，
 * 11px 过不了 AA。唯一例外是 `brand`——`默认空间` 这类标签自解释，
 * 且 `brand-ink` 在 `brand-soft` 上有 5.7:1。
 *
 * 三种页面原本各写了一份（tone 集合还不一样），收敛在这里：加一种语义色
 * 只改这一处，也不会再出现「同一屏两种尺寸的 chip」。
 */

import type { ReactNode } from "react";

export type Tone = "brand" | "ok" | "warn" | "danger" | "idle";

const TONE_CLASS: Record<Tone, string> = {
  brand: "bg-brand-soft text-brand-ink",
  ok: "bg-ok-soft text-ink-1",
  warn: "bg-warn-soft text-ink-1",
  danger: "bg-danger-soft text-ink-1",
  idle: "bg-idle-soft text-ink-1",
};

/** 圆点是图形，3:1 即可（亮 4.0 / 暗 6.5） */
const TONE_DOT: Record<Tone, string> = {
  brand: "bg-brand",
  ok: "bg-ok",
  warn: "bg-warn",
  danger: "bg-danger",
  idle: "bg-idle",
};

interface Props {
  tone: Tone;
  /** 默认带圆点；纯文字标签（例如「默认空间」）可以关掉 */
  dot?: boolean;
  children: ReactNode;
}

export default function Pill({ tone, dot = true, children }: Props) {
  return (
    <span
      className={`inline-flex h-5 items-center gap-1 whitespace-nowrap rounded-tag px-1.5 text-micro font-medium ${TONE_CLASS[tone]}`}
    >
      {dot ? (
        <span className={`size-1.5 shrink-0 rounded-full ${TONE_DOT[tone]}`} aria-hidden />
      ) : null}
      {children}
    </span>
  );
}
