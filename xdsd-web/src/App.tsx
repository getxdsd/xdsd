/**
 * 路由表
 *
 * 页面懒加载：首屏只有外壳与登录页。
 * 「有没有登录」只能由服务端回答（`GET /auth/session`），所以受保护路由先探测再决定去哪。
 * 「是不是第一次登录」只在登录那一刻判断（会话随带的是**上一次**登录；首次登录时为空）。
 *
 * 三个页面**不套 `RequireAuth`**：`/login`、`/two-factor`、`/setup/totp`——
 * 后两个正是「还没有会话、但要完成登录」的地方，套鉴权门禁会把人弹回登录页。
 */

import { Spin } from "@arco-design/web-react";
import { lazy, type ReactNode, useEffect } from "react";
import { Navigate, Route, Routes, useLocation } from "react-router";

import { useSessionProbe } from "@/hooks/useSessionProbe";
import { startWs, stopWs } from "@/infra/ws";
import BasicLayout from "@/layouts/BasicLayout";
import { useRuntimeStore } from "@/stores/runtime";

const LoginPage = lazy(() => import("@/pages/login"));
const TwoFactorPage = lazy(() => import("@/pages/two-factor"));
const WelcomePage = lazy(() => import("@/pages/welcome"));
const SetupTotpPage = lazy(() => import("@/pages/setup-totp"));
const OverviewPage = lazy(() => import("@/pages/overview"));
const NamespacesPage = lazy(() => import("@/pages/namespaces"));
const NamespaceOverviewPage = lazy(() => import("@/pages/namespace-overview"));
const ConfigsPage = lazy(() => import("@/pages/configs/index"));
const PoliciesPage = lazy(() => import("@/pages/policies"));
const ServicesPage = lazy(() => import("@/pages/services"));
const InstancesPage = lazy(() => import("@/pages/instances"));
const IntegrationGuidePage = lazy(() => import("@/pages/integration-guide"));
const AuditsPage = lazy(() => import("@/pages/audits"));
const UsersPage = lazy(() => import("@/pages/users"));
const ProfilePage = lazy(() => import("@/pages/profile"));
const SystemSettingsPage = lazy(() => import("@/pages/settings"));
const NotFoundPage = lazy(() => import("@/pages/not-found"));

function FullScreenSpin() {
  return (
    <div className="flex h-full items-center justify-center bg-page">
      <Spin dot />
    </div>
  );
}

function RequireAuth({ children }: { children: ReactNode }) {
  useSessionProbe();
  const user = useRuntimeStore((state) => state.user);
  const checked = useRuntimeStore((state) => state.checked);
  const expired = useRuntimeStore((state) => state.expired);
  const location = useLocation();

  useEffect(() => {
    if (!user) {
      stopWs();
      return;
    }
    startWs();
    return stopWs;
  }, [user]);

  // 还没问过服务端：不能先当成未登录，否则刷新页面会闪一下登录页
  if (!checked) return <FullScreenSpin />;
  if (!user) {
    // 记住来路，登录后回到原页面
    return <Navigate to="/login" replace state={{ from: location.pathname, expired }} />;
  }
  return children;
}

export default function App() {
  return (
    <Routes>
      <Route path="/login" element={<LoginPage />} />
      <Route
        path="/welcome"
        element={
          <RequireAuth>
            <WelcomePage />
          </RequireAuth>
        }
      />
      {/*
        登录的第二步与两步验证绑定页**都不套 RequireAuth**：这两步调用方手里只有一张
        登录票据、还没有会话，套上鉴权门禁会把人直接弹回登录页——那正好是这一步要解决的问题。
        页面自己按「有没有票据」决定怎么操作。
      */}
      <Route path="/two-factor" element={<TwoFactorPage />} />
      <Route path="/setup/totp" element={<SetupTotpPage />} />
      <Route
        path="/"
        element={
          <RequireAuth>
            <BasicLayout />
          </RequireAuth>
        }
      >
        <Route index element={<OverviewPage />} />
        {/* 全局页 */}
        <Route path="namespaces" element={<NamespacesPage />} />
        <Route path="users" element={<UsersPage />} />
        <Route path="profile" element={<ProfilePage />} />
        <Route path="audits" element={<AuditsPage />} />
        <Route path="settings" element={<SystemSettingsPage />} />
        {/* 空间内页：空间 id 进 URL，链接可分享、刷新不丢上下文 */}
        <Route path="namespace/:nsId/overview" element={<NamespaceOverviewPage />} />
        <Route path="namespace/:nsId/access" element={<NamespaceOverviewPage />} />
        <Route path="namespace/:nsId/activity" element={<NamespaceOverviewPage />} />
        <Route path="namespace/:nsId/integrate" element={<IntegrationGuidePage />} />
        <Route path="namespace/:nsId/services" element={<ServicesPage />} />
        <Route path="namespace/:nsId/services/:serviceId" element={<ServicesPage />} />
        {/*
          实例挂在服务下面：它是「某个服务的实例」，服务名进路径，页面因此不需要筛选，
          也不需要重复显示服务名。不占主菜单，入口在服务列表的名称右侧。
        */}
        <Route path="namespace/:nsId/services/:service/instances" element={<InstancesPage />} />
        <Route path="namespace/:nsId/configs" element={<ConfigsPage />} />
        <Route path="namespace/:nsId/policies" element={<PoliciesPage />} />
        <Route path="*" element={<NotFoundPage />} />
      </Route>
    </Routes>
  );
}
