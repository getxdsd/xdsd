//! 建 `configs` / `config_versions` / `combined_configs` / `combined_refs` /
//! `secrets` 五张表。
//!
//! 业务配置（`configs`）：键值单元，key 空间内唯一。**内容是任意 YAML，系统只
//! 校验语法、不解读字段**。
//!
//! 回滚 = 用历史内容覆盖当前并产生新版本。配置删除时版本行级联删除。
//!
//! 组合（`combined_configs`）：纯关系单元，不持有内容——成员只按 key 名称引用
//! （`combined_refs.member_key`，citext，对 configs 无外键），base 删除后引用
//! 悬空，合并时按缺失跳过。直接生效无草稿：编辑成员/顺序即原子更新并推进
//! `version`（空间级微秒时间戳）；`rev` 做编辑乐观锁；`disabled_at` 随时禁用/
//! 启用，禁用在读取路径上等价于不存在。组合只准引用 base（禁嵌套）。
//!
//! 密文（`secrets`）：与业务配置分表，AEAD 加密落库；业务配置内容里通过
//! `${{ secrets.KEY }}` 引用，解析时才解密。写入后任何接口都不回明文。
//! 加密密钥在迁移时随机生成、存入 `settings`（键 `secrets.master_key`，JSON
//! 对象：key/origin/confirmed），运行期每次加解密从库里现取；密钥轮换未实现，
//! 真有需要走 CLI 手工换。

//! `configs.key` / `secrets.key` 用 `citext`：比对（唯一约束、按 key 查找）
//! 大小写不敏感，读取时保留写入时的原始大小写。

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
                CREATE TABLE "xdsd"."configs" (
                    id            uuid        PRIMARY KEY DEFAULT uuidv7(),
                    namespace_id  uuid        NOT NULL REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    key           citext      NOT NULL,
                    source        text        NOT NULL,
                    -- 内容修订号，编辑接口用它做乐观锁
                    rev           bigint      NOT NULL DEFAULT 1,
                    -- 生效起始时刻。默认 now() = 写入即生效；设成未来时刻则到点才生效
                    published_at  timestamptz NOT NULL DEFAULT now(),
                    -- 到期时刻；NULL = 永不过期。到期后对使用侧隐身（读取路径
                    -- 等价于不存在），可续期
                    expires_at    timestamptz,
                    created_at    timestamptz NOT NULL DEFAULT now(),
                    updated_at    timestamptz NOT NULL DEFAULT now(),
                    CONSTRAINT configs_ns_key_key UNIQUE (namespace_id, key),
                    CONSTRAINT configs_key_chk CHECK (key ~ '^[A-Za-z0-9._-]{1,64}$')
                );

                COMMENT ON TABLE "xdsd"."configs"
                    IS '业务配置：内容为任意 YAML，写入即生效，key 空间内唯一';
                COMMENT ON COLUMN "xdsd"."configs"."source"
                    IS '当前内容，原样 YAML（只验语法，不限内容）';
                COMMENT ON COLUMN "xdsd"."configs"."rev"
                    IS '内容修订号，编辑接口用它做乐观锁';
                COMMENT ON COLUMN "xdsd"."configs"."published_at"
                    IS '生效起始时刻；默认 now() = 写入即生效，可设为未来做定时生效';
                COMMENT ON COLUMN "xdsd"."configs"."expires_at"
                    IS '到期时刻；NULL = 永不过期。到期后读取路径等价于不存在，可续期';

                -- 生效集合按 expires_at 过滤；部分索引省掉永不过期的绝大多数行
                CREATE INDEX "configs_expires_idx"
                    ON "xdsd"."configs" ("expires_at") WHERE "expires_at" IS NOT NULL;

                CREATE TABLE "xdsd"."config_versions" (
                    id               uuid        PRIMARY KEY DEFAULT uuidv7(),
                    namespace_id     uuid        NOT NULL REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    config_id        uuid        NOT NULL REFERENCES "xdsd"."configs" ("id") ON DELETE CASCADE,
                    version          bigint      NOT NULL,
                    source           text        NOT NULL,
                    -- 回滚产生的版本行记「从哪一版回滚来」；正常写入为 NULL
                    rolled_back_from bigint,
                    created_at       timestamptz NOT NULL DEFAULT now(),
                    CONSTRAINT config_versions_config_version_key UNIQUE (config_id, version)
                );

                COMMENT ON TABLE "xdsd"."config_versions"
                    IS '业务配置的写入历史：一次写入一行，version 即该次写入时的空间版本（微秒时间戳）';
                COMMENT ON COLUMN "xdsd"."config_versions"."rolled_back_from"
                    IS '回滚时指向被回滚到的历史版本；正常写入为 NULL';

                CREATE INDEX "config_versions_config_id_idx"
                    ON "xdsd"."config_versions" ("config_id", "version" DESC);

                -- 密文独立存储：AEAD 加密落库，明文只存在于解密后的内存里；
                -- 不设版本历史（审计记录写入事件但不记值，历史密文行只会扩大泄漏面）
                CREATE TABLE "xdsd"."secrets" (
                    id           uuid        PRIMARY KEY DEFAULT uuidv7(),
                    namespace_id uuid        NOT NULL REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    key          citext      NOT NULL,
                    -- 加密载荷：nonce(24B) ‖ ciphertext ‖ tag(16B)
                    value_enc    bytea       NOT NULL,
                    -- 加密所用密钥的版本标识（sha256(密钥) 前 8 hex）；换钥后写入
                    -- 即换成新 id，读取按此列选钥
                    key_id       text        NOT NULL,
                    rev          bigint      NOT NULL DEFAULT 1,
                    created_at   timestamptz NOT NULL DEFAULT now(),
                    updated_at   timestamptz NOT NULL DEFAULT now(),
                    CONSTRAINT secrets_ns_key_key UNIQUE (namespace_id, key),
                    CONSTRAINT secrets_key_chk CHECK (key ~ '^[A-Za-z0-9._-]{1,64}$')
                );

                COMMENT ON TABLE "xdsd"."secrets"
                    IS '密文：AEAD 加密落库，写入后任何接口都不回明文，只在配置解析时解密使用';
                COMMENT ON COLUMN "xdsd"."secrets"."value_enc"
                    IS 'XChaCha20-Poly1305 载荷：nonce(24B) ‖ ciphertext ‖ tag(16B)';
                COMMENT ON COLUMN "xdsd"."secrets"."key_id"
                    IS '加密所用密钥版本（sha256(密钥) 前 8 hex）；密钥轮换按此列选钥解密';
                COMMENT ON COLUMN "xdsd"."secrets"."rev"
                    IS '内容修订号，编辑接口用它做乐观锁';

                CREATE TABLE "xdsd"."combined_configs" (
                    id            uuid        PRIMARY KEY DEFAULT uuidv7(),
                    namespace_id  uuid        NOT NULL REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    key           citext      NOT NULL,
                    version       bigint      NOT NULL,
                    rev           bigint      NOT NULL DEFAULT 1,
                    disabled_at   timestamptz,
                    created_at    timestamptz NOT NULL DEFAULT now(),
                    updated_at    timestamptz NOT NULL DEFAULT now(),
                    CONSTRAINT combined_configs_ns_key_key UNIQUE (namespace_id, key),
                    CONSTRAINT combined_configs_key_chk CHECK (key ~ '^[A-Za-z0-9._-]{1,64}$')
                );

                COMMENT ON TABLE "xdsd"."combined_configs"
                    IS '组合配置：纯关系单元，不持有内容；成员按 key 引用，直接生效无草稿';
                COMMENT ON COLUMN "xdsd"."combined_configs"."version"
                    IS '最近一次关系变更时推进出的空间级版本（微秒时间戳）';
                COMMENT ON COLUMN "xdsd"."combined_configs"."rev"
                    IS '关系修订号，编辑接口用它做乐观锁';
                COMMENT ON COLUMN "xdsd"."combined_configs"."disabled_at"
                    IS '禁用时刻；非空 = 已禁用，读取路径上等价于不存在';

                CREATE TABLE "xdsd"."combined_refs" (
                    id            uuid  PRIMARY KEY DEFAULT uuidv7(),
                    namespace_id  uuid  NOT NULL REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    combined_id   uuid  NOT NULL REFERENCES "xdsd"."combined_configs" ("id") ON DELETE CASCADE,
                    member_key    citext NOT NULL,
                    position      int   NOT NULL,
                    CONSTRAINT combined_refs_combined_member_key UNIQUE (combined_id, member_key),
                    CONSTRAINT combined_refs_combined_position UNIQUE (combined_id, position),
                    CONSTRAINT combined_refs_member_key_chk CHECK (member_key ~ '^[A-Za-z0-9._-]{1,64}$'),
                    CONSTRAINT combined_refs_position_chk CHECK (position >= 1)
                );

                COMMENT ON TABLE "xdsd"."combined_refs"
                    IS '组合成员引用：按 key 名称引用 base 配置（citext，比对大小写不敏感），无外键关联；base 删除后引用悬空，合并时按缺失跳过；position 定合并顺序';
                "#,
            )
            .await?;

        // 密文加密主密钥：迁移时随机生成，存 `settings`（JSON 对象：key = 64 位
        // hex，origin = 来源，confirmed = 是否已确认）。系统生成的密钥 confirmed
        // 置 false，由管理面引导用户确认；用户自己导入的密钥直接 confirmed = true。
        // gen_random_bytes 来自 pgcrypto（`init` 里装好）。
        // 幂等保护：键已存在就不再生成，避免重放迁移把密钥换掉导致存量密文解不开。
        manager
            .get_connection()
            .execute_unprepared(
                r#"
                INSERT INTO "xdsd"."settings" ("key", "value")
                SELECT 'secrets.master_key', jsonb_build_object(
                           'key', encode(gen_random_bytes(32), 'hex'),
                           'origin', 'system_generated', -- system_generated or user_provided
                           'confirmed', false -- 是否确定使用该key，否则重新自定义
                        )
                WHERE NOT EXISTS (
                    SELECT 1 FROM "xdsd"."settings" WHERE "key" = 'secrets.master_key'
                );
                "#,
            )
            .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // 密文加密主密钥随表一起移除（不留孤儿配置项）。
        // pgcrypto 扩展不卸载， 与 citext 同一惯例：避免误删其它使用者共享的扩展。
        manager
            .get_connection()
            .execute_unprepared(
                r#"
                DELETE FROM "xdsd"."settings" WHERE "key" = 'secrets.master_key';
                "#,
            )
            .await?;

        manager
            .get_connection()
            .execute_unprepared(
                r#"
                DROP TABLE IF EXISTS "xdsd"."combined_refs";
                DROP TABLE IF EXISTS "xdsd"."combined_configs";
                DROP INDEX IF EXISTS "xdsd"."config_versions_config_id_idx";
                DROP TABLE IF EXISTS "xdsd"."config_versions";
                DROP TABLE IF EXISTS "xdsd"."configs";
                DROP TABLE IF EXISTS "xdsd"."secrets";
                "#,
            )
            .await?;
        Ok(())
    }
}
