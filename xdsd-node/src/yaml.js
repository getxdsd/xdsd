/**
 * 配置的 YAML 解析。
 *
 * 只做一件事，但放在单独文件里是为了让错误带上 key 与位置——排障时「哪个 key 的
 * 第几行解析不了」比一句 `Unexpected token` 有用得多。
 */

import { parse as parseYaml } from "yaml";

import { XdsdError } from "./errors.js";

/**
 * @param {string} payload
 * @param {string} key
 */
export function parse(payload, key) {
  try {
    return parseYaml(payload);
  } catch (err) {
    throw new XdsdError(`配置 \`${key}\` 不是合法 YAML：${err.message}`, {
      code: "YAML",
      cause: err,
    });
  }
}
