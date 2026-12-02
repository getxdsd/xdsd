//! 两步验证（TOTP）凭据表。
//!
//! 两个因子分开存：`user_totp` 一人一行放 **TOTP 种子与验证状态**，
//! `user_totp_recovery_codes` 放一次性恢复码的哈希。种子和口令的处理方式不同——
//! 口令能哈希是因为永远不需要还原，而种子必须能被服务端还原才能算码，
//! 所以它**加密存**（与 `secrets` 表同一把主密钥）：拿到库不等于能伪造验证码。
//!
//! 几个业务状态的落点：
//! - `confirmed_at IS NULL` = 点了「开始绑定」但还没验过一次码，不算数；
//! - `last_step` = 最近一次被接受的 TOTP 时间步，同一 step 只收一次（防同码重放）；
//! - `failed_attempts` / `locked_until` = 验证失败限速，连续错满就把这一列锁一小段时间。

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
                CREATE TABLE "xdsd"."user_totp" (
                    id               uuid        PRIMARY KEY DEFAULT uuidv7(),
                    user_id          uuid        NOT NULL UNIQUE
                                                 REFERENCES "xdsd"."users" ("id") ON DELETE CASCADE,
                    secret           bytea       NOT NULL,
                    secret_key_id    text        NOT NULL,
                    confirmed_at     timestamptz, -- 为空即未完成绑定
                    last_step        bigint,
                    created_at       timestamptz NOT NULL DEFAULT now(),
                    updated_at       timestamptz NOT NULL DEFAULT now(),
                    CONSTRAINT user_totp_key_id_chk CHECK (secret_key_id ~ '^[0-9a-f]{8}$')
                );

                CREATE TRIGGER "user_totp_set_updated_at"
                    BEFORE UPDATE ON "xdsd"."user_totp"
                    FOR EACH ROW EXECUTE FUNCTION "xdsd"."set_updated_at"();

                COMMENT ON TABLE "xdsd"."user_totp"
                    IS '两步验证种子与状态';
                COMMENT ON COLUMN "xdsd"."user_totp"."last_step"
                    IS '最近一次被接受的 TOTP 时间步，用于拒绝重复提交同一个码';

                CREATE TABLE "xdsd"."user_totp_recovery_codes" (
                    id          uuid        PRIMARY KEY DEFAULT uuidv7(),
                    user_id     uuid        NOT NULL
                                            REFERENCES "xdsd"."users" ("id") ON DELETE CASCADE,
                    code_hash   text        NOT NULL,
                    used_at     timestamptz,
                    created_at  timestamptz NOT NULL DEFAULT now(),
                    CONSTRAINT user_totp_recovery_codes_hash_key UNIQUE (code_hash)
                );

                CREATE UNIQUE INDEX IF NOT EXISTS "user_totp_user_id_key"
                    ON "xdsd"."user_totp" ("user_id");

                COMMENT ON INDEX "xdsd"."user_totp_user_id_key"
                    IS '一人最多一条两步验证记录：绑定 upsert 依赖它';

                -- 登录时按人查未用的码；已是唯一索引的第二列，单独建部分索引只为缩小扫描
                CREATE INDEX "user_totp_recovery_codes_user_idx"
                    ON "xdsd"."user_totp_recovery_codes" ("user_id")
                    WHERE "used_at" IS NULL;

                COMMENT ON TABLE "xdsd"."user_totp_recovery_codes"
                    IS '一次性恢复码：只存哈希，用掉即记 used_at，重新生成时整批替换';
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
                DROP INDEX IF EXISTS "xdsd"."user_totp_user_id_key";
                DROP TABLE IF EXISTS "xdsd"."user_totp_recovery_codes";
                DROP TABLE IF EXISTS "xdsd"."user_totp";
                "#,
            )
            .await?;
        Ok(())
    }
}
