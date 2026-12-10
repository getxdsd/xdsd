/**
 * 页面外壳：标题 + 说明 + 右侧操作区 + 内容
 *
 * 所有业务页共用，保证「标题在左、动作在右、下面是内容」这个节奏一致；
 * 页面自己只管内容，不再各写一套间距。
 *
 * 标题带 `tabIndex={-1}`：路由切换后由布局把焦点移过来（见 BasicLayout），
 * 屏幕阅读器因此能念出新页面名字，键盘用户也不会停在上一个页面的按钮上。
 */

import type { ReactNode } from "react";

interface Props {
  title: string;
  description?: string;
  breadcrumbs?: ReactNode;
  /** 右上角操作区（按钮、筛选器） */
  actions?: ReactNode;
  children: ReactNode;
}

export default function PageShell({ title, description, breadcrumbs, actions, children }: Props) {
  return (
    <div className="flex flex-col gap-5">
      {breadcrumbs}
      <header className="flex items-start justify-between gap-4">
        <div>
          <h1 tabIndex={-1} className="page-heading title-page text-ink-1">
            {title}
          </h1>
          {description ? (
            <p className="mt-1 max-w-[68ch] text-meta text-ink-2">{description}</p>
          ) : null}
        </div>
        {actions ? <div className="flex shrink-0 items-center gap-2">{actions}</div> : null}
      </header>
      {children}
    </div>
  );
}
