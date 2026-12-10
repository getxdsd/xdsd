/**
 * 表单里的时间值 → 后端要的 RFC3339
 *
 * 单独成文件的原因只有一个：**值的类型不固定**。
 *
 * - Arco `DatePicker` 在 `Form.Item` 里绑定时，表单拿到的是 `onChange(dateString, date)`
 *   的**第一个参数**，也就是字符串。直接 `value.toISOString()` 会炸
 *   （`value.toISOString is not a function`）——这是这个文件存在的原因。
 * - `form.setFieldsValue` 回填时又可能是 `Date`，或者 dayjs 实例（Arco 内部用它）。
 * - 用户手输时是能被 `Date` 解析的字符串。
 *
 * 所以按**能力**判断，不按类型断言：`typeof x.toISOString === "function"` 对 `Date`
 * 与 dayjs 都成立，而 `instanceof Date` 在跨 realm（iframe、worker）时会骗人。
 *
 * 不做「解析失败就原样传给后端」——那只会把错误推到服务端，还多一次往返。
 */

/** 统一成本地时区的 `Date`；认不出来返回 `null` */
function toLocalDate(value: unknown): Date | null {
  if (value === null || value === undefined || value === "") return null;
  if (value instanceof Date) {
    return Number.isNaN(value.getTime()) ? null : value;
  }
  if (typeof value === "string") {
    // Arco 的 dateString 是 `YYYY-MM-DD HH:mm:ss`（空格分隔），而 `new Date` 只保证
    // 认 ISO 8601——Safari 对空格版本返回 Invalid Date。补成 `T` 分隔再解析
    const normalized = value.trim().replace(/^(\d{4}-\d{2}-\d{2})\s+/, "$1T");
    const parsed = new Date(normalized);
    return Number.isNaN(parsed.getTime()) ? null : parsed;
  }
  if (typeof value === "number") {
    const parsed = new Date(value);
    return Number.isNaN(parsed.getTime()) ? null : parsed;
  }
  // dayjs / moment 这类对象：优先用它们自己的解析，避免丢掉时区信息
  const maybe = value as { toDate?: () => Date; toISOString?: () => string };
  if (typeof maybe.toDate === "function") {
    const parsed = maybe.toDate();
    return parsed instanceof Date && !Number.isNaN(parsed.getTime()) ? parsed : null;
  }
  if (typeof maybe.toISOString === "function") {
    const parsed = new Date(maybe.toISOString());
    return Number.isNaN(parsed.getTime()) ? null : parsed;
  }
  return null;
}

/** 时间值 → UTC RFC3339；空值与认不出来的值都返回 `null` */
export function toRfc3339(value: unknown): string | null {
  const date = toLocalDate(value);
  return date ? date.toISOString() : null;
}

/**
 * 时间值 → **当天的本地 23:59:59**，再转 UTC RFC3339。
 *
 * 用在「选了某天就当那天结束」的语义上（令牌过期）：只取日期部分，不取用户点选
 * 的那个具体时刻，否则「选了今天、签发完就过期」。
 */
export function toEndOfLocalDay(value: unknown): string | null {
  const date = toLocalDate(value);
  if (!date) return null;
  const end = new Date(date);
  end.setHours(23, 59, 59, 0);
  return end.toISOString();
}

/**
 * 这个时间值是否已经过去。
 *
 * 用在「允许填过去、但要提醒」的字段上（过期时间）：过去不是错误，是一种语义
 * （等于立刻失效），所以调用方拿到 `true` 后应当提示而不是拦下。
 *
 * 认不出来的值返回 `false`——交给服务端判格式，前端不重复实现一套解析规则。
 */
export function isPast(value: unknown): boolean {
  const date = toLocalDate(value);
  return date ? date.getTime() < Date.now() : false;
}

/**
 * 微秒时间戳 → 本地时间（`11-30 21:32`）。
 *
 * 空间版本号、推送版本号都是「发布时刻的微秒数」：16 位数字对人没有意义，
 * 展示层统一换成时间，原始值留在 `title` 里供精确定位。解析不出来就原样返回。
 */
export function formatMicros(value: number): string {
  const at = new Date(Math.floor(value / 1000));
  if (Number.isNaN(at.getTime()) || at.getTime() < 0) return String(value);
  return at.toLocaleString(undefined, {
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}

/**
 * RFC3339 → 本地时间，精确到分钟。
 *
 * 两个重载是为了「本来就非空」的调用点不必再判一次 `null`：传字符串拿字符串，
 * 传可空值拿可空值。认不出来的值原样返回（后端给什么就显示什么，不编造）。
 */
export function formatStamp(value: string): string;
export function formatStamp(value: string | null | undefined): string | null;
export function formatStamp(value: string | null | undefined): string | null {
  if (!value) return null;
  const time = new Date(value);
  if (Number.isNaN(time.getTime())) return value;
  return time.toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

/** 秒数 → 紧凑时长（`9s` / `5m` / `2h10m`）：只用于粗粒度展示 */
export function formatUptime(secs: number): string {
  if (secs < 60) return `${secs}s`;
  const minutes = Math.floor(secs / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  // 整点不再拖一个 `0m`：30 天的窗口显示 `720h` 比 `720h0m` 好读
  return minutes % 60 === 0 ? `${hours}h` : `${hours}h${minutes % 60}m`;
}
