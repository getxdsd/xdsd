/**
 * 个人中心里的「两步验证」区块
 *
 * 三件事：看状态、去绑定、解绑/重生成恢复码。
 *
 * 解绑与重生成都要求**口令 + 当前码**：会话本身证明不了本人（可能是别人摸到的电脑），
 * 而这两件事都能让第二因子失效。弹窗里一次收齐，不做「先点确认再输一次」的往返。
 *
 * 系统强制启用时不允许解绑：那个开关的意义就是「谁都不能关掉它」。
 */

import { Button, Form, Input, Message, Modal } from "@arco-design/web-react";
import { IconSafe } from "@arco-design/web-react/icon";
import { useCallback, useEffect, useState } from "react";
import { useNavigate } from "react-router";

import type {
  DisableTotpRequest,
  RegenerateRecoveryRequest,
  TotpRecoveryCodesView,
  TotpStatusView,
} from "#/bindings";
import { useI18n } from "@/i18n";
import { API_PREFIX } from "@/infra/env";
import { deleteWithBody, errorMessage, getJson, postJson } from "@/infra/http";

/** 弹窗要做什么：解绑，还是重生成恢复码 */
type Action = "disable" | "recovery";

export default function TotpSection() {
  const { t } = useI18n();
  const navigate = useNavigate();
  const [status, setStatus] = useState<TotpStatusView | null>(null);
  const [action, setAction] = useState<Action | null>(null);
  const [pending, setPending] = useState(false);
  /** 重生成后的明文恢复码：只在弹窗里显示一次 */
  const [codes, setCodes] = useState<string[] | null>(null);
  const [form] = Form.useForm<{ password: string; code: string }>();

  const load = useCallback(async () => {
    try {
      setStatus(await getJson<TotpStatusView>(`${API_PREFIX}/auth/totp`));
    } catch {
      // 读不到状态就不显示这一块，别在个人中心里摆一个报错——这不是主路径
      setStatus(null);
    }
  }, []);

  useEffect(() => {
    void load();
  }, [load]);

  const open = (next: Action) => {
    form.resetFields();
    setCodes(null);
    setAction(next);
  };

  const submit = async () => {
    let values: { password: string; code: string };
    try {
      values = await form.validate();
    } catch {
      return;
    }
    setPending(true);
    try {
      if (action === "disable") {
        await deleteWithBody<void>(`${API_PREFIX}/auth/totp`, {
          password: values.password,
          code: values.code.trim(),
        } satisfies DisableTotpRequest);
        Message.success(t("profile.totp.disabled"));
        setAction(null);
        await load();
      } else if (action === "recovery") {
        const result = await postJson<TotpRecoveryCodesView>(`${API_PREFIX}/auth/totp/recovery`, {
          password: values.password,
          code: values.code.trim(),
        } satisfies RegenerateRecoveryRequest);
        setCodes(result.codes);
        await load();
      }
    } catch (err) {
      Message.error(errorMessage(err));
    } finally {
      setPending(false);
    }
  };

  if (!status) return null;

  return (
    <section className="rounded-panel border border-line bg-panel shadow-panel">
      <header className="border-b border-line-faint px-5 py-3">
        <h2 className="title-section flex items-center gap-2 text-ink-1">
          <IconSafe />
          {t("profile.totp.title")}
        </h2>
        <p className="mt-1 text-meta text-ink-3">{t("profile.totp.hint")}</p>
      </header>
      <div className="flex flex-col gap-3 px-5 py-4">
        <div className="flex flex-wrap items-center gap-3">
          <span className="text-meta text-ink-2">
            {status.enrolled ? t("profile.totp.state.on") : t("profile.totp.state.off")}
          </span>
          {status.enrolled ? (
            <span className="text-micro text-ink-3">
              {t("profile.totp.remaining", { count: status.remainingRecoveryCodes })}
            </span>
          ) : null}
          {status.lockedUntil ? (
            <span className="text-micro text-danger">{t("profile.totp.locked")}</span>
          ) : null}
        </div>

        {/*
          恢复码用光这件事必须显眼：它是「第二因子只剩手机一条路」的状态，
          用户不会自己去数还剩几枚，等手机丢了才发现就晚了。
        */}
        {status.enrolled && status.remainingRecoveryCodes === 0 ? (
          <p className="rounded-control border border-warn/40 bg-warn-soft px-3 py-2 text-meta text-ink-1">
            {t("profile.totp.recovery.empty")}
          </p>
        ) : null}

        {status.required && !status.enrolled ? (
          <p className="rounded-control bg-subtle px-3 py-2 text-meta text-ink-2">
            {t("profile.totp.required")}
          </p>
        ) : null}

        <div className="flex flex-wrap items-center gap-2">
          {status.enrolled ? (
            <>
              <Button onClick={() => open("recovery")}>{t("profile.totp.regenerate")}</Button>
              <Button
                status="danger"
                type="text"
                // 强制启用时不给解绑：那个开关的意义就是谁都不能关掉它
                disabled={status.required}
                onClick={() => open("disable")}
              >
                {t("profile.totp.disable")}
              </Button>
            </>
          ) : (
            <Button type="primary" onClick={() => navigate("/setup/totp")}>
              {t("profile.totp.enable")}
            </Button>
          )}
        </div>
      </div>

      <Modal
        title={action === "disable" ? t("profile.totp.disable") : t("profile.totp.regenerate")}
        visible={action !== null}
        footer={null}
        onCancel={() => setAction(null)}
        style={{ width: 420 }}
      >
        {codes ? (
          <div className="flex flex-col gap-3">
            <p className="text-meta text-ink-2">{t("profile.totp.recovery.hint")}</p>
            <ul className="grid grid-cols-2 gap-2 rounded-control bg-subtle px-4 py-3 font-mono text-body text-ink-1">
              {codes.map((code) => (
                <li key={code}>{code}</li>
              ))}
            </ul>
            <Button type="primary" onClick={() => setAction(null)}>
              {t("profile.totp.recovery.saved")}
            </Button>
          </div>
        ) : (
          <Form form={form} layout="vertical" onSubmit={() => void submit()}>
            <p className="mb-4 text-meta text-ink-3">{t("profile.totp.confirm.hint")}</p>
            <Form.Item
              label={t("profile.password.current")}
              field="password"
              rules={[{ required: true, message: t("profile.password.current.required") }]}
            >
              <Input.Password autoComplete="current-password" />
            </Form.Item>
            <Form.Item
              label={t("profile.totp.code")}
              field="code"
              rules={[{ required: true, message: t("profile.totp.code.required") }]}
            >
              <Input autoComplete="one-time-code" inputMode="numeric" maxLength={19} />
            </Form.Item>
            <Button type="primary" htmlType="submit" long loading={pending} disabled={pending}>
              {t("profile.totp.submit")}
            </Button>
          </Form>
        )}
      </Modal>
    </section>
  );
}
