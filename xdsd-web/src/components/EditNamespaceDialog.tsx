/**
 * 空间编辑弹窗：名称和标签选择器放在同一个编辑器里。
 *
 * 这两项都是空间元数据，但影响面不同：
 * - 名称是外部标识，改名后仍用旧名字连接的客户端需要同步更新；
 * - selector 决定之后的注册归属，已有实例不会自动迁移。
 *
 * 两者都可以单独改、也可以一起改；selector 清空表示不再按标签归属。
 */

import { Button, Form, Input, Message, Modal } from "@arco-design/web-react";
import { useEffect, useState } from "react";

import type { NamespaceView, UpdateNamespaceRequest } from "#/bindings";
import { useI18n } from "@/i18n";
import { API_PREFIX } from "@/infra/env";
import { errorMessage, HttpError, patchJson } from "@/infra/http";

/** 与创建页一致：小写字母/数字开头结尾，中间允许连字符，总长 1~32 */
const NAME_PATTERN = /^[a-z0-9]([a-z0-9-]{0,30}[a-z0-9])?$/;

export default function EditNamespaceDialog({
  namespace,
  onClose,
  onUpdated,
}: {
  /** 要编辑的空间；`null` = 关闭 */
  namespace: NamespaceView | null;
  onClose: () => void;
  onUpdated: () => void;
}) {
  const { t } = useI18n();
  const [form] = Form.useForm<{ name: string; selector: string }>();
  const [submitting, setSubmitting] = useState(false);

  // 每次换目标都重置成当前值；沿用上一次输入会让人以为改的是另一个空间
  useEffect(() => {
    if (namespace) {
      form.setFieldsValue({
        name: namespace.name,
        selector: namespace.selector ?? "",
      });
    }
  }, [namespace, form]);

  const submit = async () => {
    if (!namespace) return;
    let values: { name: string; selector: string };
    try {
      values = await form.validate();
    } catch {
      return;
    }
    const nextName = values.name.trim();
    const nextSelector = values.selector.trim();
    if (nextName === namespace.name && nextSelector === (namespace.selector ?? "")) {
      onClose();
      return;
    }
    const body: UpdateNamespaceRequest = {};
    if (nextName !== namespace.name) body.name = nextName;
    if (nextSelector !== (namespace.selector ?? "")) body.selector = nextSelector;
    setSubmitting(true);
    try {
      await patchJson<NamespaceView>(`${API_PREFIX}/namespaces/${namespace.id}`, body);
      Message.success(t("nsEdit.done"));
      onUpdated();
    } catch (err) {
      if (err instanceof HttpError && err.status === 409) {
        Message.error(t("nsEdit.taken"));
      } else if (err instanceof HttpError && err.code === "invalid_selector") {
        Message.error(t("nsEdit.invalidSelector"));
      } else {
        Message.error(errorMessage(err));
      }
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Modal
      title={t("nsEdit.title")}
      visible={namespace !== null}
      onCancel={onClose}
      style={{ width: 560 }}
      maskClosable={false}
      footer={
        <div className="flex justify-end gap-2">
          <Button onClick={onClose} disabled={submitting}>
            {t("common.cancel")}
          </Button>
          <Button type="primary" loading={submitting} onClick={submit}>
            {t("nsEdit.submit")}
          </Button>
        </div>
      }
    >
      <Form form={form} layout="vertical">
        <Form.Item
          label={t("nsEdit.name")}
          field="name"
          extra={t("nsEdit.nameRisk")}
          rules={[
            { required: true, message: t("nsEdit.nameRequired") },
            { match: NAME_PATTERN, message: t("namespace.create.name.invalid") },
          ]}
        >
          <Input autoComplete="off" spellCheck={false} disabled={submitting} />
        </Form.Item>
        <Form.Item label={t("nsEdit.selector")} field="selector" extra={t("nsEdit.selectorHint")}>
          <Input
            placeholder="env=prod,team=infra"
            autoComplete="off"
            spellCheck={false}
            disabled={submitting}
            allowClear
          />
        </Form.Item>
      </Form>
    </Modal>
  );
}
