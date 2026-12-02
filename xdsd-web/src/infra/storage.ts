/**
 * localStorage 读写
 *
 * 值都是「用户偏好」或「登录态」，不需要过期语义，直接存 JSON。
 */

export function loadJson<T>(key: string, fallback: T): T {
  try {
    const raw = localStorage.getItem(key);
    if (raw === null) return fallback;
    return JSON.parse(raw) as T;
  } catch {
    // 被手改坏时退回默认，顺手清掉这条脏数据
    removeKey(key);
    return fallback;
  }
}

export function saveJson(key: string, value: unknown): void {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch {
    // 隐私模式 / 配额用尽：偏好丢失不影响功能，不打扰用户
  }
}

export function removeKey(key: string): void {
  try {
    localStorage.removeItem(key);
  } catch {
    // 同上，忽略
  }
}
