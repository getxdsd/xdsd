//! 数据面凭证表：代理与 SDK 连 xDS 端口时出示的令牌。
//!
//! 令牌**绑定空间**（不绑单个代理，1.0 不做单代理吊销粒度）；明文只在签发时
//! 返回一次，库里只存 sha256。吊销与过期都靠**服务端查表**判定，不依赖令牌
//! 自身携带的有效期——否则吊销就没法即时生效。
//!
//! `name` 是给人看的标识（同名同空间唯一）：只有一串哈希的列表没法运维。
//! `token_hint` 存明文前 8 位十六进制，列表里据此对上「哪台机器用的是哪条」。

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
                CREATE TABLE "xdsd"."proxy_tokens" (
                    id            uuid        PRIMARY KEY DEFAULT uuidv7(),
                    namespace_id  uuid        NOT NULL
                                              REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    name          citext      NOT NULL,
                    token_hash    bytea       NOT NULL,
                    token_hint    text        NOT NULL,
                    created_by    citext      NOT NULL,
                    created_at    timestamptz NOT NULL DEFAULT now(),
                    last_used_at  timestamptz,
                    expires_at    timestamptz,
                    revoked_at    timestamptz,
                    CONSTRAINT proxy_tokens_hash_key UNIQUE (token_hash),
                    CONSTRAINT proxy_tokens_ns_name_key UNIQUE (namespace_id, name),
                    CONSTRAINT proxy_tokens_name_chk CHECK (name ~ '^[A-Za-z0-9._-]{1,64}$'),
                    CONSTRAINT proxy_tokens_hint_chk CHECK (token_hint ~ '^[0-9a-f]{8}$')
                );

                -- 鉴权路径按哈希查（唯一索引已覆盖），列表路径按空间查
                CREATE INDEX "proxy_tokens_namespace_idx"
                    ON "xdsd"."proxy_tokens" ("namespace_id", "created_at");

                COMMENT ON TABLE "xdsd"."proxy_tokens"
                    IS '数据面凭证：绑空间、只存哈希、吊销即时生效';
                COMMENT ON COLUMN "xdsd"."proxy_tokens"."token_hint"
                    IS '明文前 8 位十六进制，供列表辨识（不足以还原明文）';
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
                DROP TABLE IF EXISTS "xdsd"."proxy_tokens";
                DELETE FROM "xdsd"."casbin_rule"
                      WHERE "ptype" = 'p' AND "v0" = 'admin'
                        AND "v1" = '*' AND "v2" = 'token';
                "#,
            )
            .await?;
        Ok(())
    }
}
