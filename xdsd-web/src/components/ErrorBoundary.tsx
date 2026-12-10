/**
 * 渲染期兜底
 *
 * React 的渲染错误会卸载整棵树，页面变成白屏——管理台里「白屏」与「服务挂了」
 * 长得一模一样，用户会先去查后端。这里把它换成一句明确的说明 + 一个刷新按钮。
 *
 * 只上报**错误类型名**与当前路由（`reportClientError`），不上报正文：
 * 正文里可能带用户输入、配置片段甚至令牌。
 */

import { Component, type ErrorInfo, type ReactNode } from "react";

import { translate } from "@/i18n/messages";
import { reportClientError } from "@/infra/client-errors";
import { useRuntimeStore } from "@/stores/runtime";

interface Props {
  children: ReactNode;
}

interface State {
  failed: boolean;
}

export default class ErrorBoundary extends Component<Props, State> {
  state: State = { failed: false };

  static getDerivedStateFromError(): State {
    return { failed: true };
  }

  componentDidCatch(error: unknown, info: ErrorInfo): void {
    // 完整栈留给控制台（排查用），上报只带类型名
    console.error("[boundary]", error, info.componentStack);
    reportClientError(error instanceof Error ? error.name : "unknown");
  }

  render() {
    if (!this.state.failed) return this.props.children;
    const t = (key: "errorBoundary.title" | "errorBoundary.hint" | "errorBoundary.reload") =>
      translate(useRuntimeStore.getState().language, key);
    return (
      <div className="grid h-full place-items-center bg-page px-6">
        <div className="w-full max-w-110 rounded-panel border border-line bg-panel p-8 shadow-panel">
          <div aria-hidden className="mb-4 h-0.5 w-8 rounded-tag bg-danger" />
          <h1 className="title-section text-ink-1">{t("errorBoundary.title")}</h1>
          <p className="mt-2 text-meta text-ink-2">{t("errorBoundary.hint")}</p>
          <button
            type="button"
            onClick={() => window.location.reload()}
            className="mt-6 inline-flex h-9 items-center rounded-control bg-brand px-4 text-meta font-medium text-white hover:opacity-90 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-brand"
          >
            {t("errorBoundary.reload")}
          </button>
        </div>
      </div>
    );
  }
}
