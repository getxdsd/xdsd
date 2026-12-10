/**
 * 个人中心：昵称、口令、两步验证
 *
 * 顶栏那个「头像 + 昵称」点进来就是这里。所有接口都只作用于**当前会话**：
 * `PUT /auth/profile` 改昵称、`POST /auth/password` 改口令（要验当前口令，证明是本人）。
 *
 * 头像也在这里换（`PUT /auth/avatar` / `DELETE /auth/avatar`）：写入是幂等的整体替换，
 * 裁剪在客户端做掉（`squareAvatar`），服务端只收一张方图。
 *
 * 两步验证的状态与解绑在 `TotpSection` 里：绑定要扫码 + 验码，那是整整一页的事，
 * 所以「启用」跳 `/setup/totp`，这里只留入口与解绑。
 *
 * 「登录会话」在 `SessionList` 里：列出自己名下还开着的会话与 CI 令牌，可逐条下线。
 *
 * 改完昵称就地刷新 store 里的 user，顶栏与侧栏立刻跟着变，不用等下次会话。
 */

import { Button, Form, Input, Message } from "@arco-design/web-react";
import { IconLock, IconUser } from "@arco-design/web-react/icon";
import { useRef, useState } from "react";

import type { AvatarView, ChangePasswordRequest, UpdateProfileRequest, UserView } from "#/bindings";
import NoneValue from "@/components/NoneValue";
import PageShell from "@/components/PageShell";
import SessionList from "@/components/SessionList";
import TotpSection from "@/components/TotpSection";
import UserAvatar from "@/components/UserAvatar";
import { useI18n } from "@/i18n";
import { API_PREFIX } from "@/infra/env";
import { deleteJson, errorMessage, HttpError, postJson, putBinary, putJson } from "@/infra/http";
import { squareAvatar } from "@/infra/image";
import { useRuntimeStore } from "@/stores/runtime";

/** 后端口令下限：8 位（与建号时一致） */
const PASSWORD_MIN = 8;

export default function ProfilePage() {
  const { t } = useI18n();
  const user = useRuntimeStore((state) => state.user);
  const setUser = useRuntimeStore((state) => state.setUser);

  const [nicknameForm] = Form.useForm<{ nickname: string }>();
  const [savingNickname, setSavingNickname] = useState(false);

  const [passwordForm] = Form.useForm<{ currentPassword: string; newPassword: string }>();
  const [savingPassword, setSavingPassword] = useState(false);

  const avatar = useRuntimeStore((state) => state.avatar);
  const setAvatar = useRuntimeStore((state) => state.setAvatar);
  const [savingAvatar, setSavingAvatar] = useState(false);
  const fileInput = useRef<HTMLInputElement>(null);

  /** 选图：先在客户端裁成方图再上传，服务端只收成品 */
  const pickAvatar = async (file: File | undefined) => {
    if (!file) return;
    setSavingAvatar(true);
    try {
      const image = await squareAvatar(file);
      try {
        const view = await putBinary<AvatarView>(
          `${API_PREFIX}/auth/avatar`,
          image.blob,
          image.mimeType,
        );
        setAvatar(view);
        Message.success(t("profile.avatar.done"));
      } finally {
        // 这里只上传，不预览：对象地址不用就得立刻收掉，否则每换一张泄漏一张
        URL.revokeObjectURL(image.previewUrl);
      }
    } catch (err) {
      // 类型不认、图损坏、原图过大：对用户来说都是「换一张」
      if (err instanceof HttpError && err.code === "payload_too_large") {
        Message.error(t("profile.avatar.tooLarge"));
      } else if (err instanceof HttpError && err.code === "unsupported_media_type") {
        Message.error(t("profile.avatar.badType"));
      } else {
        Message.error(errorMessage(err));
      }
    } finally {
      setSavingAvatar(false);
      // 清空 value：否则选同一个文件不会再触发 change
      if (fileInput.current) fileInput.current.value = "";
    }
  };

  const dropAvatar = async () => {
    setSavingAvatar(true);
    try {
      await deleteJson<void>(`${API_PREFIX}/auth/avatar`);
      setAvatar(null);
      Message.success(t("profile.avatar.removed"));
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setSavingAvatar(false);
    }
  };

  const saveNickname = async () => {
    let values: { nickname: string };
    try {
      values = await nicknameForm.validate();
    } catch {
      return;
    }
    setSavingNickname(true);
    try {
      const updated = await putJson<UserView>(`${API_PREFIX}/auth/profile`, {
        nickname: values.nickname.trim() || null,
      } satisfies UpdateProfileRequest);
      // 就地更新：顶栏/侧栏读的是同一份 store，不需要重新拉会话
      if (user) setUser({ ...user, nickname: updated.nickname });
      Message.success(t("profile.nickname.done"));
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setSavingNickname(false);
    }
  };

  const savePassword = async () => {
    let values: { currentPassword: string; newPassword: string };
    try {
      values = await passwordForm.validate();
    } catch {
      return;
    }
    if (values.newPassword.length < PASSWORD_MIN) {
      Message.error(t("profile.password.tooShort", { min: PASSWORD_MIN }));
      return;
    }
    setSavingPassword(true);
    try {
      await postJson<unknown>(`${API_PREFIX}/auth/password`, {
        currentPassword: values.currentPassword,
        newPassword: values.newPassword,
      } satisfies ChangePasswordRequest);
      passwordForm.resetFields();
      Message.success(t("profile.password.done"));
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setSavingPassword(false);
    }
  };

  return (
    <PageShell title={t("profile.title")} description={t("profile.description")}>
      <section className="rounded-panel border border-line bg-panel shadow-panel">
        <header className="border-b border-line-faint px-5 py-3">
          <h2 className="title-section flex items-center gap-2 text-ink-1">
            <IconUser />
            {t("profile.nickname.title")}
          </h2>
          <p className="mt-1 text-meta text-ink-3">{t("profile.nickname.hint")}</p>
        </header>
        <div className="flex flex-col gap-3 px-5 py-4">
          <div className="flex items-center gap-3">
            <UserAvatar size={56} />
            <div className="flex flex-col gap-1">
              <span className="text-micro text-ink-3">{t("profile.avatar")}</span>
              <span className="flex items-center gap-1">
                <Button
                  size="small"
                  loading={savingAvatar}
                  onClick={() => fileInput.current?.click()}
                >
                  {avatar ? t("profile.avatar.change") : t("profile.avatar.upload")}
                </Button>
                {avatar ? (
                  <Button
                    size="small"
                    type="text"
                    status="danger"
                    disabled={savingAvatar}
                    onClick={() => void dropAvatar()}
                  >
                    {t("profile.avatar.remove")}
                  </Button>
                ) : null}
              </span>
            </div>
            <input
              ref={fileInput}
              type="file"
              accept="image/png,image/jpeg,image/webp"
              className="hidden"
              onChange={(event) => void pickAvatar(event.target.files?.[0])}
            />
          </div>
          <dl className="flex flex-col gap-1">
            <dt className="text-micro text-ink-3">{t("profile.email")}</dt>
            <dd className="text-body text-ink-1">{user?.email ?? <NoneValue />}</dd>
          </dl>
          <Form
            form={nicknameForm}
            layout="inline"
            className="items-end"
            initialValues={{ nickname: user?.nickname ?? "" }}
          >
            <Form.Item
              label={t("profile.nickname")}
              field="nickname"
              className="min-w-[260px]"
              rules={[{ maxLength: 32, message: t("profile.nickname.tooLong") }]}
            >
              <Input placeholder={t("profile.nickname.placeholder")} allowClear />
            </Form.Item>
            <Form.Item>
              <Button type="primary" loading={savingNickname} onClick={saveNickname}>
                {t("profile.save")}
              </Button>
            </Form.Item>
          </Form>
        </div>
      </section>

      <section className="rounded-panel border border-line bg-panel shadow-panel">
        <header className="border-b border-line-faint px-5 py-3">
          <h2 className="title-section flex items-center gap-2 text-ink-1">
            <IconLock />
            {t("profile.password.title")}
          </h2>
          <p className="mt-1 text-meta text-ink-3">{t("profile.password.hint")}</p>
        </header>
        <Form
          form={passwordForm}
          layout="vertical"
          className="max-w-[380px] px-5 py-4"
          onSubmit={savePassword}
        >
          <Form.Item
            label={t("profile.password.current")}
            field="currentPassword"
            rules={[{ required: true, message: t("profile.password.current.required") }]}
          >
            <Input.Password autoComplete="current-password" />
          </Form.Item>
          <Form.Item
            label={t("profile.password.new")}
            field="newPassword"
            extra={t("profile.password.rule", { min: PASSWORD_MIN })}
            rules={[{ required: true, message: t("profile.password.required") }]}
          >
            <Input.Password autoComplete="new-password" />
          </Form.Item>
          <Button type="primary" htmlType="submit" loading={savingPassword}>
            {t("profile.password.submit")}
          </Button>
        </Form>
      </section>

      <TotpSection />

      <SessionList />
    </PageShell>
  );
}
