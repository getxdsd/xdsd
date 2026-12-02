/**
 * 删除空间的弹窗：确认 → 执行 → 看进度
 *
 * 删除是**异步作业**：`DELETE` 立刻回 202 和一个 job，后台按步执行（标 deleting →
 * 等数据面收敛 → 清 Redis → 删库）。所以这里不能「点完就当删好了」，必须轮询
 * `GET .../deletion` 直到 `finished`，把每一步的结果摆出来——降级（degraded）时
 * 用户需要知道哪一步没做成，而不是只知道「删了」。
 *
 * 两种模式只差一件事：**要不要等数据面把该空间推空**。
 *
 * - 计划（planned）：等。超时也降级继续，代理侧能平滑收到空配置。
 * - 强制（forced）：不等，直接清。仍在跑的代理会看到配置突然变空——如果它们
 *   还在用这个空间的名字，那看起来就像「配置全丢了」。所以强制要额外勾一次确认。
 *
 * 「输入空间名才能提交」不是仪式：删空间会级联删掉配置、策略、成员绑定与数据面令牌，
 * 没有回收站。
 */

import {
  Button,
  Checkbox,
  Form,
  Input,
  Modal,
  Radio,
  type RadioGroupProps,
} from "@arco-design/web-react";
import { useCallback, useEffect, useRef, useState } from "react";

import type {
  DeletionStep,
  NamespaceDeleteAccepted,
  NamespaceDeletionView,
  NamespaceView,
} from "#/bindings";
import { useI18n } from "@/i18n";
import { API_PREFIX } from "@/infra/env";
import { deleteJson, errorMessage, getJson } from "@/infra/http";

/** 轮询间隔。删除含「等数据面收敛」，单步可能几秒，1s 够细又不吵 */
const POLL_MS = 1000;

/** 步骤状态 → 文字色调（与项目 tone 一致，不引 Arco Tag） */
const STEP_TONE: Record<string, string> = {
  pending: "bg-idle-soft",
  running: "bg-warn-soft",
  done: "bg-ok-soft",
  degraded: "bg-warn-soft",
  failed: "bg-danger-soft",
};

type Phase = "confirm" | "running" | "finished";

export default function DeleteNamespaceDialog({
  namespace,
  onClose,
  onDeleted,
}: {
  /** 要删的空间；`null` 表示弹窗关闭 */
  namespace: NamespaceView | null;
  onClose: () => void;
  /** 作业结束（无论 done 还是 degraded）后通知父组件刷新列表 */
  onDeleted: () => void;
}) {
  const { t } = useI18n();
  const [phase, setPhase] = useState<Phase>("confirm");
  const [mode, setMode] = useState<"planned" | "forced">("planned");
  const [ackForced, setAckForced] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [job, setJob] = useState<NamespaceDeletionView | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [form] = Form.useForm<{ confirmName: string }>();

  /** 轮询定时器。组件卸载或作业结束时必须清掉，否则会一直打接口 */
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null);

  const stopPolling = useCallback(() => {
    if (timer.current !== null) {
      clearTimeout(timer.current);
      timer.current = null;
    }
  }, []);

  useEffect(() => stopPolling, [stopPolling]);

  /** 每次弹窗换目标：重置回确认态 */
  useEffect(() => {
    if (namespace === null) return;
    setPhase("confirm");
    setMode("planned");
    setAckForced(false);
    setJob(null);
    setError(null);
    form.resetFields();
  }, [namespace, form]);

  /**
   * 轮询进度直到 `finished`。
   *
   * 用 `setTimeout` 递归而不是 `setInterval`：接口慢的时候 interval 会堆积重叠请求，
   * 而这里是「上一次回来再问下一次」，天然串行。
   */
  const poll = useCallback(
    (namespaceId: string) => {
      stopPolling();
      const tick = async () => {
        try {
          const next = await getJson<NamespaceDeletionView>(
            `${API_PREFIX}/namespaces/${namespaceId}/deletion`,
          );
          setJob(next);
          if (next.finished) {
            setPhase("finished");
            onDeleted();
            return;
          }
        } catch (err) {
          // 查询失败不该让界面卡在「正在删」：停轮询并说明原因，作业在服务端仍在跑
          setError(errorMessage(err));
          return;
        }
        timer.current = setTimeout(() => void tick(), POLL_MS);
      };
      timer.current = setTimeout(() => void tick(), POLL_MS);
    },
    [onDeleted, stopPolling],
  );

  const submit = async () => {
    if (!namespace) return;
    try {
      await form.validate();
    } catch {
      return;
    }
    setSubmitting(true);
    setError(null);
    try {
      const path =
        mode === "forced"
          ? `${API_PREFIX}/namespaces/${namespace.id}/force`
          : `${API_PREFIX}/namespaces/${namespace.id}`;
      const accepted = await deleteJson<NamespaceDeleteAccepted>(path);
      setJob(accepted.job);
      setPhase("running");
      // 列表立刻刷新一次：该空间的状态已变成 deleting，行上要能看出来
      onDeleted();
      poll(namespace.id);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSubmitting(false);
    }
  };

  const close = () => {
    stopPolling();
    onClose();
  };

  const stepLabel = (step: DeletionStep): string => {
    const name = step.name as "mark_deleting" | "wait_data_plane" | "purge_redis" | "purge_db";
    const known = ["mark_deleting", "wait_data_plane", "purge_redis", "purge_db"] as const;
    return (known as readonly string[]).includes(name) ? t(`nsDelete.step.${name}`) : step.name;
  };

  const stepState = (step: DeletionStep): string => {
    const state = step.state as "pending" | "running" | "done" | "degraded" | "failed";
    const known = ["pending", "running", "done", "degraded", "failed"] as const;
    return (known as readonly string[]).includes(state) ? t(`nsDelete.state.${state}`) : step.state;
  };

  const finished = phase === "finished";
  const degraded = job?.phase === "degraded";
  const failed = job?.phase === "failed";

  return (
    <Modal
      visible={namespace !== null}
      title={
        phase === "confirm"
          ? t("nsDelete.title", { name: namespace?.name ?? "" })
          : t("nsDelete.progress.title")
      }
      onCancel={close}
      // 执行中不允许点遮罩关闭：关掉只是看不见，作业还在跑，容易以为没删
      maskClosable={false}
      style={{ width: 560 }}
      footer={
        phase === "confirm" ? (
          <div className="flex justify-end gap-2">
            <Button onClick={close} disabled={submitting}>
              {t("common.cancel")}
            </Button>
            <Button
              type="primary"
              status="danger"
              loading={submitting}
              disabled={mode === "forced" && !ackForced}
              onClick={submit}
            >
              {mode === "forced" ? t("nsDelete.submit.forced") : t("nsDelete.submit")}
            </Button>
          </div>
        ) : (
          <div className="flex justify-end">
            <Button onClick={close}>{finished ? t("common.close") : t("nsDelete.hide")}</Button>
          </div>
        )
      }
    >
      {phase === "confirm" ? (
        <div className="flex flex-col gap-4">
          <p className="text-meta text-ink-2">{t("nsDelete.intro")}</p>

          <div className="rounded-control border border-line-faint bg-subtle px-3 py-2">
            <p className="text-micro text-ink-2">{t("nsDelete.removes")}</p>
            <ul className="mt-1 list-inside list-disc text-micro text-ink-3">
              <li>{t("nsDelete.removes.configs")}</li>
              <li>{t("nsDelete.removes.policies")}</li>
              <li>{t("nsDelete.removes.members")}</li>
              <li>{t("nsDelete.removes.tokens")}</li>
            </ul>
          </div>

          <div>
            <p className="mb-1 text-meta font-medium text-ink-1">{t("nsDelete.mode.label")}</p>
            <Radio.Group
              value={mode}
              onChange={(value) =>
                setMode(value as RadioGroupProps["value"] as "planned" | "forced")
              }
              direction="vertical"
            >
              <Radio value="planned">
                <span className="text-meta text-ink-1">{t("nsDelete.mode.planned")}</span>
                <span className="ml-1 text-micro text-ink-3">
                  {t("nsDelete.mode.planned.hint")}
                </span>
              </Radio>
              <Radio value="forced">
                <span className="text-meta text-ink-1">{t("nsDelete.mode.forced")}</span>
                <span className="ml-1 text-micro text-ink-3">{t("nsDelete.mode.forced.hint")}</span>
              </Radio>
            </Radio.Group>
          </div>

          {mode === "forced" ? (
            <Checkbox checked={ackForced} onChange={setAckForced}>
              <span className="text-meta text-ink-1">{t("nsDelete.forced.ack")}</span>
            </Checkbox>
          ) : null}

          <Form form={form} layout="vertical">
            <Form.Item
              label={t("nsDelete.confirm.label", { name: namespace?.name ?? "" })}
              field="confirmName"
              rules={[
                {
                  validator: (value: string | undefined, callback) => {
                    if ((value ?? "").trim() !== (namespace?.name ?? "")) {
                      callback(t("nsDelete.confirm.mismatch"));
                      return;
                    }
                    callback();
                  },
                },
              ]}
            >
              <Input placeholder={namespace?.name ?? ""} autoComplete="off" spellCheck={false} />
            </Form.Item>
          </Form>

          {error ? <p className="text-meta text-danger">{error}</p> : null}
        </div>
      ) : (
        <div className="flex flex-col gap-3">
          {finished ? (
            <p className={`text-body font-medium ${failed ? "text-danger" : "text-ink-1"}`}>
              {failed
                ? t("nsDelete.result.failed")
                : degraded
                  ? t("nsDelete.result.degraded")
                  : t("nsDelete.result.done")}
            </p>
          ) : (
            <p className="text-body font-medium text-ink-1">{t("nsDelete.progress.running")}</p>
          )}

          {job?.error ? <p className="text-meta text-danger">{job.error}</p> : null}
          {error ? <p className="text-meta text-danger">{error}</p> : null}

          {job ? (
            <ol className="flex flex-col gap-2">
              {job.steps.map((step) => (
                <li key={step.name} className="rounded-control border border-line-faint px-3 py-2">
                  <div className="flex items-center justify-between gap-2">
                    <span className="flex min-w-0 items-center gap-2">
                      <span
                        className={`inline-flex h-5 shrink-0 items-center rounded-tag px-1.5 text-micro font-medium text-ink-1 ${
                          STEP_TONE[step.state] ?? "bg-idle-soft"
                        }`}
                      >
                        {stepState(step)}
                      </span>
                      <span className="truncate text-meta text-ink-1">{stepLabel(step)}</span>
                    </span>
                    {step.ms !== null ? (
                      <span className="shrink-0 font-mono text-micro text-ink-3 tnum">
                        {step.ms} ms
                      </span>
                    ) : null}
                  </div>
                  {step.detail ? (
                    <p className="mt-1 text-micro text-ink-3 break-all">{step.detail}</p>
                  ) : null}
                </li>
              ))}
            </ol>
          ) : null}

          {finished ? (
            <p className="text-micro text-ink-3">
              {t("nsDelete.progress.summary", {
                done: job?.stepsDone ?? 0,
                total: job?.stepsTotal ?? 0,
              })}
            </p>
          ) : null}
        </div>
      )}
    </Modal>
  );
}
