/**
 * 数据面令牌。
 *
 * **绝不进 argv**：`ps` 一眼就能看到，进程列表会被采集、会被贴进工单。只认环境变量
 * 与文件。日志和错误里一律不打印令牌本身。
 */

import { readFileSync } from "node:fs";

/**
 * 读令牌。两个来源都没有时返回 `null`——匿名访问是否被接受由控制面决定，
 * SDK 不替它做判断。
 *
 * @param {{ token?: string, tokenFile?: string }} [options]
 * @returns {string | null}
 */
export function readToken(options = {}) {
  const direct = options.token ?? process.env.XDSD_TOKEN;
  if (typeof direct === "string" && direct.trim() !== "") {
    return direct.trim();
  }

  const file = options.tokenFile ?? process.env.XDSD_TOKEN_FILE;
  if (typeof file === "string" && file.trim() !== "") {
    // 文件不存在是配置错误，直接失败：静默当匿名会在排障时误导成「权限问题」
    return readFileSync(file, "utf8").trim();
  }

  return null;
}
