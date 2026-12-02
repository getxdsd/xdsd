//! 策略配置四表：`policies`（草稿 + 发布态）、`policy_versions`（版本历史）、
//! `policy_target`（发布时展开的服务关联）。
//!
//! 1. **匹配规则**（`priority` + `match_type` + `match_expr`，都写在 YAML 里）；
//! 2. **发布时展开**成 `policy_target`（草稿不展开、不推送）。
//!
//! 版本分两层，别混：`policies.version` / `policy_versions.version` 是**配置层**
//! 版本（空间级微秒时间戳，回滚也往前推）；xDS 的 `version_info` 是**下发层**
//! 版本，由快照构建单独分配，永不回退。两者关联（策略变更会让 xDS 版本前进）
//! 但互不替代。

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
                CREATE TABLE "xdsd"."policies" (
                    id             uuid        PRIMARY KEY DEFAULT uuidv7(),
                    namespace_id   uuid        NOT NULL
                                               REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    -- 策略名，空间内唯一，给人看的（不是匹配目标）
                    name           text        NOT NULL,

                    -- ===== 草稿：可随时保存，不展开、不推送 =====
                    draft_source   text        NOT NULL,
                    draft_parsed   jsonb       NOT NULL,
                    draft_rev      bigint      NOT NULL DEFAULT 1,

                    -- ===== 发布态：发布时才写，写完立刻展开到 policy_target =====
                    value_source   text,
                    value_parsed   jsonb,
                    -- 从 value_parsed 冗余出来的排序列：数值小优先
                    priority       integer,
                    published_at   timestamptz,

                    -- 禁用：非空 = 不参与展开与推送，但保留配置与历史
                    disabled_at    timestamptz,
                    -- 软删：非空 = 读路径隐身。行不真删——版本历史要留着，
                    -- 误删靠「回滚到删除前的版本」恢复
                    deleted_at     timestamptz,
                    -- 最近一次任意变更（发布/回滚/禁用/删除）的配置层版本
                    version        bigint      NOT NULL DEFAULT 0,
                    -- 最近一次**发布/回滚**的版本。禁用期间 `version` 指向禁用那一版，
                    -- 而线上实际生效的是这个——回显必须用它
                    published_version bigint   NOT NULL DEFAULT 0,
                    -- 到期时刻；NULL = 永不过期
                    expires_at     timestamptz,

                    created_at     timestamptz NOT NULL DEFAULT now(),
                    updated_at     timestamptz NOT NULL DEFAULT now(),

                    CONSTRAINT policies_ns_name_key UNIQUE (namespace_id, name),
                    CONSTRAINT policies_name_chk CHECK (name ~ '^[A-Za-z0-9._-]{1,64}$'),
                    -- 发布态四列要么同时有值，要么同时为空
                    CONSTRAINT policies_published_chk CHECK (
                        (value_source IS NULL AND value_parsed IS NULL
                         AND priority IS NULL AND published_at IS NULL)
                        OR (value_source IS NOT NULL AND value_parsed IS NOT NULL
                            AND priority IS NOT NULL AND published_at IS NOT NULL)
                    )
                );

                COMMENT ON TABLE "xdsd"."policies"
                    IS '策略配置：草稿 + 发布态同表；发布时展开到 policy_target';
                COMMENT ON COLUMN "xdsd"."policies"."draft_parsed"
                    IS '草稿的归一化 JSON：priority / match{type,services,selector,prefix} + 白名单字段';
                COMMENT ON COLUMN "xdsd"."policies"."priority"
                    IS '从发布态 JSON 冗余出来的排序键：数值小优先';
                COMMENT ON COLUMN "xdsd"."policies"."version"
                    IS '最近一次任意变更的配置层版本；xDS 的 version_info 是另一层，不要混';
                COMMENT ON COLUMN "xdsd"."policies"."published_version"
                    IS '最近一次发布/回滚的版本；禁用/删除不推进它，回显用这个';
                COMMENT ON COLUMN "xdsd"."policies"."disabled_at"
                    IS '非空 = 已禁用：不展开、不推送，但配置与版本历史保留';
                COMMENT ON COLUMN "xdsd"."policies"."deleted_at"
                    IS '非空 = 已删除（软删）：读路径隐身；版本历史保留，可回滚恢复';

                CREATE TABLE "xdsd"."policy_versions" (
                    id               uuid        PRIMARY KEY DEFAULT uuidv7(),
                    namespace_id     uuid        NOT NULL
                                                 REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    policy_id        uuid        NOT NULL
                                                 REFERENCES "xdsd"."policies" ("id") ON DELETE CASCADE,
                    version          bigint      NOT NULL,
                    -- 这次变更是什么：publish / disable / enable / delete / rollback
                    change_kind      text        NOT NULL,
                    -- 完整快照：当时的 YAML 原文，只增不改
                    source           text        NOT NULL,
                    priority         integer     NOT NULL,
                    -- **当时的展开结果**：[{serviceId, serviceName, matchedBy}]
                    -- 回滚时重新展开而不是复用它，但留在这里才能回答
                    -- 「那一版当时影响了哪些服务」
                    targets          jsonb       NOT NULL,
                    -- 回滚产生的版本行记「从哪一版回滚来」；其余为 NULL
                    rolled_back_from bigint,
                    created_at       timestamptz NOT NULL DEFAULT now(),
                    CONSTRAINT policy_versions_policy_version_key UNIQUE (policy_id, version)
                );

                COMMENT ON TABLE "xdsd"."policy_versions"
                    IS '策略变更历史：发布/禁用/启用/删除/回滚各一行，存完整快照与当时的展开结果，只增不改';
                COMMENT ON COLUMN "xdsd"."policy_versions"."targets"
                    IS '当时的展开结果快照；回滚时重新展开，此列只用于追溯影响面';

                CREATE INDEX "policy_versions_policy_idx"
                    ON "xdsd"."policy_versions" ("policy_id", "version" DESC);

                -- 发布时展开的服务关联。草稿不展开，所以这张表只反映「已发布的匹配结果」。
                -- 服务新建 / 删除 / 改标签时要重算相关策略的展开结果。
                CREATE TABLE "xdsd"."policy_target" (
                    policy_id     uuid        NOT NULL
                                              REFERENCES "xdsd"."policies" ("id") ON DELETE CASCADE,
                    namespace_id  uuid        NOT NULL,
                    service_id    uuid        NOT NULL
                                              REFERENCES "xdsd"."services" ("id") ON DELETE CASCADE,
                    -- 命中的方式：explicit / label / prefix / all_in_namespace
                    matched_by    text        NOT NULL,
                    -- 冗余策略的 priority，反查时直接排序，不必 join policies
                    priority      integer     NOT NULL,
                    expanded_at   timestamptz NOT NULL DEFAULT now(),
                    PRIMARY KEY (policy_id, service_id)
                );

                COMMENT ON TABLE "xdsd"."policy_target"
                    IS '策略发布时展开出的服务关联；推送时按 (namespace, service) 反查候选策略';

                CREATE INDEX "policy_target_service_idx"
                    ON "xdsd"."policy_target" ("namespace_id", "service_id", "priority");
                "#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"DROP TABLE IF EXISTS "xdsd"."policy_target";
                   DROP TABLE IF EXISTS "xdsd"."policy_versions";
                   DROP TABLE IF EXISTS "xdsd"."policies";"#,
            )
            .await?;
        Ok(())
    }
}
