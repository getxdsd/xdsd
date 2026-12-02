/**
 * 首次登录引导
 *
 * 三步：昵称与头像 → 邮件通知意愿 → 是否更换初始口令。
 *
 * **进来的依据是「首次登录」**：登录后会话里的 `user.lastLoggedAt` 为空就说明前面没有
 * 登录过。这里不做常驻门禁——刷新、后退都不会把人弹回来，走完/跳过都只是导航回 `/`。
 *
 * 几条交互约定：
 * - **每步各自落库**：点「下一步」时只保存这一步的东西。中途关掉页面不会留下
 *   半套数据，回来重做也只是覆盖同一份资料（头像与昵称都是幂等写入）。
 * - **可以跳过**：跳过就是直接进控制台，已保存的部分保留。一个不让人绕过的引导
 *   会变成路障——昵称、头像、口令在账号里都还能改。
 * - **错误就地显示**：这些都是「改一下就能过」的问题（昵称撞车、当前口令不对），
 *   所以挂在表单里而不是弹 Message；只有网络/服务端故障才说「重试」。
 * - 表单包一层 `<form>`：Enter 就能前进；提交按钮是 `type="submit"`，防重入用 ref
 *   （改口令重复提交会让第二次拿到「当前口令不正确」，看起来像失败）。
 */

import { Button, Checkbox, Input, Radio } from "@arco-design/web-react";
import { useEffect, useRef, useState } from "react";
import { useNavigate } from "react-router";

import type { AvatarView, UserView } from "#/bindings";
import PreferenceControls from "@/components/PreferenceControls";
import UserAvatar from "@/components/UserAvatar";
import { useSessionProbe } from "@/hooks/useSessionProbe";
import { useI18n } from "@/i18n";
import { API_PREFIX } from "@/infra/env";
import { deleteJson, HttpError, postJson, putBinary, putJson } from "@/infra/http";
import { AVATAR_SIZE, type SquareImage, squareAvatar } from "@/infra/image";
import { useRuntimeStore } from "@/stores/runtime";

/** 口令最短长度。上限由服务端校验，这里只做「不用白跑一次请求」的本地检查。 */
const MIN_PASSWORD = 8;

/** 昵称长度上限，与库里的 `users_nickname_chk` 一致。 */
const MAX_NICKNAME = 32;

const STEPS = ["profile", "notify", "password"] as const;

/** 桌面指针才自动聚焦：触屏设备一进来就弹键盘会挡住内容 */
const DESKTOP = window.matchMedia("(pointer: fine)").matches;

export default function WelcomePage() {
  useSessionProbe();
  const navigate = useNavigate();
  const { t } = useI18n();

  const user = useRuntimeStore((state) => state.user);
  const settings = useRuntimeStore((state) => state.settings);
  const hasAvatar = useRuntimeStore((state) => state.avatar !== null);
  const patchUser = useRuntimeStore((state) => state.patchUser);
  const patchSettings = useRuntimeStore((state) => state.patchSettings);
  const setAvatar = useRuntimeStore((state) => state.setAvatar);

  const [step, setStep] = useState(0);
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /** 提交在飞行中：Enter 与按钮会同时进来，`pending` 有一帧空隙拦不住 */
  const busyRef = useRef(false);

  // 昵称默认给邮箱前缀：多数人改一半就够，空着提交反而要重来
  const [nickname, setNickname] = useState(() => user?.nickname ?? user?.email.split("@")[0] ?? "");
  const [pick, setPick] = useState<SquareImage | null>(null);
  /** 已有头像时用户主动点「移除」：到下一步才真正删除 */
  const [dropAvatar, setDropAvatar] = useState(false);

  const [notify, setNotify] = useState(() => settings?.notifyEmail === true);

  const [rotate, setRotate] = useState(false);
  const [currentPassword, setCurrentPassword] = useState("");
  const [newPassword, setNewPassword] = useState("");
  const [confirmPassword, setConfirmPassword] = useState("");

  const fileRef = useRef<HTMLInputElement>(null);

  // 对象地址不释放就是内存泄露；换图/卸载时收掉上一张
  useEffect(() => {
    const url = pick?.previewUrl;
    return () => {
      if (url) URL.revokeObjectURL(url);
    };
  }, [pick]);

  const goTo = (next: number) => {
    setError(null);
    setStep(next);
  };

  /**
   * 包一层 onChange：任何输入变动都先清掉上一条错误。
   * 错误说的是「上一次提交」，用户已经在改了就说明他看见了，红字继续挂着只会让人
   * 以为新输入也是错的。
   */
  const bind = <T,>(setter: (value: T) => void) => {
    return (value: T) => {
      setError(null);
      setter(value);
    };
  };

  /**
   * 异常 → 一句用户能行动的话。`invalid` 是按步骤传入的：同一个 code 在第一步指的是
   * 昵称、在第三步指的是口令，全局映射成一条必然给错提示。文案都走 i18n，
   * 原文只进开发期控制台。
   */
  const describe = (err: unknown, invalid: string): string => {
    if (!(err instanceof HttpError)) return t("welcome.error.save");
    if (import.meta.env.DEV) console.warn("[welcome] 保存失败：", err.status, err.code);
    switch (err.code) {
      case "duplicate_nickname":
        return t("welcome.nickname.taken");
      case "wrong_current_password":
        return t("welcome.password.wrong");
      case "unsupported_media_type":
        return t("welcome.avatar.badType");
      case "payload_too_large":
        return t("welcome.avatar.tooLarge");
      case "invalid":
        return invalid;
      default:
        return err.status === 0 ? t("welcome.error.network") : t("welcome.error.save");
    }
  };

  /** 跑一段可能会失败的保存动作：统一管 pending/错误/防重入 */
  const run = async (work: () => Promise<void>, invalid: string): Promise<boolean> => {
    if (busyRef.current) return false;
    busyRef.current = true;
    setPending(true);
    setError(null);
    try {
      await work();
      return true;
    } catch (err) {
      setError(describe(err, invalid));
      return false;
    } finally {
      busyRef.current = false;
      setPending(false);
    }
  };

  /** 第一步：昵称 + 头像。昵称先写——它是最容易被拒的那个 */
  const saveProfile = async () => {
    const name = nickname.trim();
    const updated = await putJson<UserView>(`${API_PREFIX}/auth/profile`, {
      nickname: name,
    });
    patchUser(updated);
    if (pick) {
      const view = await putBinary<AvatarView>(
        `${API_PREFIX}/auth/avatar`,
        pick.blob,
        pick.mimeType,
      );
      setAvatar(view);
      setPick(null);
    } else if (dropAvatar) {
      await deleteJson<void>(`${API_PREFIX}/auth/avatar`);
      setAvatar(null);
    }
    setDropAvatar(false);
  };

  const submitStep = async () => {
    if (step === 0) {
      const name = nickname.trim();
      // 按**字符**数算，与库里 `char_length(nickname)` 同口径（UTF-16 长度会把 emoji 算两个）
      const length = Array.from(name).length;
      if (!length) return setError(t("welcome.nickname.required", { max: MAX_NICKNAME }));
      if (length > MAX_NICKNAME) {
        return setError(t("welcome.nickname.tooLong", { max: MAX_NICKNAME }));
      }
      if (await run(saveProfile, t("welcome.nickname.invalid", { max: MAX_NICKNAME }))) {
        goTo(step + 1);
      }
      return;
    }
    if (step === 1) {
      if (
        await run(async () => {
          await putJson(`${API_PREFIX}/auth/settings/notifyEmail`, { value: notify });
          patchSettings({ notifyEmail: notify });
        }, t("welcome.error.invalid"))
      ) {
        goTo(step + 1);
      }
      return;
    }

    // 第三步：可选改口令，然后标记引导完成
    if (rotate) {
      if (!currentPassword || !newPassword || !confirmPassword) {
        return setError(t("welcome.password.required"));
      }
      if (newPassword.length < MIN_PASSWORD) {
        return setError(t("welcome.password.tooShort", { min: MIN_PASSWORD }));
      }
      if (newPassword !== confirmPassword) {
        return setError(t("welcome.password.mismatch"));
      }
      if (newPassword === currentPassword) {
        return setError(t("welcome.password.same"));
      }
    }
    if (
      await run(async () => {
        if (rotate) {
          await postJson(`${API_PREFIX}/auth/password`, {
            currentPassword,
            newPassword,
          });
        }
      }, t("welcome.password.invalid"))
    ) {
      goToTotp();
    }
  };

  /**
   * 走完（或跳过）都去两步验证绑定页。
   *
   * 绑定是**独立的下一步**，不塞进本页的步骤条：它可能被系统策略强制、可能从个人中心
   * 再次进入，也可能在别的登录流程里被要求——一件事一页，退出条件才说得清。
   */
  const goToTotp = () => navigate("/setup/totp", { replace: true });

  /** 跳过：直接进下一步，已保存的部分保留（没有任何标记要写） */
  const skip = () => goToTotp();

  const pickFile = async (file: File | undefined) => {
    if (!file) return;
    setError(null);
    try {
      const image = await squareAvatar(file);
      setPick(image);
      setDropAvatar(false);
    } catch {
      // 类型不认、文件损坏、原图过大：对用户来说都是「换一张」
      setError(t("welcome.avatar.badType"));
    }
  };

  // `noUncheckedIndexedAccess` 下按下标取值可能是 undefined；步数只有三个，兜底第一步
  const current = STEPS[step] ?? STEPS[0];
  const title = t(`welcome.step.${current}`);
  const last = step === STEPS.length - 1;

  return (
    <div className="relative flex min-h-full items-start justify-center overflow-hidden bg-page px-6 py-12">
      <div aria-hidden className="login-grid pointer-events-none absolute inset-0" />

      <div className="relative w-full max-w-130 rounded-modal border border-line bg-panel p-8 shadow-panel">
        <div className="mb-4 flex items-center justify-between">
          <div aria-hidden className="h-0.5 w-8 rounded-tag bg-brand" />
          <PreferenceControls compact />
        </div>

        <div className="mb-6 flex items-center gap-3">
          <span
            aria-hidden
            className="grid h-8 w-8 shrink-0 place-items-center rounded-control border border-line-strong"
          >
            <span className="block h-2.5 w-2.5 rounded-xs bg-brand" />
          </span>
          <span className="text-title font-semibold text-ink-1">{t("app.name")}</span>
        </div>

        <h1 tabIndex={-1} className="title-display text-ink-1">
          {t("welcome.title")}
        </h1>
        <p className="mt-1 text-meta text-ink-2">{t("welcome.hint")}</p>

        {/* 进度：三格等宽，已完成的用主色实心，当前格加下划线 */}
        <ol className="mt-6 flex items-stretch gap-2" aria-label={t("welcome.steps")}>
          {STEPS.map((key, index) => {
            const done = index < step;
            const active = index === step;
            return (
              <li key={key} className="flex-1">
                <div
                  aria-current={active ? "step" : undefined}
                  className={`h-0.5 rounded-tag ${done || active ? "bg-brand" : "bg-subtle"}`}
                />
                <span
                  className={`mt-2 block text-micro ${
                    active ? "text-ink-1" : done ? "text-ink-2" : "text-ink-3"
                  }`}
                >
                  {index + 1}. {t(`welcome.step.${key}`)}
                </span>
              </li>
            );
          })}
        </ol>
        <p className="sr-only">{t("welcome.stepOf", { current: step + 1, total: STEPS.length })}</p>

        <form
          className="mt-6"
          onSubmit={(event) => {
            event.preventDefault();
            void submitStep();
          }}
        >
          <div>
            <h2 className="mb-4 text-subtitle font-medium text-ink-1">{title}</h2>

            {step === 0 ? (
              <div className="flex flex-col gap-5">
                <div>
                  <label htmlFor="welcome-nickname" className="mb-1.5 block text-meta text-ink-2">
                    {t("welcome.nickname")}
                  </label>
                  <Input
                    id="welcome-nickname"
                    value={nickname}
                    maxLength={MAX_NICKNAME}
                    showWordLimit
                    autoFocus={DESKTOP}
                    disabled={pending}
                    onChange={bind(setNickname)}
                  />
                  <p className="mt-1.5 text-micro text-ink-3">
                    {t("welcome.nickname.hint", { max: MAX_NICKNAME })}
                  </p>
                </div>

                <div className="flex items-start gap-4">
                  <div className="shrink-0 rounded-full border border-line p-0.5">
                    {pick ? (
                      <img
                        src={pick.previewUrl}
                        alt=""
                        width={64}
                        height={64}
                        className="rounded-full object-cover"
                        style={{ width: 64, height: 64 }}
                      />
                    ) : (
                      <UserAvatar size={64} />
                    )}
                  </div>
                  <div className="min-w-0">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="text-meta text-ink-2">{t("welcome.avatar")}</span>
                      <Button
                        size="mini"
                        disabled={pending}
                        onClick={() => fileRef.current?.click()}
                      >
                        {t("welcome.avatar.pick")}
                      </Button>
                      {/* 「移除」只对服务端已有的那张有意义；本次刚选的新图用「撤销」退掉 */}
                      {hasAvatar && !pick && !dropAvatar ? (
                        <Button
                          size="mini"
                          type="text"
                          disabled={pending}
                          onClick={() => setDropAvatar(true)}
                        >
                          {t("welcome.avatar.remove")}
                        </Button>
                      ) : null}
                      {pick || dropAvatar ? (
                        <Button
                          size="mini"
                          type="text"
                          disabled={pending}
                          onClick={() => {
                            setPick(null);
                            setDropAvatar(false);
                          }}
                        >
                          {t("welcome.avatar.undo")}
                        </Button>
                      ) : null}
                    </div>
                    <p className="mt-1.5 max-w-[46ch] text-micro text-ink-3">
                      {dropAvatar
                        ? t("welcome.avatar.removed")
                        : t("welcome.avatar.hint", { size: AVATAR_SIZE })}
                    </p>
                    <input
                      ref={fileRef}
                      type="file"
                      accept="image/png,image/jpeg,image/webp"
                      className="hidden"
                      onChange={(event) => {
                        const file = event.target.files?.[0];
                        // 同一个文件再选一次也要触发 onChange
                        event.target.value = "";
                        void pickFile(file);
                      }}
                    />
                  </div>
                </div>
              </div>
            ) : null}

            {step === 1 ? (
              <div className="flex flex-col gap-3">
                <div className="flex items-start gap-2.5 rounded-control border border-line bg-subtle/60 px-3 py-3">
                  <Checkbox checked={notify} disabled={pending} onChange={bind(setNotify)}>
                    {t("welcome.notify.label")}
                  </Checkbox>
                </div>
                <p className="text-micro text-ink-3">{t("welcome.notify.hint")}</p>
              </div>
            ) : null}

            {step === 2 ? (
              <div className="flex flex-col gap-4">
                <p className="text-meta text-ink-2">{t("welcome.password.hint")}</p>
                <Radio.Group
                  value={rotate ? "rotate" : "keep"}
                  disabled={pending}
                  onChange={bind((value: string) => setRotate(value === "rotate"))}
                >
                  <Radio value="keep">{t("welcome.password.keep")}</Radio>
                  <Radio value="rotate">{t("welcome.password.rotate")}</Radio>
                </Radio.Group>

                {rotate ? (
                  <div className="flex flex-col gap-3">
                    <div>
                      <label
                        htmlFor="welcome-current"
                        className="mb-1.5 block text-meta text-ink-2"
                      >
                        {t("welcome.password.current")}
                      </label>
                      <Input.Password
                        id="welcome-current"
                        value={currentPassword}
                        autoComplete="current-password"
                        disabled={pending}
                        onChange={bind(setCurrentPassword)}
                      />
                    </div>
                    <div>
                      <label htmlFor="welcome-new" className="mb-1.5 block text-meta text-ink-2">
                        {t("welcome.password.next")}
                      </label>
                      <Input.Password
                        id="welcome-new"
                        value={newPassword}
                        autoComplete="new-password"
                        disabled={pending}
                        onChange={bind(setNewPassword)}
                      />
                    </div>
                    <div>
                      <label
                        htmlFor="welcome-confirm"
                        className="mb-1.5 block text-meta text-ink-2"
                      >
                        {t("welcome.password.confirm")}
                      </label>
                      <Input.Password
                        id="welcome-confirm"
                        value={confirmPassword}
                        autoComplete="new-password"
                        disabled={pending}
                        onChange={bind(setConfirmPassword)}
                      />
                    </div>
                  </div>
                ) : null}
              </div>
            ) : null}
          </div>

          {error ? (
            <p role="alert" className="mt-4 text-meta text-danger">
              {error}
            </p>
          ) : null}

          <div className="mt-6 flex items-center justify-between gap-3">
            <Button type="text" size="small" disabled={pending} onClick={() => void skip()}>
              {t("welcome.skip")}
            </Button>
            <div className="flex items-center gap-2">
              {step > 0 ? (
                <Button disabled={pending} onClick={() => goTo(step - 1)}>
                  {t("welcome.back")}
                </Button>
              ) : null}
              <Button
                type="primary"
                htmlType="submit"
                loading={pending}
                disabled={pending}
                style={{ minWidth: 112 }}
              >
                {last ? t("welcome.finish") : t("welcome.next")}
              </Button>
            </div>
          </div>
        </form>
      </div>
    </div>
  );
}
