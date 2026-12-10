/**
 * 应用入口：样式 → 挂载
 *
 * 不开 StrictMode：开发模式下 effect 会执行两遍，轮询类页面会因此变成双倍频率，
 * 排查「请求次数不对」时反而添乱。
 */

// React 19 适配：Arco 的命令式 API（Message / Modal.confirm 等）内部依赖 createRoot，
// 而 React 19 的 react-dom 不再从主入口导出它。这个补丁必须在任何 Arco 代码之前执行。
import "@arco-design/web-react/es/_util/react-19-adapter";

import { ConfigProvider } from "@arco-design/web-react";
import ReactDOM from "react-dom/client";
import { BrowserRouter } from "react-router";

import App from "./App";
import ErrorBoundary from "./components/ErrorBoundary";
import { ARCO_LOCALE } from "./i18n";
import { installClientErrorReporting } from "./infra/client-errors";
import { loadPublicSettings } from "./infra/public-settings";
import { startSettingsSync } from "./infra/settings-sync";
import { useRuntimeStore } from "./stores/runtime";
import "./styles/index.css";

// 公开设置不等登录：与渲染同时发出，取回来之前调用方按默认值走（见 `usePublicSetting`）
void loadPublicSettings();

// 设置变更的全局监听：应用级注册一次，与任何页面的挂载无关
startSettingsSync();

// 前端错误上报：只报「类别 + 页面」，登录后才真正发出（见 infra/client-errors.ts）
installClientErrorReporting();

/**
 * Arco 的语言包必须跟着当前语言走（日期选择器、分页、空状态文案都在它里面），
 * 所以 `ConfigProvider` 要订阅 store，不能在入口处写死一个语言。
 */
function Root() {
  const language = useRuntimeStore((state) => state.language);
  return (
    <ConfigProvider locale={ARCO_LOCALE[language]}>
      <BrowserRouter>
        <ErrorBoundary>
          <App />
        </ErrorBoundary>
      </BrowserRouter>
    </ConfigProvider>
  );
}

const container = document.getElementById("app");
if (container) {
  ReactDOM.createRoot(container).render(<Root />);
}
