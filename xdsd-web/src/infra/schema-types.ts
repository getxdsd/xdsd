/**
 * 从一份 JSON 结构生成 TypeScript / Go / Rust 的类型定义。
 *
 * 用途单一：配置展开预览里让人「知道这份配置大概长什么样、怎么在代码里接」。
 * 所以规则刻意保守——只做结构映射，不做类型推断（比如不猜时间戳是 Date、
 * 不把 `"1"` 转成 number），生成出来的类型永远能编译，读的人自己按需收窄。
 *
 * 值是 `***`（密文被遮蔽）时仍然按字符串处理：那本来就是字符串。
 */

/** 支持的目标语言。 */
export type TypeLang = "ts" | "go" | "rust";

/** 中间表示：只区分「对象 / 数组 / 标量」，够表达配置结构。 */
type Schema =
  | { kind: "object"; name: string; fields: Field[] }
  | { kind: "array"; item: Schema }
  | { kind: "string" }
  | { kind: "number"; integer?: boolean }
  | { kind: "boolean" }
  | { kind: "null" }
  | { kind: "unknown" };

interface Field {
  /** 配置里的原始 key */
  key: string;
  /** 该字段在 YAML 原文里的注释（有就带上，没有不编） */
  comment?: string;
  schema: Schema;
}

/**
 * 从 YAML 原文里提取「键路径 → 注释」，路径用 `.` 连接。
 *
 * 只认两种能确定归属的写法：紧挨在 `键:` 上方、且在同一个缩进层级的注释行；
 * 以及 `键: 值  # 注释` 的行尾注释。
 *
 * 拿不准的一律不挂——比如块标量（`|` / `>`）里的内容看着像注释，其实是值；
 * 挂错注释比没有注释更容易误导人。
 */
function collectComments(source: string): Map<string, string> {
  const comments = new Map<string, string>();
  const stack: { indent: number; key: string }[] = [];
  let pending: string[] = [];
  let blockIndent: number | null = null;

  for (const raw of source.split("\n")) {
    const line = raw.replace(/\s+$/, "");
    if (line.trim() === "") {
      pending = [];
      blockIndent = null;
      continue;
    }
    const indent = line.length - line.trimStart().length;
    const trimmed = line.trimStart();

    // 块标量内部：整段跳过，里面出现的 `#` 是值不是注释
    if (blockIndent !== null && indent > blockIndent) continue;
    blockIndent = null;

    if (trimmed.startsWith("#")) {
      pending.push(trimmed.replace(/^#\s?/, ""));
      continue;
    }

    const match = /^([A-Za-z0-9_.-]+):\s*(.*)$/.exec(trimmed);
    if (!match) {
      // 序列项、flow 样式等：不参与路径推导，也不挂注释
      pending = [];
      continue;
    }

    // 正则的捕获组在这里一定有值（`([A-Za-z0-9_.-]+)` 与 `(.*)` 都不允许缺省）
    const key = match[1] ?? "";
    const rest = match[2] ?? "";
    while (stack.length > 0 && (stack.at(-1)?.indent ?? -1) >= indent) stack.pop();
    const path = [...stack.map((entry) => entry.key), key].join(".");

    if (pending.length > 0) {
      comments.set(path, pending.join(" "));
      pending = [];
    }
    const tail = /(?:^|\s)#\s*(.+)$/.exec(rest);
    const tailText = tail?.[1];
    if (tailText && !comments.has(path)) {
      comments.set(path, tailText.trim());
    }
    // `key: |` / `key: >` 之后是块标量，整段跳过
    if (/^[|>][+-]?$/.test(rest.trim())) blockIndent = indent;
    stack.push({ indent, key });
  }
  return comments;
}

/** 收集到的所有命名类型，顺序即声明顺序（父在前、嵌套在后）。 */
interface Collected {
  objects: { name: string; fields: Field[] }[];
}

/** 注释里出现换行、或出现块注释的结束符，都会把生成的语法弄坏，先压平。 */
function escapeComment(text: string): string {
  return text.replace(/\*\//g, "* /").replace(/\s+/g, " ").trim();
}

/** `db_url` / `db-url` / `dbUrl` → `DbUrl` */
function pascal(value: string): string {
  const parts = value.split(/[^A-Za-z0-9]+/).filter(Boolean);
  if (parts.length === 0) return "Field";
  const joined = parts.map((part) => part.charAt(0).toUpperCase() + part.slice(1)).join("");
  // 数字开头不是合法标识符，前面垫个下划线
  return /^[0-9]/.test(joined) ? `_${joined}` : joined;
}

/** `dbUrl` / `db-url` → `db_url` */
function snake(value: string): string {
  const spaced = value
    .replace(/([a-z0-9])([A-Z])/g, "$1_$2")
    .replace(/[^A-Za-z0-9]+/g, "_")
    .toLowerCase();
  const trimmed = spaced.replace(/^_+|_+$/g, "");
  if (trimmed === "") return "field";
  return /^[0-9]/.test(trimmed) ? `_${trimmed}` : trimmed;
}

/** 类型名去重：同名字段在不同层级时加父名区分。 */
function uniqueName(base: string, taken: Set<string>): string {
  if (!taken.has(base)) {
    taken.add(base);
    return base;
  }
  let index = 2;
  while (taken.has(`${base}${index}`)) index += 1;
  const name = `${base}${index}`;
  taken.add(name);
  return name;
}

/**
 * 把 JSON 值转成 Schema。
 *
 * 对象与数组元素里的对象都会被提成命名类型——Rust 不允许匿名 struct，
 * 三种语言统一命名比「个别语言特殊处理」好维护。
 */
function build(
  value: unknown,
  name: string,
  path: string,
  collected: Collected,
  taken: Set<string>,
  comments: Map<string, string>,
): Schema {
  if (value === null) return { kind: "null" };
  if (Array.isArray(value)) {
    if (value.length === 0) return { kind: "array", item: { kind: "unknown" } };
    // 只取第一个元素的结构：配置数组通常是同构的，逐元素合并反而会生成
    // 一堆 optional 字段，读起来更乱
    return {
      kind: "array",
      item: build(value[0], `${name}Item`, `${path}.0`, collected, taken, comments),
    };
  }
  if (typeof value === "object") {
    const typeName = uniqueName(name, taken);
    // 先占位再填字段：父类型必须排在自己的嵌套类型前面，否则生成出来
    // 是「子在前父在后」，读的人得来回跳
    const entry = { name: typeName, fields: [] as Field[] };
    collected.objects.push(entry);
    for (const [key, child] of Object.entries(value as Record<string, unknown>)) {
      const childPath = path === "" ? key : `${path}.${key}`;
      entry.fields.push({
        key,
        comment: comments.get(childPath),
        schema: build(child, `${typeName}${pascal(key)}`, childPath, collected, taken, comments),
      });
    }
    return { kind: "object", name: typeName, fields: entry.fields };
  }
  if (typeof value === "string") return { kind: "string" };
  if (typeof value === "number") {
    return Number.isInteger(value) ? { kind: "number", integer: true } : { kind: "number" };
  }
  if (typeof value === "boolean") return { kind: "boolean" };
  return { kind: "unknown" };
}

/** 标量在各语言里的写法。 */
function renderScalar(schema: Schema, lang: TypeLang): string {
  switch (schema.kind) {
    case "string":
      return lang === "rust" ? "String" : "string";
    case "number":
      if (lang === "go") return schema.integer ? "int" : "float64";
      if (lang === "rust") return schema.integer ? "i64" : "f64";
      return "number";
    case "boolean":
      return lang === "ts" ? "boolean" : "bool";
    case "null":
      // 示例里有 null 只说明「这一项可能是空」，不代表类型就是 null
      return lang === "go" ? "any" : lang === "rust" ? "Option<serde_json::Value>" : "unknown";
    default:
      return lang === "go" ? "any" : lang === "rust" ? "serde_json::Value" : "unknown";
  }
}

/** 引用一个类型：对象给名字，数组给容器包一层。 */
function renderRef(schema: Schema, lang: TypeLang): string {
  if (schema.kind === "object") return schema.name;
  if (schema.kind === "array") {
    const inner = renderRef(schema.item, lang);
    if (lang === "go") return `[]${inner}`;
    if (lang === "rust") return `Vec<${inner}>`;
    // 联合类型要加括号，`(A | B)[]` 才不会被读成 `A | (B[])`
    return inner.includes("|") ? `(${inner})[]` : `${inner}[]`;
  }
  return renderScalar(schema, lang);
}

/** TS 属性名：合法标识符裸写，其余加引号。 */
function tsKey(key: string): string {
  return /^[A-Za-z_$][A-Za-z0-9_$]*$/.test(key) ? key : JSON.stringify(key);
}

function renderTs(collected: Collected): string {
  return collected.objects
    .map(({ name, fields }) => {
      const body = fields
        .map((field) => {
          const doc = field.comment ? `  /** ${escapeComment(field.comment)} */\n` : "";
          return `${doc}  ${tsKey(field.key)}: ${renderRef(field.schema, "ts")};`;
        })
        .join("\n");
      return `export interface ${name} {\n${body}\n}`;
    })
    .join("\n\n");
}

function renderGo(collected: Collected): string {
  return collected.objects
    .map(({ name, fields }) => {
      // 字段名与类型两列都对齐：gofmt 会重排，但生成出来就该是齐的
      const nameWidth = Math.max(...fields.map((field) => pascal(field.key).length), 0);
      const typeWidth = Math.max(...fields.map((field) => renderRef(field.schema, "go").length), 0);
      const body = fields
        .map((field) => {
          const goName = pascal(field.key).padEnd(nameWidth);
          const type = renderRef(field.schema, "go").padEnd(typeWidth);
          const tag = `yaml:"${field.key}" json:"${field.key}"`;
          const doc = field.comment ? `\t// ${escapeComment(field.comment)}\n` : "";
          return `${doc}\t${goName} ${type} \`${tag}\``;
        })
        .join("\n");
      return `type ${name} struct {\n${body}\n}`;
    })
    .join("\n\n");
}

function renderRust(collected: Collected): string {
  const needsRename = (key: string) => snake(key) !== key;
  return collected.objects
    .map(({ name, fields }) => {
      const body = fields
        .map((field) => {
          const type = renderRef(field.schema, "rust");
          const attr = needsRename(field.key)
            ? `    #[serde(rename = ${JSON.stringify(field.key)})]\n`
            : "";
          const doc = field.comment ? `    /// ${escapeComment(field.comment)}\n` : "";
          return `${doc}${attr}    pub ${snake(field.key)}: ${type},`;
        })
        .join("\n");
      return `#[derive(Debug, Clone, Serialize, Deserialize)]\npub struct ${name} {\n${body}\n}`;
    })
    .join("\n\n");
}

/**
 * 生成三种语言的类型定义。
 *
 * @param root 展开后的结构化内容（密文已是 `***`）
 * @param rootName 根类型名，通常是组合配置的 key
 */
export function generateTypes(
  root: unknown,
  rootName: string,
  sourceYaml?: string,
): Record<TypeLang, string> {
  const collected: Collected = { objects: [] };
  const taken = new Set<string>();
  const comments = sourceYaml ? collectComments(sourceYaml) : new Map<string, string>();
  build(root, pascal(rootName), "", collected, taken, comments);

  if (collected.objects.length === 0) {
    const empty = "// 结构为空：没有可用的成员内容";
    return { ts: empty, go: empty, rust: empty };
  }

  return {
    ts: `${renderTs(collected)}\n`,
    go: `package config\n\n${renderGo(collected)}\n`,
    rust: `use serde::{Deserialize, Serialize};\n\n${renderRust(collected)}\n`,
  };
}
