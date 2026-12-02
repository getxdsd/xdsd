import { IconApps } from "@arco-design/web-react/icon";
import {
  type KeyboardEvent,
  type ReactNode,
  useCallback,
  useEffect,
  useId,
  useRef,
  useState,
} from "react";
import { createPortal } from "react-dom";

import { useI18n } from "@/i18n";

export interface NamespaceSwitcherItem {
  id: string;
  name: string;
  isDefault?: boolean;
  icon?: ReactNode;
}

interface NamespaceSwitcherProps {
  items: readonly NamespaceSwitcherItem[];
  selectedId?: string | null;
  label: string;
  placeholder: string;
  emptyHint?: string;
  disabled?: boolean;
  onChange: (id: string) => void;
}

function NamespaceIcon({ icon }: { icon?: ReactNode }) {
  return (
    <span aria-hidden className="namespace-switcher__icon-slot">
      {icon ?? <IconApps />}
    </span>
  );
}

export default function NamespaceSwitcher({
  items,
  selectedId,
  label,
  placeholder,
  emptyHint,
  disabled = false,
  onChange,
}: NamespaceSwitcherProps) {
  const [open, setOpen] = useState(false);
  const [activeIndex, setActiveIndex] = useState(-1);
  const rootRef = useRef<HTMLDivElement>(null);
  const triggerRef = useRef<HTMLButtonElement>(null);
  const listboxRef = useRef<HTMLDivElement>(null);
  const [position, setPosition] = useState<{ top: number; left: number; width: number } | null>(
    null,
  );
  const { t } = useI18n();
  const id = useId();
  const listboxId = `${id}-listbox`;
  const selectedIndex = items.findIndex((item) => item.id === selectedId);
  const selectedItem = selectedIndex >= 0 ? items[selectedIndex] : undefined;

  const updatePosition = useCallback(() => {
    const rect = triggerRef.current?.getBoundingClientRect();
    if (!rect) return;
    setPosition({ top: rect.bottom + 8, left: rect.left, width: rect.width });
  }, []);

  const openMenu = useCallback(
    (index: number) => {
      if (disabled || items.length === 0) return;
      updatePosition();
      setActiveIndex(Math.max(0, Math.min(index, items.length - 1)));
      setOpen(true);
    },
    [disabled, items.length, updatePosition],
  );

  const closeMenu = useCallback(() => {
    setOpen(false);
    setActiveIndex(-1);
  }, []);

  const selectItem = useCallback(
    (item: NamespaceSwitcherItem) => {
      onChange(item.id);
      closeMenu();
      triggerRef.current?.focus();
    },
    [closeMenu, onChange],
  );

  useEffect(() => {
    if (!open) return;

    const handlePointerDown = (event: PointerEvent) => {
      if (
        event.target instanceof Node &&
        !rootRef.current?.contains(event.target) &&
        !listboxRef.current?.contains(event.target)
      ) {
        closeMenu();
      }
    };
    const handleDocumentKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key !== "Escape") return;
      event.preventDefault();
      closeMenu();
      triggerRef.current?.focus();
    };

    // 侧栏自身可滚动：下拉挂在 body 上，必须跟着 trigger 重新定位，否则会被裁掉。
    updatePosition();
    window.addEventListener("resize", updatePosition);
    window.addEventListener("scroll", updatePosition, true);
    document.addEventListener("pointerdown", handlePointerDown);
    document.addEventListener("keydown", handleDocumentKeyDown);
    return () => {
      window.removeEventListener("resize", updatePosition);
      window.removeEventListener("scroll", updatePosition, true);
      document.removeEventListener("pointerdown", handlePointerDown);
      document.removeEventListener("keydown", handleDocumentKeyDown);
    };
  }, [closeMenu, open, updatePosition]);

  const handleKeyDown = (event: KeyboardEvent<HTMLButtonElement>) => {
    if (disabled || items.length === 0) return;

    switch (event.key) {
      case "ArrowDown":
        event.preventDefault();
        if (!open) {
          openMenu(Math.max(selectedIndex, 0));
        } else {
          setActiveIndex((index) => Math.min(items.length - 1, index < 0 ? 0 : index + 1));
        }
        break;
      case "ArrowUp":
        event.preventDefault();
        if (!open) {
          openMenu(selectedIndex >= 0 ? selectedIndex : items.length - 1);
        } else {
          setActiveIndex((index) => Math.max(0, index < 0 ? items.length - 1 : index - 1));
        }
        break;
      case "Home":
        event.preventDefault();
        if (open) setActiveIndex(0);
        else openMenu(0);
        break;
      case "End":
        event.preventDefault();
        if (open) setActiveIndex(items.length - 1);
        else openMenu(items.length - 1);
        break;
      case "Enter":
      case " ":
        event.preventDefault();
        if (!open) {
          openMenu(Math.max(selectedIndex, 0));
        } else {
          const item = items[activeIndex] ?? selectedItem ?? items[0];
          if (item) selectItem(item);
        }
        break;
      case "Tab":
        closeMenu();
        break;
    }
  };

  return (
    <div ref={rootRef} className="namespace-switcher">
      <span id={`${id}-label`} className="sr-only">
        {label}
      </span>
      <button
        ref={triggerRef}
        type="button"
        role="combobox"
        className="namespace-switcher__trigger"
        aria-labelledby={`${id}-label ${id}-value`}
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-controls={listboxId}
        aria-activedescendant={open && activeIndex >= 0 ? `${id}-option-${activeIndex}` : undefined}
        aria-describedby={emptyHint ? `${id}-hint` : undefined}
        disabled={disabled}
        onClick={() => {
          if (open) closeMenu();
          else openMenu(Math.max(selectedIndex, 0));
        }}
        onKeyDown={handleKeyDown}
      >
        <NamespaceIcon icon={selectedItem?.icon} />
        <span id={`${id}-value`} className="namespace-switcher__value">
          {selectedItem?.name ?? placeholder}
        </span>
        {selectedItem?.isDefault ? (
          <span className="namespace-switcher__default">{t("namespaces.default")}</span>
        ) : null}
        <span aria-hidden className={`namespace-switcher__chevron ${open ? "is-open" : ""}`} />
      </button>

      {emptyHint ? (
        <span id={`${id}-hint`} className="app-header__namespace-empty-hint text-micro">
          {emptyHint}
        </span>
      ) : null}

      {open && position
        ? createPortal(
            <div
              ref={listboxRef}
              id={listboxId}
              role="listbox"
              className="namespace-switcher__listbox"
              aria-label={label}
              style={{ top: position.top, left: position.left, width: position.width }}
            >
              {items.map((item, index) => {
                const selected = item.id === selectedId;
                return (
                  <div
                    id={`${id}-option-${index}`}
                    key={item.id}
                    role="option"
                    aria-selected={selected}
                    tabIndex={-1}
                    data-active={activeIndex === index}
                    className="namespace-switcher__option"
                    onMouseDown={(event) => event.preventDefault()}
                    onMouseMove={() => setActiveIndex(index)}
                    onClick={() => selectItem(item)}
                    onKeyDown={(event) => {
                      if (event.key === "Enter" || event.key === " ") {
                        event.preventDefault();
                        selectItem(item);
                      }
                    }}
                  >
                    <NamespaceIcon icon={item.icon} />
                    <span className="namespace-switcher__option-name">{item.name}</span>
                    {item.isDefault ? (
                      <span className="namespace-switcher__default">
                        {t("namespaces.default")}
                      </span>
                    ) : null}
                  </div>
                );
              })}
            </div>,
            document.body,
          )
        : null}
    </div>
  );
}
