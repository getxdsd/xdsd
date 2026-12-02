/**
 * 空间改名弹窗
 *
 * 放在「空间管理」列表里，和「删除」并列——两者都是**对空间这个实体**的元数据操作，
 * 不该一个在列表、一个要先进空间。
 *
 * 界面上必须写清影响面：`name` 是外部标识，`namespace::resolve` 允许客户端按 name 认
 * 空间（gRPC 注册 / ADS 建流 / Config 订阅都走它）。改名后仍用旧名字连着的实例会解析
 * 失败、落到默认空间。服务端不拦，所以这句提示是唯一一次提醒的机会。
 */

import { Button, Form, Input, Message, Modal } from "@arco-design/web-react";
import { useEffect, useState } from "react";

import type { NamespaceView, RenameNamespaceRequest } from "#/bindings";
import { useI18n } from "@/i18n";
import { API_PREFIX } from "@/infra/env";
import { errorMessage, HttpError, patchJson } from "@/infra/http";

export default function RenameNamespaceDialog({
  namespace,
  onClose,
  onRenamed,
}: {
  /** 要改名的空间；`null` = 关闭 */
  namespace: NamespaceView | null;
  onClose: () => void;
  onRenamed: () => void;
}) {
  const { t } = useI18n();
  const [form] = Form.useForm<{ name: string }>();
  const [submitting, setSubmitting] = useState(false);

  // 每次换目标都把表单重置成当前名字：沿用上一次的输入会让人以为改的是别的空间
  useEffect(() => {
    if (namespace) form.setFieldsValue({ name: namespace.name });
  }, [namespace, form]);

  const submit = async () => {
    if (!namespace) return;
    let values: { name: string };
    try {
      values = await form.validate();
    } catch {
      return;
    }
    const next = values.name.trim();
    if (next === namespace.name) {
      onClose();
      return;
    }
    setSubmitting(true);
    try {
      await patchJson<NamespaceView>(`${API_PREFIX}/namespaces/${namespace.id}`, {
        name: next,
      } satisfies RenameNamespaceRequest);
      Message.success(t("nsRename.done"));
      onRenamed();
    } catch (err) {
      if (err instanceof HttpError && err.status === 409) {
        Message.error(t("nsRename.taken"));
      } else {
        Message.error(errorMessage(err));
      }
    } finally {
      setSubmitting(false);
    }
  };

  const close = () => onClose();

  return (
    <Modal
      title={t("nsRename.title")}
      visible={namespace !== null}
      onCancel={close}
      style={{ width: 520 }}
      maskClosable={false}
      footer={
        <div className="flex justify-end gap-2">
          <Button onClick={close} disabled={submitting}>
            {t("common.cancel")}
          </Button>
          <Button type="primary" loading={submitting} onClick={submit}>
            {t("nsRename.submit")}
          </Button>
        </div>
      }
    >
      <div className="flex flex-col gap-3">
        <p className="text-meta text-ink-2">{t("nsRename.hint")}</p>
        <div className="rounded-control border border-line-faint bg-subtle px-3 py-2 text-micro text-ink-2">
          {t("nsRename.risk")}
        </div>
        <Form form={form} layout="vertical">
          <Form.Item
            label={t("nsRename.name")}
            field="name"
            rules={[{ required: true, message: t("nsRename.name") }]}
          >
            <Input autoComplete="off" spellCheck={false} disabled={submitting} />
          </Form.Item>
        </Form>
      </div>
    </Modal>
  );
}
