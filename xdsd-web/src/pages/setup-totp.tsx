/**
 * 两步验证绑定页
 *
 * **它是 welcome 之后的一步**（`/welcome` 走完会把人送到这里），也是被强制绑定时
 * 登录流程的落脚点——两种情况都只做一件事：把认证器绑上，且**必须真机验过一次码**。
 *
 * 两种进入方式：
 * - **带票据**（`location.state.ticket`）：登录时被强制绑定。此时**还没有会话**，
 *   `start` / `confirm` 都靠这张票据；验过码的那一刻服务端才发 Cookie，登录才算完成。
 * - **没有票据**：从个人中心主动进来，靠会话本身操作；绑完原会话照用。
 *
 * 二维码在**本地**画（`qrcode` 包，canvas/DataURL）：`otpauth://` 里带着种子，
 * 送去任何在线二维码服务都等于把种子交给第三方。
 *
 * 恢复码只出现一次。给下载、给复制、给「我抄好了」的确认，但不会再有第二次展示。
 */

import { Button, Input, Message } from "@arco-design/web-react";
import type { RefInputType } from "@arco-design/web-react/es/Input";
import { useCallback, useEffect, useRef, useState } from "react";
import { useLocation, useNavigate } from "react-router";

import type {
  ConfirmTotpRequest,
  StartTotpRequest,
  TotpEnrollmentView,
  TotpRecoveryCodesView,
  TotpStatusView,
} from "#/bindings";
import PreferenceControls from "@/components/PreferenceControls";
import { type MessageKey, useI18n } from "@/i18n";
import { API_PREFIX } from "@/infra/env";
import { errorMessage, getJson, HttpError, postJson } from "@/infra/http";
import { refreshSession } from "@/infra/session";

/** 二维码在本地生成：深色前景 + 白底，扫码器只认这个组合，与页面主题无关 */
const QR_OPTIONS = { margin: 1, width: 216, color: { dark: "#000000", light: "#ffffff" } } as const;

/** 进入本页时可能带着的东西 */
interface SetupState {
  /** 登录第一阶段下发的绑定票据；没有它就是「已登录、主动绑定」 */
  ticket?: string;
  /** 强制绑定：不给跳过，绑定失败就只能重试 */
  forced?: boolean;
  /** 登录前的目标页，绑完直接送过去 */
  from?: string;
}

type View =
  | { kind: "loading" }
  | { kind: "error"; message: string }
  | { kind: "already" }
  | { kind: "scan"; secret: string; qr: string }
  | { kind: "codes"; codes: string[] };

/** base32 密钥按 4 位一组：长串折行时不会随机断开，读起来也不会像中间有空格。 */
function groupSecret(secret: string): string {
  return secret.replace(/(.{4})/g, "$1 ").trim();
}

export default function SetupTotpPage() {
  const { t } = useI18n();
  const navigate = useNavigate();
  const location = useLocation();
  const state = (location.state ?? {}) as SetupState;

  const [view, setView] = useState<View>({ kind: "loading" });
  const [code, setCode] = useState("");
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  /** 恢复码整份复制过一次（按钮上给个短反馈） */
  const [codesCopied, setCodesCopied] = useState(false);
  const busyRef = useRef(false);
  /** 种子只取一次：切换语言之类的重渲染不该把没验过的种子换掉 */
  const startedRef = useRef(false);
  const codeRef = useRef<RefInputType>(null);

  /** 绑定完成之后去哪：优先回登录前的目标页，其次按「首次登录」进欢迎页 */
  const leave = useCallback(
    (firstLogin: boolean) => {
      if (state.from) navigate(state.from, { replace: true });
      else navigate(firstLogin ? "/welcome" : "/", { replace: true });
    },
    [navigate, state.from],
  );

  /**
   * 进页面就取种子。
   *
   * 没有票据时先读一次状态：已经绑好的账号不该再看到二维码（重设种子等于换绑，
   * 那要走「先解绑」的路径）。
   */
  useEffect(() => {
    if (startedRef.current) return;
    startedRef.current = true;
    let cancelled = false;
    const load = async () => {
      try {
        if (!state.ticket) {
          const status = await getJson<TotpStatusView>(`${API_PREFIX}/auth/totp`);
          if (cancelled) return;
          if (status.enrolled) {
            setView({ kind: "already" });
            return;
          }
        }
        const enrollment = await postJson<TotpEnrollmentView>(`${API_PREFIX}/auth/totp/start`, {
          ticket: state.ticket ?? undefined,
        } satisfies StartTotpRequest);
        // 二维码本地渲染，绝不把 otpauth 地址发出去换图
        const QRCode = (await import("qrcode")).default;
        const qr = await QRCode.toDataURL(enrollment.otpauthUrl, QR_OPTIONS);
        if (cancelled) return;
        setView({ kind: "scan", secret: enrollment.secret, qr });
      } catch (err) {
        if (cancelled) return;
        setView({ kind: "error", message: describe(err, t) });
      }
    };
    void load();
    return () => {
      cancelled = true;
    };
    // 依赖写全是为了让 biome 满意；真正保证「只跑一次」的是上面的 startedRef——
    // 重跑会白白换掉一个还没验过的种子，用户扫的那张码就作废了
  }, [state.ticket, t]);

  const confirm = async () => {
    if (busyRef.current || view.kind !== "scan") return;
    const trimmed = code.replace(/\s/g, "");
    if (trimmed.length < 6) {
      setError(t("setup.code.required"));
      codeRef.current?.focus();
      return;
    }
    busyRef.current = true;
    setPending(true);
    setError(null);
    try {
      const result = await postJson<TotpRecoveryCodesView>(`${API_PREFIX}/auth/totp/confirm`, {
        ticket: state.ticket ?? undefined,
        code: trimmed,
      } satisfies ConfirmTotpRequest);
      setView({ kind: "codes", codes: result.codes });
      // 带票据来时，「验过码」这一刻才发 Cookie：会话出现了，说明登录完成了。
      // 这里顺手把 store 补齐（权限/偏好/头像都随会话下发），后面的页面直接用。
      if (state.ticket) await refreshSession();
    } catch (err) {
      setError(describe(err, t));
      setCode("");
      codeRef.current?.focus();
    } finally {
      busyRef.current = false;
      setPending(false);
    }
  };

  const copySecret = async () => {
    if (view.kind !== "scan") return;
    try {
      await navigator.clipboard.writeText(view.secret);
      setCopied(true);
      window.setTimeout(() => setCopied(false), 1_500);
    } catch {
      // 剪贴板被拒（非 HTTPS / 权限）：种子就在页面上，手抄也一样
      Message.error(t("setup.copyFailed"));
    }
  };

  /**
   * 恢复码文本：下载与复制**共用这一份**，两处各拼一次迟早会漂移。
   *
   * 文件头必须自己带说明——这份文件会被存进密码管理器、网盘、打印出来塞抽屉，
   * 离开这个页面就没人知道「一行一个、用一枚删一行、用完了找管理员」。
   */
  const recoveryText = (): string => {
    if (view.kind !== "codes") return "";
    return [
      `${t("setup.recovery.file.title")} — ${new Date().toLocaleString()}`,
      "",
      t("setup.recovery.file.line1"),
      t("setup.recovery.file.line2"),
      t("setup.recovery.file.line3"),
      "",
      ...view.codes,
      "",
    ].join("\n");
  };

  const downloadCodes = () => {
    if (view.kind !== "codes") return;
    const url = URL.createObjectURL(
      new Blob([recoveryText()], { type: "text/plain;charset=utf-8" }),
    );
    const link = document.createElement("a");
    link.href = url;
    link.download = "xdsd-recovery-codes.txt";
    link.click();
    URL.revokeObjectURL(url);
  };

  /** 复制与下载内容完全一致：用户拿到的两样东西不该有差别 */
  const copyCodes = async () => {
    if (view.kind !== "codes") return;
    try {
      await navigator.clipboard.writeText(recoveryText());
      setCodesCopied(true);
      window.setTimeout(() => setCodesCopied(false), 1_500);
    } catch {
      Message.error(t("setup.copyFailed"));
    }
  };

  /** 绑定完成 → 进控制台（必要时先走欢迎页） */
  const done = async () => {
    const session = state.ticket ? await refreshSession() : null;
    const firstLogin = session ? session.user?.lastLoggedAt == null : false;
    leave(firstLogin);
  };

  return (
    <div className="relative flex min-h-full items-start justify-center overflow-hidden bg-page px-6 py-12">
      <div aria-hidden className="login-grid pointer-events-none absolute inset-0" />

      <div className="relative w-full max-w-130 rounded-modal border border-line bg-panel p-8 shadow-panel">
        <div className="mb-4 flex items-center justify-between">
          <div aria-hidden className="h-0.5 w-8 rounded-tag bg-brand" />
          <PreferenceControls compact />
        </div>

        <h1 tabIndex={-1} className="title-display text-ink-1">
          {t("setup.title")}
        </h1>
        <p className="mt-1 text-meta text-ink-2">
          {state.forced ? t("setup.hint.forced") : t("setup.hint")}
        </p>

        {view.kind === "loading" ? (
          <p className="mt-6 text-meta text-ink-3">{t("setup.loading")}</p>
        ) : null}

        {view.kind === "error" ? (
          <div className="mt-6 flex flex-col gap-4">
            <p role="alert" className="text-meta text-danger">
              {view.message}
            </p>
            <div className="flex items-center gap-2">
              <Button type="primary" onClick={() => window.location.reload()}>
                {t("setup.retry")}
              </Button>
              {state.forced ? null : (
                <Button type="text" onClick={() => navigate("/", { replace: true })}>
                  {t("setup.back")}
                </Button>
              )}
            </div>
          </div>
        ) : null}

        {view.kind === "already" ? (
          <div className="mt-6 flex flex-col gap-4">
            <p className="text-meta text-ink-2">{t("setup.already.hint")}</p>
            <Button type="primary" style={{ width: 140 }} onClick={() => void done()}>
              {t("setup.already.continue")}
            </Button>
          </div>
        ) : null}

        {view.kind === "scan" ? (
          <div className="mt-6 flex flex-col gap-5">
            <section className="flex flex-col gap-4 sm:flex-row sm:items-start">
              {/* 二维码必须是白底黑码：暗色主题下反色的码有一半扫码器认不出 */}
              <div className="shrink-0 self-center rounded-control bg-white p-2">
                <img src={view.qr} alt={t("setup.qr.alt")} width={216} height={216} />
              </div>
              <div className="flex min-w-0 flex-col gap-3">
                <p className="text-meta text-ink-2">{t("setup.scan.hint")}</p>
                <div>
                  <span className="mb-1 block text-micro text-ink-3">{t("setup.secret")}</span>
                  <code className="block rounded-control bg-subtle px-2 py-1.5 font-mono text-meta break-words text-ink-1 whitespace-pre-wrap">
                    {groupSecret(view.secret)}
                  </code>
                  <Button size="mini" className="mt-2" onClick={() => void copySecret()}>
                    {copied ? t("setup.copied") : t("setup.copy")}
                  </Button>
                </div>
              </div>
            </section>

            <form
              className="flex flex-col gap-3 border-t border-line-faint pt-5"
              onSubmit={(event) => {
                event.preventDefault();
                void confirm();
              }}
            >
              <label htmlFor="setup-code" className="text-meta text-ink-2">
                {t("setup.code")}
              </label>
              <Input
                id="setup-code"
                ref={codeRef}
                value={code}
                onChange={(value) => {
                  setError(null);
                  setCode(value);
                }}
                placeholder={t("setup.code.placeholder")}
                autoComplete="one-time-code"
                inputMode="numeric"
                maxLength={11}
                disabled={pending}
                style={{ maxWidth: 220 }}
              />
              <p className="text-micro text-ink-3">{t("setup.code.hint")}</p>
              {error ? (
                <p role="alert" className="text-meta text-danger">
                  {error}
                </p>
              ) : null}
              <div className="flex items-center gap-2">
                <Button
                  type="primary"
                  htmlType="submit"
                  loading={pending}
                  disabled={pending}
                  style={{ minWidth: 132 }}
                >
                  {t("setup.confirm")}
                </Button>
                {state.forced ? null : (
                  <Button
                    type="text"
                    disabled={pending}
                    onClick={() => navigate("/", { replace: true })}
                  >
                    {t("setup.skip")}
                  </Button>
                )}
              </div>
            </form>
          </div>
        ) : null}

        {view.kind === "codes" ? (
          <div className="mt-6 flex flex-col gap-4">
            <p className="text-meta text-ink-2">{t("setup.recovery.hint")}</p>
            <ul className="grid grid-cols-2 gap-2 rounded-control bg-subtle px-4 py-3 font-mono text-body text-ink-1">
              {view.codes.map((item) => (
                <li key={item}>{item}</li>
              ))}
            </ul>
            <div className="flex flex-wrap items-center gap-2">
              <Button onClick={downloadCodes}>{t("setup.recovery.download")}</Button>
              <Button onClick={() => void copyCodes()}>
                {codesCopied ? t("setup.recovery.copied") : t("setup.recovery.copy")}
              </Button>
              <Button type="primary" onClick={() => void done()}>
                {t("setup.recovery.done")}
              </Button>
            </div>
          </div>
        ) : null}
      </div>
    </div>
  );
}

/**
 * 把接口错误翻成一句能照着做的话。
 *
 * 验证码这类错误的重点不是「失败了」，而是告诉用户下一步该干什么：
 * 手机时间不准是最常见的成因，比「请重试」有用得多。
 */
function describe(err: unknown, t: (key: MessageKey) => string): string {
  if (!(err instanceof HttpError)) return t("setup.error");
  if (import.meta.env.DEV) console.warn("[setup-totp] 失败：", err.status, err.code);
  switch (err.code) {
    case "totp_invalid":
      return t("setup.invalid");
    case "totp_locked":
      return t("setup.locked");
    case "ticket_invalid":
      return t("setup.ticketExpired");
    case "totp_already_confirmed":
      return t("setup.already.hint");
    default:
      return err.status === 0 ? t("setup.network") : errorMessage(err);
  }
}
