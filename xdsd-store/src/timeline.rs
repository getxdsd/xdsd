//! 空间级故障与变更时间线：只读聚合现有业务记录，不另建事件存储。

use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor {
    pub occurred_at: String,
    pub source_rank: i16,
    pub source_id: String,
}

#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub namespace_id: String,
    pub from: String,
    pub to: String,
    pub limit: u32,
    pub cursor: Option<Cursor>,
    pub include_audit: bool,
    pub include_webhook: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub id: String,
    pub source: String,
    pub source_rank: i16,
    pub source_id: String,
    pub event_type: String,
    pub occurred_at: String,
    /// `instant` 表示精确时刻；`day` 表示来源只有按日汇总。
    pub time_precision: String,
    pub actor: Option<String>,
    pub service_id: Option<String>,
    pub service_name: Option<String>,
    pub resource_type: Option<String>,
    pub resource_key: Option<String>,
    pub version: Option<i64>,
    pub status: Option<String>,
    pub details: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub events: Vec<Event>,
    pub has_more: bool,
}

pub async fn list(db: &DatabaseConnection, filter: &Filter) -> Result<Page, DbErr> {
    let cursor = filter.cursor.as_ref();
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        WITH all_events AS (
            SELECT 'audit'::text AS "source", 5::smallint AS "source_rank",
                   a."id"::text AS "source_id", a."action" AS "event_type",
                   a."created_at" AS "occurred_at", 'instant'::text AS "time_precision",
                   a."actor" AS "actor", s."id"::text AS "service_id",
                   s."name" AS "service_name", a."resource_type" AS "resource_type",
                   a."resource_key" AS "resource_key", a."xds_version" AS "version",
                   a."result" AS "status",
                   jsonb_build_object('result', a."result") AS "details"
              FROM "xdsd"."audits" a
              LEFT JOIN "xdsd"."services" s
                ON s."namespace_id" = a."namespace_id"
               AND a."resource_type" = 'service'
               AND s."id"::text = a."resource_key"
             WHERE $4::boolean AND a."namespace_id" = $1::uuid
               AND a."created_at" >= $2::timestamptz
               AND a."created_at" <= $3::timestamptz
            UNION ALL
            SELECT 'instance', 4::smallint, e."id"::text, e."event_type",
                   e."created_at", 'instant', NULL::text,
                   e."service_id"::text, s."name", 'instance',
                   e."instance_key", NULL::bigint, NULL::text, e."detail"
              FROM "xdsd"."instance_events" e
              LEFT JOIN "xdsd"."services" s ON s."id" = e."service_id"
             WHERE e."namespace_id" = $1::uuid
               AND e."created_at" >= $2::timestamptz
               AND e."created_at" <= $3::timestamptz
            UNION ALL
            SELECT 'push', 3::smallint, p."id"::text, 'push.result'::text,
                   p."updated_at", 'instant', NULL::text, NULL::text, NULL::text,
                   NULL::text, NULL::text, p."version",
                   CASE WHEN p."nack_count" > 0 THEN 'nack' ELSE 'ack' END,
                   jsonb_build_object(
                       'ackCount', p."ack_count",
                       'nackCount', p."nack_count",
                       'nackSummary', COALESCE(p."nack_summary", '[]'::jsonb)
                   )
              FROM "xdsd"."push_results" p
             WHERE p."namespace_id" = $1::uuid
               AND p."updated_at" >= $2::timestamptz
               AND p."updated_at" <= $3::timestamptz
            UNION ALL
            SELECT 'webhook', 2::smallint, d."id"::text, d."event",
                   COALESCE(d."result_at", d."delivered_at"), 'instant',
                   NULL::text, NULL::text, NULL::text, 'webhook', h."name"::text,
                   NULL::bigint, d."status",
                   jsonb_build_object(
                       'attempts', GREATEST(d."attempts", 0),
                       'httpCode', d."http_code",
                       'occurrences', GREATEST(d."occurrences", 1)
                   )
              FROM "xdsd"."webhook_deliveries" d
              JOIN "xdsd"."webhooks" h ON h."id" = d."webhook_id"
             WHERE $5::boolean
               AND d."context"->>'namespace_id' = $1
               AND d."status" IN ('delivered', 'failed')
               AND COALESCE(d."result_at", d."delivered_at") IS NOT NULL
               AND COALESCE(d."result_at", d."delivered_at") >= $2::timestamptz
               AND COALESCE(d."result_at", d."delivered_at") <= $3::timestamptz
            UNION ALL
            SELECT 'availability', 1::smallint,
                   d."service_id"::text || ':' || to_char(d."day", 'YYYY-MM-DD'),
                   'availability.daily'::text,
                   d."day"::timestamp AT TIME ZONE 'UTC', 'day',
                   NULL::text, d."service_id"::text, s."name",
                   NULL::text, NULL::text, NULL::bigint,
                   CASE
                       WHEN d."checked_sec" = 0 THEN 'unknown'
                       WHEN d."healthy_sec" = d."checked_sec" THEN 'healthy'
                       WHEN d."healthy_sec" = 0 THEN 'unhealthy'
                       ELSE 'degraded'
                   END,
                   jsonb_build_object(
                       'day', to_char(d."day", 'YYYY-MM-DD'),
                       'checkedSec', d."checked_sec",
                       'healthySec', d."healthy_sec",
                       'peakInstances', d."peak_instances"
                   )
              FROM "xdsd"."service_daily" d
              JOIN "xdsd"."services" s ON s."id" = d."service_id"
             WHERE d."namespace_id" = $1::uuid
               AND d."day" >= ($2::timestamptz AT TIME ZONE 'UTC')::date
               AND d."day" <= ($3::timestamptz AT TIME ZONE 'UTC')::date
               AND d."day"::timestamp AT TIME ZONE 'UTC' >= $2::timestamptz
               AND d."day"::timestamp AT TIME ZONE 'UTC' <= $3::timestamptz
        )
        SELECT "source", "source_rank", "source_id", "event_type",
               to_char("occurred_at" AT TIME ZONE 'UTC',
                       'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "occurred_at",
               "time_precision", "actor", "service_id", "service_name",
               "resource_type", "resource_key", "version", "status",
               "details"::text AS "details"
          FROM all_events
         WHERE $6::timestamptz IS NULL
            OR ("occurred_at", "source_rank", "source_id")
               < ($6::timestamptz, $7::smallint, $8::text)
         ORDER BY "occurred_at" DESC, "source_rank" DESC, "source_id" DESC
         LIMIT $9
        "#,
        [
            filter.namespace_id.clone().into(),
            filter.from.clone().into(),
            filter.to.clone().into(),
            filter.include_audit.into(),
            filter.include_webhook.into(),
            cursor.map(|c| c.occurred_at.clone()).into(),
            cursor.map(|c| c.source_rank).into(),
            cursor.map(|c| c.source_id.clone()).into(),
            (i64::from(filter.limit) + 1).into(),
        ],
    );

    let rows = db.query_all_raw(stmt).await?;
    let has_more = rows.len() > filter.limit as usize;
    let mut events = Vec::with_capacity(rows.len().min(filter.limit as usize));
    for row in rows.into_iter().take(filter.limit as usize) {
        let source: String = row.try_get("", "source")?;
        let source_id: String = row.try_get("", "source_id")?;
        let details: String = row.try_get("", "details")?;
        events.push(Event {
            id: format!("{source}:{source_id}"),
            source,
            source_rank: row.try_get("", "source_rank")?,
            source_id,
            event_type: row.try_get("", "event_type")?,
            occurred_at: row.try_get("", "occurred_at")?,
            time_precision: row.try_get("", "time_precision")?,
            actor: row.try_get("", "actor")?,
            service_id: row.try_get("", "service_id")?,
            service_name: row.try_get("", "service_name")?,
            resource_type: row.try_get("", "resource_type")?,
            resource_key: row.try_get("", "resource_key")?,
            version: row.try_get("", "version")?,
            status: row.try_get("", "status")?,
            details: serde_json::from_str(&details).unwrap_or_else(|err| {
                tracing::warn!(error = %err, "时间线事件详情不是合法 JSON");
                serde_json::Value::Object(Default::default())
            }),
        });
    }

    Ok(Page { events, has_more })
}
