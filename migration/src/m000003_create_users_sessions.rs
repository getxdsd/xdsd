//! 账号与会话。
//!
//! 账号标识是**邮箱**：唯一键与登录名。
//!
//! 两个文本列都是 `citext`（`init` 里装好的扩展）：**大小写不敏感由类型保证**，
//! 不靠 `lower()` 表达式索引或 `CHECK (col = lower(col))` 这类自造轮子。
//!
//! `sessions` 同时是凭据表：浏览器会话、CI 令牌、CLI 通道授权都在这里，按 `kind` 区分。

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
                CREATE TABLE "xdsd"."users" (
                    id            uuid        PRIMARY KEY DEFAULT uuidv7(),
                    email         citext      NOT NULL,
                    nickname      citext,
                    password_hash text        NOT NULL,
                    settings      jsonb,
                    disabled      boolean     NOT NULL DEFAULT false,
                    failed_logins integer     NOT NULL DEFAULT 0,
                    locked_until  timestamptz,
                    created_at    timestamptz NOT NULL DEFAULT now(),
                    updated_at    timestamptz,
                    CONSTRAINT users_email_key UNIQUE (email),
                    CONSTRAINT users_nickname_key UNIQUE (nickname),
                    CONSTRAINT users_failed_logins_chk CHECK (failed_logins >= 0),
                    -- 细的格式校验在 `xdsd_store::auth::normalize_email`，
                    -- 这里只挡「明显不是邮箱」的值，避免数据库与代码两套规则打架
                    CONSTRAINT users_email_chk
                        CHECK (email ~ '^[^@[:space:]]+@[^@[:space:]]+\.[^@[:space:]]+$'),
                    -- 昵称是展示名：设了就必须是「去空白后的 1..=32 个非控制字符」，没设就是 NULL
                    CONSTRAINT users_nickname_chk
                        CHECK (nickname IS NULL
                               OR (nickname::text = btrim(nickname::text)
                                   AND char_length(nickname) BETWEEN 1 AND 32
                                   AND nickname !~ '[[:cntrl:]]'))
                );

                COMMENT ON TABLE "xdsd"."users"
                    IS '用户基本表';

                CREATE TABLE "xdsd"."sessions" (
                    id            uuid        PRIMARY KEY DEFAULT uuidv7(),
                    -- cli 通道没有账号，其余载体必须有
                    user_id       uuid        REFERENCES "xdsd"."users" ("id") ON DELETE CASCADE,
                    kind          text        NOT NULL DEFAULT 'session',
                    -- 会话来源：browser / cli / ci，只用于审计与排查
                    client        text        NOT NULL DEFAULT 'browser',
                    token_hash    bytea       NOT NULL,
                    created_at    timestamptz NOT NULL DEFAULT now(),
                    expires_at    timestamptz NOT NULL,
                    last_used_at  timestamptz,
                    revoked_at    timestamptz,
                    client_ip     inet,
                    user_agent    text,
                    -- 允许的来源网段；NULL 或空数组 = 不限
                    allowed_cidrs cidr[],
                    -- ctl 启动时托管轮换的那条
                    auto_created  boolean     NOT NULL DEFAULT false,
                    -- 只收单个地址，不收网段
                    CHECK (masklen(client_ip) IN (32, 128)),
                    CONSTRAINT sessions_token_hash_key UNIQUE (token_hash),
                    CONSTRAINT sessions_client_chk CHECK (client IN ('browser', 'cli', 'ci')),
                    CONSTRAINT sessions_kind_chk CHECK (kind IN ('session', 'ci', 'cli')),
                    CONSTRAINT sessions_actor_chk CHECK (kind = 'cli' OR user_id IS NOT NULL)
                );

                CREATE INDEX "sessions_user_idx" ON "xdsd"."sessions" ("user_id");

                -- 托管的那条全库只一条；人工创建的可以任意多条
                CREATE UNIQUE INDEX "sessions_cli_singleton"
                    ON "xdsd"."sessions" ("kind")
                    WHERE "kind" = 'cli' AND "auto_created" AND "revoked_at" IS NULL;

                -- 定期清理按「过期满 N 天」与「吊销满 N 天」两个条件删，
                -- 是 OR 关系，两条各自走索引
                CREATE INDEX "sessions_expires_idx"
                    ON "xdsd"."sessions" ("expires_at");
                CREATE INDEX "sessions_revoked_idx"
                    ON "xdsd"."sessions" ("revoked_at") WHERE "revoked_at" IS NOT NULL;


                CREATE TABLE "xdsd"."user_avatar" (
                    id           uuid        PRIMARY KEY DEFAULT uuidv7(),
                    user_id      uuid        NOT NULL
                                 REFERENCES "xdsd"."users" ("id") ON DELETE CASCADE,
                    data         bytea       NOT NULL,
                    mime_type    varchar(100) NOT NULL
                                 CHECK (mime_type IN ('image/webp', 'image/jpeg', 'image/png')),
                    sha256       varchar(64) NOT NULL,
                    created_at   timestamptz NOT NULL DEFAULT now(),
                    updated_at   timestamptz NOT NULL DEFAULT now(),
                    CONSTRAINT user_avatar_user_id_key UNIQUE (user_id),
                    CONSTRAINT ck_user_avatar_size
                        CHECK (octet_length(data) BETWEEN 1 AND 204800),
                    CONSTRAINT ck_user_avatar_sha256
                        CHECK (sha256 ~ '^[0-9a-f]{64}$')
                );

                -- 已压缩的图片再走 TOAST 压缩是纯浪费：跳过它，读取更快
                ALTER TABLE "xdsd"."user_avatar"
                    ALTER COLUMN "data" SET STORAGE EXTERNAL;

                COMMENT ON TABLE "xdsd"."user_avatar" IS '账号当前头像（每人一张），二进制存 PG';
                COMMENT ON COLUMN "xdsd"."user_avatar"."data" IS '压缩后的头像二进制，不存 Base64 文本';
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
                DROP TABLE IF EXISTS "xdsd"."user_avatar";
                DROP TABLE IF EXISTS "xdsd"."sessions";
                DROP TABLE IF EXISTS "xdsd"."users";
                "#,
            )
            .await?;
        Ok(())
    }
}
