use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        db.execute_unprepared("CREATE SCHEMA IF NOT EXISTS \"xdsd\" AUTHORIZATION session_user;")
            .await?;

        db.execute_unprepared("COMMENT ON SCHEMA \"xdsd\" IS '通用 xDS（SotW ADS）控制面';")
            .await?;

        // citext 统一装在 public，应用连接不需要额外配置 search_path
        db.execute_unprepared("CREATE EXTENSION IF NOT EXISTS \"citext\" WITH SCHEMA public;")
            .await?;

        // 主密钥用 gen_random_bytes 生成；扩展统一装在 public
        db.execute_unprepared("CREATE EXTENSION IF NOT EXISTS \"pgcrypto\" WITH SCHEMA public;")
            .await?;

        // 触发器只给「多处写入、容易漏」的表兜底：实例注册有好几个 RPC 入口，
        // 可用性记账在刷新循环和日切里各写一次——这些地方靠人记得写 now() 迟早会漏。
        // 其余表（settings / configs / secrets 等）写入路径少，SQL 里显式给 now()，
        // 不依赖隐式行为。加一张表进来之前，先想清楚它属于哪一类。
        db.execute_unprepared(
            r#"CREATE OR REPLACE FUNCTION "xdsd"."set_updated_at"() RETURNS trigger
               LANGUAGE plpgsql AS $$
               BEGIN
                   NEW."updated_at" = now();
                   RETURN NEW;
               END;
               $$;"#,
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();

        // citext 扩展、set_updated_at() 与全部枚举类型都挂在 xdsd schema 上，
        // CASCADE 会一并清理；不再单独 DROP EXTENSION，避免误删其它 schema 预装的 citext
        db.execute_unprepared("DROP SCHEMA IF EXISTS \"xdsd\" CASCADE;")
            .await?;

        Ok(())
    }
}
