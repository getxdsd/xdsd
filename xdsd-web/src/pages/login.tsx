/**
 * 登录页：只做一件事——邮箱 + 口令
 *
 * 口令通过之后**不一定登录成功**：服务端会据此分流，本页面只负责按 `stage` 走人：
 * - `totp_required` → 去 `/two-factor` 输验证码（第二步，独立页面）；
 * - `totp_setup_required` → 去 `/setup/totp` 完成绑定（系统强制，且这一步不产生会话）；
 * - `done` → 会话已经下发，进控制台（首次登录先进 `/welcome`）。
 *
 * 「保持登录」在 `/two-factor` 上，不在这一页：长时效令牌的前提是第二因子已经验过。
 *
 * 错误呈现分两类（这是体验规范里定死的）：
 * - **凭证错误 / 表单校验失败**：留在表单里（按钮上方内联 + 口令框标红、清空、回焦），
 *   让人改一下就能重试，不用去别处找线索；
 * - **网络错误 / 超时 / 5xx**：走 `Message`，输入全部保留，因为问题不在输入上。
 *
 * DOM 顺序：偏好控件绝对定位在**面板内部**的右上角（放整屏角落离表单太远，注意不到），
 * 但 DOM 上排在面板内容**之后**，这样 Tab 顺序是邮箱 → 口令 → 登录 → 主题 → 语言，
 * 而不是一进来就先跳到角落。
 */

import { Button, Form, Input, Message } from "@arco-design/web-react";
import type { RefInputType } from "@arco-design/web-react/es/Input";
import { useEffect, useRef, useState } from "react";
import { Navigate, useLocation, useNavigate } from "react-router";

import type { LoginRequest, LoginResponse } from "#/bindings";
import { BetaBadge } from "@/components/BetaBadge";
import PreferenceControls from "@/components/PreferenceControls";
import { useSessionProbe } from "@/hooks/useSessionProbe";
import { useI18n } from "@/i18n";
import { finishSignIn } from "@/infra/auth-flow";
import { API_PREFIX } from "@/infra/env";
import { errorMessage, HttpError, postJson } from "@/infra/http";
import { useBrandName } from "@/infra/public-settings";
import { useRuntimeStore } from "@/stores/runtime";

/** 桌面指针才自动聚焦邮箱：触屏设备自动弹键盘反而挡视野 */
const DESKTOP = window.matchMedia("(pointer: fine)").matches;

/** 表单内的错误：`onPassword` 决定要不要把口令框一起标红 */
interface InlineError {
  text: string;
  onPassword?: boolean;
}

export default function LoginPage() {
  // 带着有效 Cookie 直接打开登录页：探测完就跳走，不停在表单上
  useSessionProbe();
  const user = useRuntimeStore((state) => state.user);
  const navigate = useNavigate();
  const location = useLocation();
  const [pending, setPending] = useState(false);
  const [inlineError, setInlineError] = useState<InlineError | null>(null);
  /**
   * 本次会话里刚刚登录成功。登录成功的瞬间 `user` 就有值了，但收尾还要问一次会话
   * 才知道「引导走完了没」；不能让下面那条「已登录就跳走」抢在前面。
   */
  const [signedIn, setSignedIn] = useState(false);
  const [form] = Form.useForm<LoginRequest>();
  const passwordRef = useRef<RefInputType>(null);
  /** 提交在飞行中：拦住 Enter 转发与重复 submit（`requestSubmit()` 不看按钮 disabled） */
  const submittingRef = useRef(false);
  // Arco 的 Button ref 声明为 `RefAttributes<unknown>`，取不到具名类型，用到时收窄
  const submitRef = useRef<unknown>(null);
  /** 失败后该把焦点还给谁：口令框（凭证错）或提交按钮（Message 类错误） */
  const [focusAfter, setFocusAfter] = useState<"password" | "submit" | null>(null);
  const { t } = useI18n();
  const brand = useBrandName(t("app.name"));

  /**
   * 凭证错误后把焦点还给口令框——必须等 `pending` 落回 false 才做：
   * 请求期间口令框是 `disabled` 的，对 disabled 元素调 `focus()` 是空操作。
   */
  useEffect(() => {
    if (pending || !focusAfter) return;
    if (focusAfter === "password") passwordRef.current?.focus();
    else (submitRef.current as HTMLButtonElement | null)?.focus();
    setFocusAfter(null);
  }, [pending, focusAfter]);

  const state = location.state as { from?: string; expired?: boolean } | null;
  const from = state?.from;
  const expired = state?.expired === true;
  // 带着有效 Cookie 直接打开登录页：探测完就跳走。刚登录成功的那一下交给 submit 决定去哪
  // （可能要先走首次登录引导），所以这里排除 `signedIn`
  if (user && !signedIn) return <Navigate to={from ?? "/"} replace />;

  /** 凭证类错误：内联提示 + 口令标红 + 清空口令；焦点由上面的 effect 负责 */
  const rejectCredentials = (text: string, onPassword = true) => {
    setInlineError({ text, onPassword });
    if (!onPassword) return;
    form.setFieldValue("password", "");
    setFocusAfter("password");
  };

  const submit = async (values: LoginRequest) => {
    // 防重入靠 ref 而不是 `pending` state：`form.requestSubmit()`（Enter 转发走的路径）
    // 不检查提交按钮的 disabled，而 setState 到重新渲染之间还有一帧空隙。
    if (submittingRef.current) return;
    submittingRef.current = true;
    setPending(true);
    setInlineError(null);
    try {
      const response = await postJson<LoginResponse>(`${API_PREFIX}/auth/login`, {
        email: values.email.trim(),
        password: values.password,
        userAgent: window.navigator.userAgent,
      } satisfies LoginRequest);

      // 绑了两步验证：口令已经验过，但令牌还没发。票据交给独立的验证页去用。
      if (response.stage === "totp_required") {
        setSignedIn(true);
        navigate("/two-factor", {
          replace: true,
          state: { ticket: response.ticket, email: values.email.trim(), from },
        });
        return;
      }
      // 系统强制两步验证、本人还没绑：同样没有会话，去绑定页完成绑定再登录
      if (response.stage === "totp_setup_required") {
        setSignedIn(true);
        navigate("/setup/totp", {
          replace: true,
          state: { ticket: response.ticket, forced: true, from },
        });
        return;
      }

      setSignedIn(true);
      await finishSignIn(response.user, navigate, from);
    } catch (error) {
      const status = error instanceof HttpError ? error.status : -1;
      if (status === 401 || status === 403) {
        // 凭证不对：问题在输入，留在表单里
        rejectCredentials(t("login.error.credentials"));
      } else if (status === 423) {
        rejectCredentials(t("login.error.locked"));
      } else if (status === 400 || status === 422) {
        // 400 是我们发的值超范围、422 是 body 反序列化失败（axum 的 Json extractor
        // 返回纯文本，**不携带 code**，所以这里永远不要读 `error.code`）。
        // 两者的共同点是「用户改不了」——不能内联到输入框，否则他会去反复检查
        // 一个没问题的字段，而真正的问题在我们发错了请求。
        if (import.meta.env.DEV) console.warn("[login] 请求被拒：", errorMessage(error));
        Message.error(t("login.error.invalid"));
        setFocusAfter("submit");
      } else if (status === 0) {
        // 断网 / 超时：输入没问题，保留
        Message.error(t("login.error.network"));
        setFocusAfter("submit");
      } else if (status >= 500) {
        // 服务端自身出错：等一会儿是有意义的动作
        if (import.meta.env.DEV) console.warn("[login] 服务端错误：", errorMessage(error));
        Message.error(t("login.error.server"));
        setFocusAfter("submit");
      } else {
        // 其余意料之外的状态（网关错误页、未定义 4xx 等）：给中性文案，
        // 不猜是哪一类问题——猜错会引导用户做无用动作
        if (import.meta.env.DEV) console.warn("[login] 未分类失败：", errorMessage(error));
        Message.error(t("common.requestFailed"));
        setFocusAfter("submit");
      }
    } finally {
      submittingRef.current = false;
      setPending(false);
    }
  };

  return (
    <div className="relative flex min-h-full items-center justify-center overflow-hidden bg-page px-6 py-16">
      {/* 24px 网格底：只做氛围，遮罩让四周淡出，看不到完整格子 */}
      <div aria-hidden className="login-grid pointer-events-none absolute inset-0" />

      <div className="relative w-full max-w-110 rounded-modal border border-line bg-panel p-8 shadow-panel">
        <div aria-hidden className="mb-4 h-0.5 w-8 rounded-tag bg-brand" />

        <div className="mb-6 flex items-center gap-3">
          <span
            aria-hidden
            className="grid h-8 w-8 shrink-0 place-items-center rounded-control border border-line-strong"
          >
            <span className="block h-2.5 w-2.5 rounded-xs bg-brand" />
          </span>
          <span className="text-title font-semibold text-ink-1">{brand}</span>
        </div>

        <div className="flex items-center gap-2">
          <h1 className="title-display text-ink-1">{t("login.title")}</h1>
          <BetaBadge />
        </div>
        <p className="mt-1 text-meta text-ink-2">{t("login.hint")}</p>
        {expired ? (
          <p
            role="status"
            className="mt-3 rounded-control bg-subtle px-3 py-2 text-meta text-ink-2"
          >
            {t("login.expired")}
          </p>
        ) : null}

        <Form<LoginRequest>
          form={form}
          layout="vertical"
          className="mt-6"
          onSubmit={submit}
          onValuesChange={() => {
            if (inlineError) setInlineError(null);
          }}
        >
          <Form.Item
            label={t("login.email")}
            field="email"
            rules={[{ required: true, message: t("login.email.required") }]}
          >
            <Input
              placeholder={t("login.email.placeholder")}
              autoComplete="username"
              autoFocus={DESKTOP}
              disabled={pending}
              allowClear
            />
          </Form.Item>
          <Form.Item
            label={t("login.password")}
            field="password"
            rules={[{ required: true, message: t("login.password.required") }]}
          >
            <Input.Password
              ref={passwordRef}
              placeholder="••••••••"
              autoComplete="current-password"
              status={inlineError?.onPassword ? "error" : undefined}
              disabled={pending}
            />
          </Form.Item>
          {/* 内联错误紧贴口令框、在按钮之上：它是这组输入的结果 */}
          {inlineError ? (
            <p role="alert" className="-mt-2 text-meta text-danger">
              {inlineError.text}
            </p>
          ) : null}
          <Button
            ref={submitRef}
            type="primary"
            htmlType="submit"
            long
            loading={pending}
            disabled={pending}
            style={{ height: 40 }}
            className="mt-5"
          >
            {t("login.submit")}
          </Button>
        </Form>

        {/* 面板内右上角：离表单一步之遥，不用去屏幕角落找。
            图标中心与内容右缘对齐（right-4 + 按钮内 14px 留白 ≈ p-8）。 */}
        <div className="absolute right-4 top-4">
          <PreferenceControls compact />
        </div>
      </div>
    </div>
  );
}
