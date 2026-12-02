/**
 * 主题 + 语言切换
 *
 * 登录页和面板都要有：**未登录的人也应该能切语言**（否则看不懂登录页就没救了），
 * 主题同理（首屏主题由 index.html 的内联脚本按系统偏好决定，用户随时可以推翻）。
 *
 * 两者都只写本地偏好；语言额外同步到账号——已登录时 `PUT /auth/settings/language`，
 * 未登录时同步失败也无所谓（本地已经生效，登录后 `syncWithAccount` 会再推一次）。
 *
 * 交互约定：图标按钮 32（紧凑 28）、只放图标但 `aria-label` 必须有，
 * Tooltip 说的是「点下去会发生什么」，aria-label 说的是「这个按钮是什么」。
 */

import { Button, Dropdown, Menu, Message, Tooltip } from "@arco-design/web-react";
import { IconLanguage, IconMoon, IconSun } from "@arco-design/web-react/icon";

import { LANGUAGES, type Language, useI18n } from "@/i18n";
import { API_PREFIX } from "@/infra/env";
import { putJson } from "@/infra/http";
import { useRuntimeStore } from "@/stores/runtime";

interface Props {
  /** 紧凑模式：用于登录页角落 */
  compact?: boolean;
}

export default function PreferenceControls({ compact = false }: Props) {
  const theme = useRuntimeStore((state) => state.theme);
  const toggleTheme = useRuntimeStore((state) => state.toggleTheme);
  const user = useRuntimeStore((state) => state.user);
  const { t, language, setLanguage } = useI18n();

  // Arco 的 small=28、default=32，正好对上设计里的两档尺寸（见 arco-overrides.css）
  const size = compact ? "small" : "default";

  const pickLanguage = (next: Language) => {
    if (next === language) return;
    setLanguage(next);
    // 未登录时没人可同步，跳过（登录后由 syncWithAccount 推上去）
    if (!user) return;
    void putJson(`${API_PREFIX}/auth/settings/language`, { value: next }).catch(() => {
      Message.warning(t("layout.language.syncFailed"));
    });
  };

  return (
    <div className="flex items-center gap-1">
      <Tooltip content={theme === "dark" ? t("layout.theme.toLight") : t("layout.theme.toDark")}>
        <Button
          className="pref-btn"
          size={size}
          type="text"
          aria-label={t("layout.theme.toggle")}
          onClick={toggleTheme}
          icon={theme === "dark" ? <IconSun /> : <IconMoon />}
        />
      </Tooltip>
      <Dropdown
        trigger="click"
        position="br"
        droplist={
          <Menu selectedKeys={[language]} onClickMenuItem={(key) => pickLanguage(key as Language)}>
            {LANGUAGES.map((item) => (
              <Menu.Item key={item}>
                {t(`layout.language.${item === "zh-CN" ? "zh" : "en"}`)}
              </Menu.Item>
            ))}
          </Menu>
        }
      >
        <Button
          className="pref-btn"
          size={size}
          type="text"
          aria-label={t("layout.language.toggle")}
          icon={<IconLanguage />}
        />
      </Dropdown>
    </div>
  );
}
