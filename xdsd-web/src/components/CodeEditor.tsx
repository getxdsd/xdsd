/**
 * 代码编辑与展示：编辑态用 CodeMirror，只读态用同一个主题渲染。
 *
 * 两者共用一套主题的原因很实际——配置编辑、组合展开、类型定义展示在同一个页面里
 * 并排出现，如果一边是 textarea 一边是别的配色，看起来像两个产品拼起来的。
 */
import { go } from "@codemirror/lang-go";
import { javascript } from "@codemirror/lang-javascript";
import { rust } from "@codemirror/lang-rust";
import { yaml } from "@codemirror/lang-yaml";
import { oneDark } from "@codemirror/theme-one-dark";
import CodeMirror from "@uiw/react-codemirror";
import { useEffect, useState } from "react";

/** 应用主题挂在 `body[arco-theme]` 上，这里跟着它走。 */
function useIsDark(): boolean {
  const read = () => document.body.getAttribute("arco-theme") === "dark";
  const [dark, setDark] = useState(read);
  useEffect(() => {
    const observer = new MutationObserver(() => setDark(read()));
    observer.observe(document.body, {
      attributes: true,
      attributeFilter: ["arco-theme"],
    });
    return () => observer.disconnect();
  }, []);
  return dark;
}

/** 展示内容的语言。YAML 是配置本身，其余三种来自类型定义生成器。 */
export type CodeLang = "yaml" | "ts" | "go" | "rust";

/** 按语言挑语法扩展：都写成 YAML 的话，另外三种只会满屏同色。 */
function languageOf(lang: CodeLang) {
  switch (lang) {
    case "ts":
      return javascript({ typescript: true });
    case "go":
      return go();
    case "rust":
      return rust();
    default:
      return yaml();
  }
}

interface CodeSurfaceProps {
  value: string;
  lang?: CodeLang;
  /** 编辑器高度；不传时按内容自适应（只读态用） */
  height?: string;
  /** 只读时给个最大高度，超出滚动 */
  maxHeight?: string;
  readOnly?: boolean;
  onChange?: (value: string) => void;
  placeholder?: string;
}

/**
 * 一个代码面板。`readOnly` 为真时退化成纯展示，和编辑器长得一模一样。
 *
 * 行号在只读态保留：看 YAML 结构时经常要指「第 12 行那个字段」。
 */
function CodeSurface({
  value,
  lang = "yaml",
  height,
  maxHeight,
  readOnly = false,
  onChange,
  placeholder,
}: CodeSurfaceProps) {
  const dark = useIsDark();
  return (
    <div
      className="overflow-hidden rounded-control border border-line"
      style={maxHeight ? { maxHeight, overflowY: "auto" } : undefined}
    >
      <CodeMirror
        value={value}
        height={height}
        theme={dark ? oneDark : "light"}
        extensions={[languageOf(lang)]}
        editable={!readOnly}
        readOnly={readOnly}
        onChange={onChange}
        placeholder={placeholder}
        basicSetup={{
          lineNumbers: true,
          foldGutter: false,
          highlightActiveLine: !readOnly,
          highlightActiveLineGutter: !readOnly,
          autocompletion: false,
          // 代码块不需要 tab 焦点陷阱，Tab 键保持「缩进」语义
          indentOnInput: true,
        }}
        className="text-meta"
      />
    </div>
  );
}

/** 可编辑的 YAML 编辑器。 */
export function CodeEditor({
  value,
  onChange,
  height = "320px",
  placeholder,
}: {
  value: string;
  onChange: (value: string) => void;
  height?: string;
  placeholder?: string;
}) {
  return (
    <CodeSurface value={value} onChange={onChange} height={height} placeholder={placeholder} />
  );
}

/** 只读代码块：展开预览、类型定义、结构展示都用它。 */
export function CodeBlock({
  value,
  lang = "yaml",
  maxHeight = "360px",
  height,
}: {
  value: string;
  lang?: CodeLang;
  maxHeight?: string;
  height?: string;
}) {
  return <CodeSurface value={value} lang={lang} readOnly height={height} maxHeight={maxHeight} />;
}

/**
 * 适配 Arco `Form.Item` 的 YAML 编辑器。
 *
 * Arco 会往子组件注入 `value` / `onChange`，而 CodeMirror 的封装不认这套约定，
 * 这里做一层转发——这样表单校验、`useWatch` 都能照常用。
 */
export function YamlField({
  value,
  onChange,
  height = "320px",
  placeholder,
}: {
  value?: string;
  onChange?: (value: string) => void;
  height?: string;
  placeholder?: string;
}) {
  return (
    <CodeEditor
      value={value ?? ""}
      onChange={(next) => onChange?.(next)}
      height={height}
      placeholder={placeholder}
    />
  );
}
