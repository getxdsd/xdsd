/**
 * 404：地址没有对应页面
 *
 * 不放大号数字、不放插画——这里是管理台，一句「HTTP 404」+ 去哪就够了。
 * h1 带 `tabIndex={-1}`：路由切换后布局会把焦点交给它。
 */

import { Button } from "@arco-design/web-react";
import { useNavigate } from "react-router";

import { useI18n } from "@/i18n";

export default function NotFoundPage() {
  const navigate = useNavigate();
  const { t } = useI18n();
  return (
    <div className="flex flex-col items-center py-24 text-center">
      <p className="mb-2 font-mono text-micro text-ink-2">HTTP 404</p>
      <h1 tabIndex={-1} className="page-heading title-display text-ink-1">
        {t("notFound.title")}
      </h1>
      <p className="mt-1 max-w-[420px] text-meta text-ink-2">{t("notFound.hint")}</p>
      <Button className="mt-5" onClick={() => navigate("/", { replace: true })}>
        {t("notFound.back")}
      </Button>
    </div>
  );
}
