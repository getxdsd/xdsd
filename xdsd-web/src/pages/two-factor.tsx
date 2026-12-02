/**
 * 两步验证页（`/two-factor`）
 *
 * 登录的第二步，**独立一页**：登录页只管邮箱 + 口令，口令通过后服务端只给一张票据，
 * 拿票据到这里换验证码。分开的好处是两页各自只有一个职责——登录页不用背负
 * 「有时两栏有时一栏」的分支，这里也不必假装自己还是个登录表单。
 *
 * 「保持登录」在这页：**长时效令牌的前提是第二因子已经验过**。所以没绑两步验证的账号
 * （登录一步就结束）拿不到长会话，这是设计而不是遗漏。
 *
 * 票据十分钟有效，且**不落库**：过期、或者没有票据直接打开本页，都只能回登录页重来。
 */

import { Button, Checkbox, Form, Input, Message } from "@arco-design/web-react";
import type { RefInputType } from "@arco-design/web-react/es/Input";
import { useEffect, useRef, useState } from "react";
import { useLocation, useNavigate } from "react-router";

import type { LoginResponse, TotpLoginRequest } from "#/bindings";
import PreferenceControls from "@/components/PreferenceControls";
import { useI18n } from "@/i18n";
import { finishSignIn } from "@/infra/auth-flow";
import { API_PREFIX } from "@/infra/env";
import { errorMessage, HttpError, postJson } from "@/infra/http";
import { useBrandName } from "@/infra/public-settings";

/** 桌面指针才自动聚焦：触屏设备一进来就弹键盘会挡住内容 */
const DESKTOP = window.matchMedia("(pointer: fine)").matches;

/**
 * 勾上「保持登录」时申请的天数。上限由服务端 `KEEP_SIGNED_DAYS` 校验（超了截断），
 * 文案用 `{days}` 插值引用它，不要在这里再写一遍数字。
 */
const KEEP_SIGNED_DAYS = 7;

if (import.meta.env.DEV && KEEP_SIGNED_DAYS < 1) {
  console.error(`[two-factor] KEEP_SIGNED_DAYS=${KEEP_SIGNED_DAYS} 不合法`);
}

/** 从登录页带过来的东西 */
interface TwoFactorState {
  /** 口令已验证的证明，十分钟内有效 */
  ticket?: string;
  /** 只用来显示「正在为谁验证」 */
  email?: string;
  /** 登录前想去的页面 */
  from?: string;
}

export default function TwoFactorPage() {
  const { t } = useI18n();
  const navigate = useNavigate();
  const location = useLocation();
  const state = (location.state ?? {}) as TwoFactorState;
  const brand = useBrandName(t("app.name"));

  const [form] = Form.useForm<{ code: string }>();
  const [keepSigned, setKeepSigned] = useState(false);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const codeRef = useRef<RefInputType>(null);
  /** 防重入：Enter 转发不看按钮 disabled，setState 到重渲染之间还有一帧空隙 */
  const submittingRef = useRef(false);
  const [focusAfter, setFocusAfter] = useState(false);

  // 没有票据就直接打开本页（刷新、收藏、地址栏手输）：只能回登录页
  const missingTicket = !state.ticket;

  useEffect(() => {
    // 焦点必须等 `pending` 落回 false：请求期间输入框是 disabled 的
    if (pending || !focusAfter) return;
    codeRef.current?.focus();
    setFocusAfter(false);
  }, [pending, focusAfter]);

  const submit = async (values: { code: string }) => {
    if (submittingRef.current || !state.ticket) return;
    submittingRef.current = true;
    setPending(true);
    setError(null);
    try {
      const response = await postJson<LoginResponse>(`${API_PREFIX}/auth/login/totp`, {
        ticket: state.ticket,
        code: values.code.trim(),
        // 不勾选就传 null：字段缺省与 null 都表示按默认会话时长签发，
        // 明确传 null 是为了让「用户没要求延长」这件事在请求里可见
        keepSignedDays: keepSigned ? KEEP_SIGNED_DAYS : undefined,
        userAgent: window.navigator.userAgent,
      } satisfies TotpLoginRequest);

      if (response.stage !== "done") {
        // 票据有效却回「还需要验证」：前后端对流程的理解不一致
        if (import.meta.env.DEV) console.warn("[two-factor] 意外的 stage：", response.stage);
        Message.error(t("common.requestFailed"));
        return;
      }
      // 会话到这一刻才下发；收尾逻辑与登录页共用，避免两处顺序不一致
      await finishSignIn(response.user, navigate, state.from);
    } catch (err) {
      const status = err instanceof HttpError ? err.status : -1;
      const code = err instanceof HttpError ? err.code : "";
      if (code === "totp_invalid") {
        setError(t("twoFactor.invalid"));
        form.setFieldValue("code", "");
        setFocusAfter(true);
      } else if (code === "account_locked" || status === 423) {
        setError(t("twoFactor.locked"));
        form.setFieldValue("code", "");
        setFocusAfter(true);
      } else if (code === "ticket_invalid") {
        // 票据过期：口令那一步得重来，别让人对着验证码框猜
        navigate("/login", { replace: true, state: { from: state.from } });
      } else if (status === 0) {
        Message.error(t("login.error.network"));
      } else if (status >= 500) {
        if (import.meta.env.DEV) console.warn("[two-factor] 服务端错误：", errorMessage(err));
        Message.error(t("login.error.server"));
      } else {
        if (import.meta.env.DEV) console.warn("[two-factor] 未分类失败：", errorMessage(err));
        Message.error(t("common.requestFailed"));
      }
    } finally {
      submittingRef.current = false;
      setPending(false);
    }
  };

  return (
    <div className="relative flex min-h-full items-center justify-center overflow-hidden bg-page px-6 py-16">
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

        <h1 className="title-display text-ink-1">{t("twoFactor.title")}</h1>
        <p className="mt-1 text-meta text-ink-2">{t("twoFactor.hint")}</p>
        {state.email ? (
          <p className="mt-3 rounded-control bg-subtle px-3 py-2 text-meta text-ink-2">
            {t("twoFactor.account", { email: state.email })}
          </p>
        ) : null}

        {missingTicket ? (
          <div className="mt-6 flex flex-col gap-4">
            <p role="alert" className="text-meta text-danger">
              {t("twoFactor.noTicket")}
            </p>
            <Button
              type="primary"
              style={{ width: 140 }}
              onClick={() => navigate("/login", { replace: true })}
            >
              {t("twoFactor.backToLogin")}
            </Button>
          </div>
        ) : (
          <Form<{ code: string }>
            form={form}
            layout="vertical"
            className="mt-6"
            onSubmit={(values) => void submit(values)}
          >
            <Form.Item
              label={t("twoFactor.code")}
              field="code"
              rules={[{ required: true, message: t("twoFactor.code.required") }]}
            >
              <Input
                ref={codeRef}
                placeholder={t("twoFactor.code.placeholder")}
                autoComplete="one-time-code"
                inputMode="numeric"
                maxLength={19}
                autoFocus={DESKTOP}
                disabled={pending}
                status={error ? "error" : undefined}
              />
            </Form.Item>
            <p className="-mt-2 text-micro text-ink-3">{t("twoFactor.code.hint")}</p>
            {error ? (
              <p role="alert" className="mt-3 text-meta text-danger">
                {error}
              </p>
            ) : null}
            {/*
              默认不勾选：内部工具也可能是共用机器，保持登录不该替人决定。
              这一行不进 Form：Checkbox 的值是 boolean，而请求体要的是天数。
              checkbox 上按 Enter 浏览器什么都不做，这里只把 Enter 转交给表单。
            */}
            <div className="mt-4 flex">
              <Checkbox
                checked={keepSigned}
                disabled={pending}
                onChange={(checked) => setKeepSigned(checked)}
                onKeyDown={(event) => {
                  if (event.key !== "Enter" || submittingRef.current) return;
                  event.preventDefault();
                  event.currentTarget.closest("form")?.requestSubmit();
                }}
              >
                {t("login.remember", { days: KEEP_SIGNED_DAYS })}
              </Checkbox>
            </div>
            <Button
              type="primary"
              htmlType="submit"
              long
              loading={pending}
              disabled={pending}
              style={{ height: 40 }}
              className="mt-5"
            >
              {t("twoFactor.submit")}
            </Button>
            <Button
              type="text"
              long
              className="mt-2"
              disabled={pending}
              onClick={() => navigate("/login", { replace: true, state: { from: state.from } })}
            >
              {t("twoFactor.backToLogin")}
            </Button>
          </Form>
        )}

        <div className="absolute right-4 top-4">
          <PreferenceControls compact />
        </div>
      </div>
    </div>
  );
}
