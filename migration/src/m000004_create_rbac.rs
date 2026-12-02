//! 授权：角色、策略、归属。
//!
//! 三张表分工明确：
//! - `roles`：角色本身。`namespace_id` 为 `NULL` 是全局角色（内置三个），非空是某个
//!   空间自己定义的角色；同名时空间内优先（解析顺序由应用层保证）。
//! - `casbin_rule`：角色 × 作用域 × 对象 × 动作，casbin 的 domain 模型
//!   `p, <role>, <dom>, <obj>, <act>`。`dom = '*'` 表示在任何作用域生效。
//! - `role_bindings`：谁在哪个作用域持有什么角色，多角色并存、权限取并集。
//!
//! 策略与内置角色都由本迁移写入——数据库是唯一来源，代码里没有内置策略常量。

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
                -- 角色：全局角色与空间自定义角色共用一张表
                CREATE TABLE "xdsd"."roles" (
                    id           uuid        PRIMARY KEY DEFAULT uuidv7(),
                    namespace_id uuid        REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    key          citext      NOT NULL,
                    name         text        NOT NULL,
                    description  text,
                    -- 内置角色：不可删，策略随版本发布
                    builtin      boolean     NOT NULL DEFAULT false,
                    created_at   timestamptz NOT NULL DEFAULT now()
                );
                CREATE UNIQUE INDEX "roles_global_key"
                    ON "xdsd"."roles" ("key") WHERE "namespace_id" IS NULL;
                CREATE UNIQUE INDEX "roles_namespace_key"
                    ON "xdsd"."roles" ("key", "namespace_id") WHERE "namespace_id" IS NOT NULL;

                INSERT INTO "xdsd"."roles" ("id", "namespace_id", "key", "name", "description", "builtin")
                VALUES
                    (uuidv7(), NULL, 'admin',    '管理员', '空间内全量；系统级可建删空间、管账号', true),
                    (uuidv7(), NULL, 'operator', '操作员', '改配置、发布、暂停推送；不能管空间与账号', true),
                    (uuidv7(), NULL, 'viewer',   '只读',   '空间内只读；看不到账号与 CLI 授权', true);

                -- 策略：按 casbin 的标准结构放六列，外部工具读写时不会因缺列报错。
                -- 本项目用 v0..v3（role / dom / obj / act），v4..v5 恒为 NULL。
                --
                -- 唯一约束必须带 `NULLS NOT DISTINCT`：PG 默认 `NULLS DISTINCT` 下
                -- v4..v5 全为 NULL 的两行不算重复，官方那个六列索引在 PG 上其实不防重
                -- （casbin 靠引擎的 `has_policy` 挡，我们绕过了引擎，必须让数据库这层真生效）。
                CREATE TABLE "xdsd"."casbin_rule" (
                    id    bigserial PRIMARY KEY,
                    ptype text NOT NULL,
                    v0    text,
                    v1    text,
                    v2    text,
                    v3    text,
                    v4    text,
                    v5    text,
                    CONSTRAINT casbin_rule_unique
                        UNIQUE NULLS NOT DISTINCT (ptype, v0, v1, v2, v3, v4, v5)
                );
                COMMENT ON TABLE "xdsd"."casbin_rule"
                    IS 'casbin 策略';


                INSERT INTO "xdsd"."casbin_rule" ("ptype", "v0", "v1", "v2", "v3")
                VALUES
                    -- 管理员：空间内全量；系统级里管空间、账号、CLI 授权
                    ('p', 'admin', '*', 'namespace', '*'),
                    ('p', 'admin', '*', 'config',    '*'),
                    ('p', 'admin', '*', 'instance',  '*'),
                    ('p', 'admin', '*', 'audit',     '*'),
                    ('p', 'admin', '*', 'push',      '*'),
                    ('p', 'admin', '*', 'member',    '*'),
                    ('p', 'admin', '*', 'user',      '*'),
                    ('p', 'admin', '*', 'cli_grant', '*'),
                    ('p', 'admin', '*', 'policy',    '*'),
                    ('p', 'admin', '*', 'token',     '*'),
                    -- 系统级设置（目前只有密文加密主密钥的查看/确认/导入）：
                    -- 换密钥影响全库存量密文，只给管理员
                    ('p', 'admin', '*', 'settings',  '*'),
                    -- 运营：读写配置、发布、暂停推送；实例与审计只读；不能管空间与账号
                    ('p', 'operator', '*', 'namespace', 'read'),
                    ('p', 'operator', '*', 'config',    '*'),
                    ('p', 'operator', '*', 'instance',  'read'),
                    ('p', 'operator', '*', 'audit',     'read'),
                    ('p', 'operator', '*', 'push',      '*'),
                    ('p', 'operator', '*', 'member',    'read'),
                    ('p', 'operator', '*', 'policy',    '*'),
                    -- 只读：空间内的东西都能看，看不到账号与 CLI 授权
                    ('p', 'viewer', '*', 'namespace', 'read'),
                    ('p', 'viewer', '*', 'config',    'read'),
                    ('p', 'viewer', '*', 'instance',  'read'),
                    ('p', 'viewer', '*', 'audit',     'read'),
                    ('p', 'viewer', '*', 'push',      'read'),
                    ('p', 'viewer', '*', 'member',    'read'),
                    ('p', 'viewer', '*', 'policy',    'read');

                -- 归属：一个人在一个作用域可以有多个角色，权限取并集。
                -- `namespace_id` 为 NULL 是系统级绑定。
                CREATE TABLE "xdsd"."role_bindings" (
                    id           uuid        PRIMARY KEY DEFAULT uuidv7(),
                    user_id      uuid        NOT NULL
                                 REFERENCES "xdsd"."users" ("id") ON DELETE CASCADE,
                    namespace_id uuid
                                 REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    role_id      uuid        NOT NULL
                                 REFERENCES "xdsd"."roles" ("id") ON DELETE CASCADE,
                    created_at   timestamptz NOT NULL DEFAULT now()
                );
                -- 只保证「同一作用域同一角色不重复」（授予幂等），不限制角色个数
                CREATE UNIQUE INDEX "role_bindings_system_key"
                    ON "xdsd"."role_bindings" ("user_id", "role_id")
                    WHERE "namespace_id" IS NULL;
                CREATE UNIQUE INDEX "role_bindings_namespace_key"
                    ON "xdsd"."role_bindings" ("user_id", "namespace_id", "role_id")
                    WHERE "namespace_id" IS NOT NULL;
                -- 反查「这个空间有哪些人」
                CREATE INDEX "role_bindings_namespace_idx"
                    ON "xdsd"."role_bindings" ("namespace_id")
                    WHERE "namespace_id" IS NOT NULL;
                -- 删角色要级联清绑定，两列唯一索引都以 user_id 打头，按 role_id 找用不上
                CREATE INDEX "role_bindings_role_idx"
                    ON "xdsd"."role_bindings" ("role_id");
                "#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
                DROP TABLE IF EXISTS "xdsd"."role_bindings";
                DROP TABLE IF EXISTS "xdsd"."casbin_rule";
                DROP TABLE IF EXISTS "xdsd"."roles";
                "#,
            )
            .await?;
        Ok(())
    }
}
