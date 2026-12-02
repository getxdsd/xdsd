/**
 * 配置：三种形态的容器（基础 / 组合 / 密文）
 *
 * 三种形态共用一层权限面（`config`），数据上却完全分开：
 *
 * - **基础**：单个 KV 单元，内容是任意 YAML，系统只校验语法、不解读字段；
 *   带版本历史、与当前值的 diff、回滚、生效窗口。
 * - **组合**：纯关系单元，按 key 名称引用若干 base 并按顺序合并；不持有内容，
 *   编辑成员即原子更新，另有禁用/启用与「展开后长什么样」的预览。
 * - **密文**：与基础配置同构，但值 AEAD 加密落库、写入即封存，任何接口都不回明文；
 *   配置内容里用 `${{ secrets.<key> }}` 引用。
 *
 * 不拆成三个菜单：它们描述的是同一批 KV 的不同形态（明文 / 拼装 / 密文），
 * 来回跳只会让「我改的到底是哪一层」变模糊。权限面也完全一样，拆开等于在
 * 两处找同一件东西。列表与编辑器都在 tab 内完成，不占独立路由。
 */

import { Tabs } from "@arco-design/web-react";
import { useParams } from "react-router";

import PageShell from "@/components/PageShell";
import { useI18n } from "@/i18n";

// TODO 3个TAB的访问都要体现到路由中，即基于路由来切换页面。
import BaseConfigsTab from "./base-tab";
import CombinedTab from "./combined-tab";
import SecretsTab from "./secrets-tab";

export default function ConfigsPage() {
  const { nsId = "" } = useParams();
  const { t } = useI18n();
  return (
    <PageShell title={t("configs.title")} description={t("configs.description")}>
      <Tabs type="line" size="small">
        <Tabs.TabPane key="base" title={t("configs.tab.base")}>
          <BaseConfigsTab nsId={nsId} />
        </Tabs.TabPane>
        <Tabs.TabPane key="combined" title={t("configs.tab.combined")}>
          <CombinedTab nsId={nsId} />
        </Tabs.TabPane>
        <Tabs.TabPane key="secrets" title={t("secrets.title")}>
          <SecretsTab nsId={nsId} />
        </Tabs.TabPane>
      </Tabs>
    </PageShell>
  );
}
