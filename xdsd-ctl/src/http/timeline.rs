//! 空间级故障与变更时间线。

use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::Ctx;
use super::error_response;
use xdsd_core::dto::{TimelineEventView, TimelineResponse};
use xdsd_store::timeline::{Cursor, Filter};

const LIMIT_DEFAULT: u32 = 50;
const LIMIT_MAX: u32 = 100;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineQuery {
    from: String,
    to: String,
    limit: Option<u32>,
    cursor: Option<String>,
}

/// `GET /api/v1/namespaces/{ns}/timeline`
pub async fn list(
    State(ctx): State<Ctx>,
    Path(ns): Path<String>,
    Query(query): Query<TimelineQuery>,
    request: Request,
) -> Response {
    let limit = query.limit.unwrap_or(LIMIT_DEFAULT);
    if limit == 0 || limit > LIMIT_MAX {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_limit",
            format!("limit 取值范围 1..={LIMIT_MAX}"),
        );
    }

    if let Err(range_error) = xdsd_store::audit::check_range(ctx.db(), &query.from, &query.to).await
    {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_range",
            match range_error {
                xdsd_store::audit::RangeError::Malformed => "时间格式无效".to_string(),
                xdsd_store::audit::RangeError::Empty => "时间范围必须从早到晚".to_string(),
                xdsd_store::audit::RangeError::TooWide => "时间范围不能超过 30 天".to_string(),
            },
        );
    }

    let cursor = match query.cursor.as_deref() {
        Some(raw) => match parse_cursor(raw, &query.from, &query.to) {
            Some(cursor) => Some(cursor),
            None => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_cursor",
                    "时间线游标无效或不属于当前时间范围",
                );
            }
        },
        None => None,
    };

    let Some(actor) = request.extensions().get::<super::auth::Actor>() else {
        return error_response(StatusCode::UNAUTHORIZED, "unauthorized", "未认证");
    };
    let include_audit = match can_read_system_object(&ctx, actor, "audit").await {
        Ok(allowed) => allowed,
        Err(err) => {
            tracing::error!(error = %err, "检查时间线审计权限失败");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "读取时间线权限失败",
            );
        }
    };
    let include_webhook = match can_read_system_object(&ctx, actor, "webhook_hook").await {
        Ok(allowed) => allowed,
        Err(err) => {
            tracing::error!(error = %err, "检查时间线 Webhook 权限失败");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "读取时间线权限失败",
            );
        }
    };

    let page = match xdsd_store::timeline::list(
        ctx.db(),
        &Filter {
            namespace_id: ns.clone(),
            from: query.from,
            to: query.to,
            limit,
            cursor,
            include_audit,
            include_webhook,
        },
    )
    .await
    {
        Ok(page) => page,
        Err(err) => {
            tracing::error!(error = %err, namespace = %ns, "查询空间时间线失败");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                "查询空间时间线失败",
            );
        }
    };

    let next_cursor = page.events.last().filter(|_| page.has_more).map(|event| {
        format!(
            "{}~{}~{}",
            event.occurred_at, event.source_rank, event.source_id
        )
    });
    let events = page
        .events
        .into_iter()
        .map(|event| TimelineEventView {
            id: event.id,
            source: event.source,
            event_type: event.event_type,
            occurred_at: event.occurred_at,
            time_precision: event.time_precision,
            actor: event.actor,
            service_id: event.service_id,
            service_name: event.service_name,
            resource_type: event.resource_type,
            resource_key: event.resource_key,
            version: event.version,
            status: event.status,
            details: event.details,
        })
        .collect();

    axum::Json(TimelineResponse {
        events,
        has_more: page.has_more,
        next_cursor,
    })
    .into_response()
}

async fn can_read_system_object(
    ctx: &Ctx,
    actor: &super::auth::Actor,
    object: &str,
) -> Result<bool, xdsd_store::rbac::Error> {
    let roles = match actor.user_id.as_deref() {
        Some(user_id) => xdsd_store::rbac::system_role_keys(ctx.db(), user_id).await?,
        None if actor.kind == xdsd_store::auth::CLI_TOKEN_KIND => vec!["admin".to_string()],
        None => Vec::new(),
    };
    Ok(ctx
        .authorizer()
        .allows_any(&roles, xdsd_store::rbac::SYSTEM_DOMAIN, object, "read"))
}

fn parse_cursor(raw: &str, from: &str, to: &str) -> Option<Cursor> {
    let mut parts = raw.split('~');
    let occurred_at = parts.next()?;
    let source_rank: i16 = parts.next()?.parse().ok()?;
    let source_id = parts.next()?;
    if parts.next().is_some() || !(1..=5).contains(&source_rank) || !valid_source_id(source_id) {
        return None;
    }

    let occurred_at = chrono::DateTime::parse_from_rfc3339(occurred_at).ok()?;
    let from = chrono::DateTime::parse_from_rfc3339(from).ok()?;
    let to = chrono::DateTime::parse_from_rfc3339(to).ok()?;
    if occurred_at < from || occurred_at > to {
        return None;
    }

    Some(Cursor {
        occurred_at: occurred_at.to_rfc3339(),
        source_rank,
        source_id: source_id.to_string(),
    })
}

fn valid_source_id(value: &str) -> bool {
    let (id, suffix) = value
        .split_once(':')
        .map_or((value, None), |(id, suffix)| (id, Some(suffix)));
    let valid_uuid = id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        });
    valid_uuid
        && suffix.is_none_or(|day| {
            day.len() == 10
                && day.bytes().enumerate().all(|(index, byte)| {
                    if matches!(index, 4 | 7) {
                        byte == b'-'
                    } else {
                        byte.is_ascii_digit()
                    }
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_requires_valid_tuple_and_range() {
        let from = "2026-01-01T00:00:00Z";
        let to = "2026-01-02T00:00:00Z";
        let id = "0198c0de-0000-7000-8000-000000000001";

        assert!(parse_cursor(&format!("2026-01-01T12:00:00Z~4~{id}"), from, to).is_some());
        assert!(
            parse_cursor(&format!("2026-01-01T12:00:00Z~1~{id}:2026-01-01"), from, to).is_some()
        );
        assert!(
            parse_cursor(
                "2026-01-03T00:00:00Z~4~0198c0de-0000-7000-8000-000000000001",
                from,
                to
            )
            .is_none()
        );
        assert!(parse_cursor(&format!("2026-01-01T12:00:00Z~9~{id}"), from, to).is_none());
        assert!(parse_cursor("2026-01-01T12:00:00Z~4~not-a-uuid", from, to).is_none());
    }
}
