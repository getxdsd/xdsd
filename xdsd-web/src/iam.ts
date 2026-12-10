/**
 * 权限判定（**仅用于 UI**）
 *
 * 服务端每个请求都会按空间绑定重新判一遍，越权一律 404。这里的判断只决定
 * 「按钮亮不亮」——判错了最多是多发一次请求、然后拿到 404，不会越权。
 */

import type { Permissions } from "#/bindings";
import { useRuntimeStore } from "@/stores/runtime";

/** `"config:write"` 这类扁平串，动作支持 `*` 通配（内置 admin 就是全通配） */
function allows(perms: string[] | undefined, obj: string, act: string): boolean {
  if (!perms) return false;
  return perms.some((perm) => {
    const [grantedObj, grantedAct] = perm.split(":");
    if (grantedObj !== obj && grantedObj !== "*") return false;
    return grantedAct === act || grantedAct === "*";
  });
}

/** 系统级权限（与某个空间无关的动作：建空间、管账号等） */
export function canSystem(permissions: Permissions | null, obj: string, act: string): boolean {
  return allows(permissions?.system, obj, act);
}

/**
 * 空间内权限；`namespaceId` 为空 = 只看系统级。
 *
 * **取并集**：空间绑定 ∪ 系统角色。后端就是这么判的（矩阵里内置角色的 `dom` 是 `*`，
 * 表示在任何域生效），所以这里必须一致——否则会出现「后端能改、按钮不亮」，
 * 系统管理员面对自己没被加进去的空间时尤其明显。
 */
export function can(
  permissions: Permissions | null,
  namespaceId: string,
  obj: string,
  act: string,
): boolean {
  if (!namespaceId) return canSystem(permissions, obj, act);
  return (
    allows(permissions?.namespaces?.[namespaceId], obj, act) || canSystem(permissions, obj, act)
  );
}

/**
 * 分组菜单里的页面各自依赖的权限对象（与后端的矩阵 obj 对齐）。
 *
 * **声明顺序就是菜单顺序**：概览 → 服务 → 配置 → 策略 → 成员与凭据 → 活动与诊断。
 * 服务和策略共用 `policy`（谁配策略谁管目标）。
 *
 * 密文**不是独立菜单**：它和配置共用 `config` 权限对象，是同一批 KV 的密文形态，
 * 所以作为「配置」页的第三个 tab 存在——权限面完全相同，拆成两个菜单只会让人
 * 在两处找同一件东西。
 *
 * 概览不设页面级权限；成员/凭据页对 `member` 或 `token` 任一只读权限开放，
 * 活动页使用 `instance` 权限；页内数据仍由各自 API 授权。
 */
export const PAGE_OBJECT = {
  overview: null,
  services: "policy",
  configs: "config",
  policies: "policy",
  access: "member",
  activity: "instance",
} as const;

export type GroupPage = keyof typeof PAGE_OBJECT;

/**
 * 能不能「进这个空间看看」。
 *
 * 空间内有任意绑定，或者系统级有任何权限——后者对应后端的并集判定：系统管理员
 * 没被加进某个空间，仍然能读它（列表本来也对他返回全部空间）。
 */
function hasNamespaceAccess(permissions: Permissions | null, namespaceId: string): boolean {
  const granted = permissions?.namespaces?.[namespaceId];
  if (Array.isArray(granted) && granted.length > 0) return true;
  return (permissions?.system?.length ?? 0) > 0;
}

/** 能不能看某个分组页面：只看该分组自己的权限，不沿用别处的结论 */
export function canSeePage(
  permissions: Permissions | null,
  namespaceId: string,
  page: GroupPage,
): boolean {
  if (page === "access") {
    return (
      can(permissions, namespaceId, "member", "read") ||
      can(permissions, namespaceId, "token", "read")
    );
  }
  const obj = PAGE_OBJECT[page];
  // 没有页面级权限对象的页面（概览）：进得来就能看，里面各区块自己再判
  if (obj === null) return hasNamespaceAccess(permissions, namespaceId);
  return can(permissions, namespaceId, obj, "read");
}

/** 组件里用的版本：直接读 store */
export function useCan(namespaceId: string, obj: string, act: string): boolean {
  const permissions = useRuntimeStore((state) => state.permissions);
  return can(permissions, namespaceId, obj, act);
}
