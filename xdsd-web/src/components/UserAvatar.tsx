/**
 * 账号头像
 *
 * 没设头像时退化成首字母圆片——比默认灰色人形图标更容易区分是谁。
 */

import { useRuntimeStore } from "@/stores/runtime";

interface Props {
  /** 直径（像素）。用 `style` 而不是 Tailwind 类：值来自 props，类名拼不出来 */
  size?: number;
  className?: string;
}

export default function UserAvatar({ size = 28, className }: Props) {
  const user = useRuntimeStore((state) => state.user);
  const avatar = useRuntimeStore((state) => state.avatar);

  if (avatar) {
    return (
      <img
        src={avatar.url}
        alt=""
        width={size}
        height={size}
        className={`shrink-0 rounded-full object-cover ${className ?? ""}`}
        style={{ width: size, height: size }}
      />
    );
  }

  // 首字母：昵称优先，没有就拿邮箱（邮箱必有）
  const initial = (user?.nickname?.trim() || user?.email || "?").slice(0, 1).toUpperCase();
  return (
    <span
      aria-hidden
      className={`grid shrink-0 place-items-center rounded-full bg-subtle font-medium text-ink-2 ${className ?? ""}`}
      style={{ width: size, height: size, fontSize: Math.round(size * 0.42) }}
    >
      {initial}
    </span>
  );
}
