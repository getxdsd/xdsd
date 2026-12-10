/**
 * 配置 · 组合 tab
 *
 * 组合是**纯关系单元**：不持有内容，只按 key 引用若干 base 配置、按顺序拼接成一份
 * 产出。所以这里没有 YAML 编辑器，只有「成员与顺序」。
 *
 * 两个容易踩的点，界面上都显式处理：
 * - 成员按 position 拼接，**顺序就是语义**——所以不给多选下拉，而是有序列表 +
 *   上移/下移；
 * - 引用的 base 被删或过期时，成员不自动消失（管理面要看得见），但会标成
 *   `missing` / `expired`，拼接时跳过。展开预览里能看到到底跳过了谁。
 */

import {
  Button,
  Form,
  Input,
  Message,
  Modal,
  Select,
  Table,
  type TableColumnProps,
  Tabs,
} from "@arco-design/web-react";
import {
  IconArrowDown,
  IconArrowUp,
  IconDelete,
  IconEye,
  IconPlus,
  IconRefresh,
  IconSearch,
} from "@arco-design/web-react/icon";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import type {
  CombinedListResponse,
  CombinedView,
  ConfigListResponse,
  ResolvedCombinedResponse,
  UpdateCombinedRequest,
} from "#/bindings";
import { CodeBlock } from "@/components/CodeEditor";
import { useI18n } from "@/i18n";
import { can } from "@/iam";
import { formatStamp } from "@/infra/datetime";
import { API_PREFIX } from "@/infra/env";
import { deleteJson, errorMessage, getJson, HttpError, postJson, putJson } from "@/infra/http";
import { generateTypes, type TypeLang } from "@/infra/schema-types";
import { useRuntimeStore } from "@/stores/runtime";

export default function CombinedTab({ nsId, focusId }: { nsId: string; focusId: string | null }) {
  const { t } = useI18n();
  const permissions = useRuntimeStore((state) => state.permissions);
  const canWrite = can(permissions, nsId, "config", "write");

  const [combineds, setCombineds] = useState<CombinedView[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [keyword, setKeyword] = useState("");

  /** 可选的 base 配置 key（成员候选） */
  const [candidates, setCandidates] = useState<string[]>([]);

  /** 编排中的组合：`"new"` 或具体一条 */
  const [editing, setEditing] = useState<CombinedView | "new" | null>(null);
  const [draftMembers, setDraftMembers] = useState<string[]>([]);
  const [saving, setSaving] = useState(false);
  const [form] = Form.useForm<{ key: string }>();

  /** 展开预览里当前看的语言 */
  const [typeLang, setTypeLang] = useState<TypeLang>("ts");
  /** 展开预览 */
  const [resolved, setResolved] = useState<(ResolvedCombinedResponse & { key: string }) | null>(
    null,
  );

  // 结构定义跟着展开结果走：resolved 一变就重算，不额外存状态
  const types = useMemo(
    () => generateTypes(resolved?.value ?? null, resolved?.key ?? "Config", resolved?.yaml),
    [resolved],
  );
  const [resolveLoading, setResolveLoading] = useState(false);
  /** 连点两次「展开」时只认最后一次响应 */
  const resolveRequestId = useRef(0);

  const load = useCallback(async () => {
    setError(null);
    try {
      const payload = await getJson<CombinedListResponse>(
        `${API_PREFIX}/namespaces/${nsId}/combined`,
      );
      setCombineds(payload.combineds);
    } catch (err) {
      setError(errorMessage(err));
    }
  }, [nsId]);

  /** 成员候选：同空间的 base 配置 key */
  const loadCandidates = useCallback(async () => {
    try {
      const payload = await getJson<ConfigListResponse>(`${API_PREFIX}/namespaces/${nsId}/configs`);
      setCandidates(payload.configs.map((config) => config.key));
    } catch {
      // 候选拉不到不影响已有成员的查看与保存，只是加不了新成员
      setCandidates([]);
    }
  }, [nsId]);

  useEffect(() => {
    void load();
    void loadCandidates();
  }, [load, loadCandidates]);

  // 深链的 focusId 只消费一次：否则列表每次刷新都会覆盖用户刚输入的搜索关键字
  const focusedId = useRef<string | null>(null);
  useEffect(() => {
    if (!focusId || !combineds || focusedId.current === focusId) return;
    const target = combineds.find((item) => item.id === focusId);
    if (!target) return;
    focusedId.current = focusId;
    setKeyword(target.key);
  }, [combineds, focusId]);

  const openEditor = (target: CombinedView | "new") => {
    setEditing(target);
    if (target === "new") {
      form.setFieldsValue({ key: "" });
      setDraftMembers([]);
    } else {
      form.setFieldsValue({ key: target.key });
      setDraftMembers(target.members.map((member) => member.key));
    }
    void loadCandidates();
  };

  const addMember = (key: string) => {
    if (!key || draftMembers.includes(key)) return;
    setDraftMembers((current) => [...current, key]);
  };

  const moveMember = (index: number, delta: number) => {
    setDraftMembers((current) => {
      const next = [...current];
      const to = index + delta;
      const moving = next[index];
      const swapped = next[to];
      if (moving === undefined || swapped === undefined) return current;
      next[index] = swapped;
      next[to] = moving;
      return next;
    });
  };

  const submitEditor = async () => {
    let values: { key: string };
    try {
      values = await form.validate();
    } catch {
      return;
    }
    setSaving(true);
    try {
      if (editing === "new") {
        await postJson<CombinedView>(`${API_PREFIX}/namespaces/${nsId}/combined`, {
          key: values.key.trim(),
          members: draftMembers,
        });
      } else if (editing) {
        await putJson<CombinedView>(`${API_PREFIX}/namespaces/${nsId}/combined/${editing.id}`, {
          key: values.key.trim(),
          rev: editing.rev,
          members: draftMembers,
        } satisfies UpdateCombinedRequest);
      }
      Message.success(t("configs.combined.save.done"));
      setEditing(null);
      void load();
    } catch (err) {
      if (err instanceof HttpError && err.status === 409) {
        Message.error(t("configs.combined.conflict"));
        setEditing(null);
        void load();
      } else {
        Message.error(errorMessage(err));
      }
    } finally {
      setSaving(false);
    }
  };

  const resolve = async (combined: CombinedView) => {
    const requestId = ++resolveRequestId.current;
    setResolveLoading(true);
    try {
      const payload = await getJson<ResolvedCombinedResponse>(
        `${API_PREFIX}/namespaces/${nsId}/combined/${combined.id}/resolved`,
      );
      if (requestId === resolveRequestId.current) setResolved({ ...payload, key: combined.key });
    } catch (err) {
      if (requestId === resolveRequestId.current) Message.error(errorMessage(err));
    } finally {
      if (requestId === resolveRequestId.current) setResolveLoading(false);
    }
  };

  const toggleDisabled = async (combined: CombinedView) => {
    try {
      await postJson<CombinedView>(
        `${API_PREFIX}/namespaces/${nsId}/combined/${combined.id}/disable`,
        { disabled: combined.disabledAt === null },
      );
      Message.success(
        combined.disabledAt === null
          ? t("configs.combined.disable.done")
          : t("configs.combined.enable.done"),
      );
      void load();
    } catch (err) {
      Message.error(errorMessage(err));
    }
  };

  const remove = (combined: CombinedView) => {
    Modal.confirm({
      title: t("configs.combined.remove.title"),
      content: (
        <div className="flex flex-col gap-1">
          <span>{t("configs.combined.remove.confirm", { key: combined.key })}</span>
          <span className="text-meta text-ink-3">{t("configs.combined.remove.hint")}</span>
        </div>
      ),
      okText: t("configs.combined.remove"),
      cancelText: t("common.cancel"),
      okButtonProps: { status: "danger" },
      onOk: async () => {
        try {
          await deleteJson<null>(`${API_PREFIX}/namespaces/${nsId}/combined/${combined.id}`);
          Message.success(t("configs.combined.remove.done"));
          void load();
        } catch (err) {
          Message.error(errorMessage(err));
        }
      },
    });
  };

  const filtered = useMemo(() => {
    if (!combineds) return null;
    const needle = keyword.trim().toLowerCase();
    if (!needle) return combineds;
    return combineds.filter((item) => item.key.toLowerCase().includes(needle));
  }, [combineds, keyword]);

  /** 成员状态标签的色调 */
  const memberTone = (state: string) =>
    state === "active" ? "bg-ok-soft" : state === "expired" ? "bg-warn-soft" : "bg-danger-soft";

  /** 成员状态的说明文案：state 是后端给的字符串，认不出来按「缺失」处理 */
  const memberLabel = (state: string) => {
    if (state === "active") return t("configs.combined.member.active");
    if (state === "expired") return t("configs.combined.member.expired");
    return t("configs.combined.member.missing");
  };

  const columns: TableColumnProps<CombinedView>[] = [
    {
      title: t("configs.combined.col.key"),
      dataIndex: "key",
      width: 220,
      render: (key: string, record) => (
        <button
          type="button"
          className="text-left font-mono text-body text-brand hover:underline"
          onClick={() => openEditor(record)}
        >
          {key}
        </button>
      ),
    },
    {
      // 表头只写「成员」：「按顺序拼接」那一长串在窄列里会竖排成六行
      title: (
        <span title={t("configs.combined.col.membersHint")}>
          {t("configs.combined.col.members")}
        </span>
      ),
      width: 260,
      render: (_: unknown, record) => (
        <span className="flex flex-wrap items-center gap-1">
          {record.members.length === 0 ? (
            <span className="text-meta text-ink-3">{t("configs.combined.members.empty")}</span>
          ) : (
            record.members.map((member) => (
              <span
                key={member.key}
                className={`inline-flex h-5 items-center rounded-tag px-1.5 font-mono text-micro text-ink-2 ${memberTone(member.state)}`}
                title={memberLabel(member.state)}
              >
                {member.key}
              </span>
            ))
          )}
        </span>
      ),
    },
    {
      title: t("configs.combined.col.state"),
      width: 110,
      render: (_: unknown, record) =>
        record.disabledAt === null ? (
          <span className="inline-flex h-5 items-center gap-1 rounded-tag bg-ok-soft px-1.5 text-micro font-medium text-ink-1">
            <span className="size-1.5 rounded-full bg-ok" aria-hidden />
            {t("configs.combined.state.active")}
          </span>
        ) : (
          <span className="inline-flex h-5 items-center gap-1 rounded-tag bg-idle-soft px-1.5 text-micro font-medium text-ink-1">
            <span className="size-1.5 rounded-full bg-idle" aria-hidden />
            {t("configs.combined.state.disabled")}
          </span>
        ),
    },
    {
      title: t("configs.combined.col.updated"),
      dataIndex: "updatedAt",
      width: 168,
      render: (value: string) => (
        <span className="tnum text-meta text-ink-2">{formatStamp(value)}</span>
      ),
    },
    {
      title: t("configs.combined.col.actions"),
      width: 250,
      render: (_: unknown, record) => (
        <span className="flex items-center gap-0.5">
          <Button
            type="text"
            size="small"
            icon={<IconEye />}
            loading={resolveLoading}
            onClick={() => void resolve(record)}
          >
            {t("configs.combined.resolve")}
          </Button>
          <Button
            type="text"
            size="small"
            disabled={!canWrite}
            onClick={() => void toggleDisabled(record)}
          >
            {record.disabledAt === null
              ? t("configs.combined.disable")
              : t("configs.combined.enable")}
          </Button>
          <Button
            type="text"
            size="small"
            status="danger"
            disabled={!canWrite}
            onClick={() => remove(record)}
            aria-label={t("configs.combined.remove")}
          >
            <IconDelete />
          </Button>
        </span>
      ),
    },
  ];

  return (
    <>
      <div className="rounded-panel border border-line bg-panel shadow-panel">
        <div className="flex flex-wrap items-center gap-3 border-b border-line-faint px-5 py-3">
          <Input
            allowClear
            size="small"
            style={{ width: 240 }}
            prefix={<IconSearch />}
            placeholder={t("configs.combined.search")}
            value={keyword}
            onChange={setKeyword}
          />
          <span className="text-micro text-ink-3">
            {filtered ? t("configs.combined.count", { count: filtered.length }) : ""}
          </span>
          <span className="ml-auto flex items-center gap-2">
            <Button
              icon={<IconRefresh />}
              size="small"
              aria-label={t("common.refresh")}
              onClick={() => void load()}
            />
            {canWrite ? (
              <Button
                size="small"
                type="primary"
                icon={<IconPlus />}
                onClick={() => openEditor("new")}
              >
                {t("configs.combined.create")}
              </Button>
            ) : null}
          </span>
        </div>

        {error ? (
          <div
            role="status"
            className="flex items-center justify-between gap-3 bg-subtle px-5 py-2 text-meta text-ink-1 shadow-[inset_3px_0_0_var(--tone-danger)]"
          >
            <span className="truncate">{error}</span>
            <Button className="ghost-btn" type="text" size="small" onClick={() => void load()}>
              {t("common.retry")}
            </Button>
          </div>
        ) : null}

        <Table
          rowKey="id"
          size="small"
          border={false}
          pagination={false}
          data={filtered ?? []}
          columns={columns}
          noDataElement={
            <div className="px-5 py-10 text-center">
              <p className="text-meta text-ink-2">
                {combineds === null ? t("common.loading") : t("configs.combined.empty")}
              </p>
              {combineds !== null ? (
                <p className="mt-1 text-micro text-ink-3">{t("configs.combined.emptyHint")}</p>
              ) : null}
            </div>
          }
        />
      </div>

      {/* 成员编排 */}
      <Modal
        title={
          editing === "new" || editing === null
            ? t("configs.combined.create.title")
            : t("configs.combined.edit.title", { key: editing.key })
        }
        visible={editing !== null}
        onCancel={() => setEditing(null)}
        onOk={submitEditor}
        okText={t("configs.combined.save")}
        cancelText={t("common.cancel")}
        style={{ width: 620 }}
        okButtonProps={{ loading: saving, disabled: saving }}
        cancelButtonProps={{ disabled: saving }}
        maskClosable={false}
      >
        <Form form={form} layout="vertical">
          <Form.Item
            label={t("configs.combined.col.key")}
            field="key"
            rules={[{ required: true, message: t("configs.combined.key.required") }]}
          >
            <Input placeholder="app-stack" spellCheck={false} />
          </Form.Item>
        </Form>

        <div className="flex flex-col gap-2">
          <div>
            <p className="text-body font-medium text-ink-1">
              {t("configs.combined.members.title")}
            </p>
            <p className="mt-1 text-meta text-ink-3">{t("configs.combined.members.hint")}</p>
          </div>

          <Select
            size="small"
            style={{ width: 260 }}
            placeholder={t("configs.combined.members.pick")}
            value={undefined}
            showSearch
            options={candidates
              .filter((key) => !draftMembers.includes(key))
              .map((key) => ({ label: key, value: key }))}
            onChange={(value) => addMember(value as string)}
          />

          <ol className="flex flex-col gap-1">
            {draftMembers.length === 0 ? (
              <li className="rounded-control border border-dashed border-line px-3 py-4 text-center text-meta text-ink-3">
                {t("configs.combined.members.empty")}
              </li>
            ) : (
              draftMembers.map((key, index) => (
                <li
                  key={key}
                  className="flex items-center gap-2 rounded-control border border-line bg-subtle px-3 py-1.5"
                >
                  <span className="w-6 shrink-0 text-micro text-ink-3 tnum">{index + 1}</span>
                  <span className="min-w-0 flex-1 truncate font-mono text-meta text-ink-1">
                    {key}
                  </span>
                  <Button
                    size="mini"
                    type="text"
                    disabled={index === 0}
                    aria-label={t("configs.combined.members.up")}
                    onClick={() => moveMember(index, -1)}
                  >
                    <IconArrowUp />
                  </Button>
                  <Button
                    size="mini"
                    type="text"
                    disabled={index === draftMembers.length - 1}
                    aria-label={t("configs.combined.members.down")}
                    onClick={() => moveMember(index, 1)}
                  >
                    <IconArrowDown />
                  </Button>
                  <Button
                    size="mini"
                    type="text"
                    status="danger"
                    aria-label={t("configs.combined.members.remove")}
                    onClick={() =>
                      setDraftMembers((current) => current.filter((item) => item !== key))
                    }
                  >
                    <IconDelete />
                  </Button>
                </li>
              ))
            )}
          </ol>
        </div>
      </Modal>

      {/* 展开预览 */}
      <Modal
        title={
          resolved
            ? t("configs.combined.resolve.title", { key: resolved.key })
            : t("configs.combined.resolve")
        }
        visible={resolved !== null}
        onCancel={() => setResolved(null)}
        footer={null}
        style={{ width: 720 }}
      >
        {resolved ? (
          <div className="flex flex-col gap-3">
            {resolved.skipped.length > 0 ? (
              <div className="rounded-control border border-line bg-subtle px-3 py-2">
                <p className="text-micro text-ink-3">
                  {t("configs.combined.resolve.skipped", { keys: resolved.skipped.join(", ") })}
                </p>
              </div>
            ) : null}
            <CodeBlock value={resolved.yaml} maxHeight="360px" />

            {/* 密文一律遮蔽：这份产出只用来了解结构，不该被当成可用配置 */}
            <p className="rounded-control border border-line-faint bg-subtle px-3 py-2 text-micro text-ink-3">
              {t("configs.combined.resolve.maskedNotice")}
            </p>

            <div className="flex flex-col gap-2">
              <span className="text-micro text-ink-3">
                {t("configs.combined.resolve.typesHint")}
              </span>
              <Tabs
                size="small"
                activeTab={typeLang}
                onChange={(tab) => setTypeLang(tab as TypeLang)}
              >
                <Tabs.TabPane key="ts" title="TypeScript">
                  <CodeBlock value={types.ts} lang="ts" maxHeight="320px" />
                </Tabs.TabPane>
                <Tabs.TabPane key="go" title="Go">
                  <CodeBlock value={types.go} lang="go" maxHeight="320px" />
                </Tabs.TabPane>
                <Tabs.TabPane key="rust" title="Rust">
                  <CodeBlock value={types.rust} lang="rust" maxHeight="320px" />
                </Tabs.TabPane>
              </Tabs>
            </div>
          </div>
        ) : null}
      </Modal>
    </>
  );
}
