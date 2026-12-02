//! 审计查询（`GET /api/v1/audits`）。
//!
//! 审计是**系统级只读流水**：每个人都看同一份，空间只是「这条记录影响了哪个空间」的
//! 筛选条件，不是访问边界。所以这里没有按空间授权的分支，只有 `audit:read` 一道门。
//!
//! 分页用复合游标 `(created_at, id)`：只比时间的话，同一微秒的两条会在翻页时被跳过。

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::Ctx;
use super::error_response;
use xdsd_core::dto::{AuditListResponse, AuditView};
use xdsd_store::audit;

/// 一页最多多少条：够看一屏，也不至于把响应撑大。
const DEFAULT_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 50;

/// 查询参数。全部可选，全空 = 最近 50 条。
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditQuery {
    /// 只看与这个空间相关的记录
    namespace_id: Option<String>,
    actor: Option<String>,
    action: Option<String>,
    resource_type: Option<String>,
    /// 动作前缀，逗号分隔（`config,combined`）：界面上的「类别」筛选
    action_prefix: Option<String>,
    /// 模糊搜索：操作人 / 动作 / 对象类型 / 对象标识
    q: Option<String>,
    /// 窗口起点（UTC RFC3339，含）：**必填**
    from: Option<String>,
    /// 窗口终点（UTC RFC3339，含）：**必填**
    to: Option<String>,
    /// 上一页最后一条的 `createdAt`；必须与 `beforeId` 一起传
    before: Option<String>,
    before_id: Option<String>,
    limit: Option<u32>,
}

impl AuditQuery {
    fn into_filter(self) -> Result<audit::Filter, String> {
        // 游标两半必须成对：只给一半会让 SQL 里的比较退化，静默变成「从头开始」
        if self.before.is_some() != self.before_id.is_some() {
            return Err("游标不完整：before 与 beforeId 必须一起传".to_string());
        }
        // 窗口必须显式给出：不给就退化成「从最早扫到现在」，这正是要杜绝的那件事
        if self.from.is_none() || self.to.is_none() {
            return Err("必须指定时间窗口（from 与 to）".to_string());
        }
        let limit = self.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
        Ok(audit::Filter {
            namespace_id: self.namespace_id.filter(|value| !value.trim().is_empty()),
            actor: self.actor.filter(|value| !value.trim().is_empty()),
            action: self.action.filter(|value| !value.trim().is_empty()),
            resource_type: self.resource_type.filter(|value| !value.trim().is_empty()),
            action_prefixes: self
                .action_prefix
                .as_deref()
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|prefix| !prefix.is_empty())
                .map(str::to_string)
                .collect(),
            query: self
                .q
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
            from: self
                .from
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
            to: self
                .to
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
            before: self.before,
            before_id: self.before_id,
            limit,
        })
    }
}

/// `GET /api/v1/audits`：审计流水，新记录在前。
pub async fn list(State(ctx): State<Ctx>, Query(query): Query<AuditQuery>) -> Response {
    let filter = match query.into_filter() {
        Ok(filter) => filter,
        Err(message) => {
            return error_response(StatusCode::BAD_REQUEST, "invalid_cursor", message.as_str());
        }
    };
    if let Err(message) = check_range(ctx.db(), &filter).await {
        return error_response(StatusCode::BAD_REQUEST, "invalid_range", message);
    }
    match audit::list(ctx.db(), &filter).await {
        Ok((records, has_more)) => Json(AuditListResponse {
            audits: records.into_iter().map(view).collect(),
            has_more,
        })
        .into_response(),
        Err(err) => {
            tracing::error!(error = %err, "查询审计失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                "查询审计失败",
            )
        }
    }
}

/// 导出上限：一次最多这么多行。
///
/// 审计表是月分区、永久保留，全量导出早晚会撞上内存。设硬上限并在文件末尾写明
/// 「已截断」，比让一次导出把进程打爆强。
const EXPORT_CAP: usize = 20_000;

/// `GET /api/v1/audits/export`：按当前筛选条件导出 CSV。
///
/// 翻页复用同一条游标查询（每页 500），与页面看到的是同一套过滤条件——
/// 导出内容与界面不一致是这种事最容易被投诉的点。
pub async fn export(State(ctx): State<Ctx>, Query(query): Query<AuditQuery>) -> Response {
    let mut filter = match query.into_filter() {
        Ok(filter) => filter,
        Err(message) => {
            return error_response(StatusCode::BAD_REQUEST, "invalid_filter", message.as_str());
        }
    };
    if let Err(message) = check_range(ctx.db(), &filter).await {
        return error_response(StatusCode::BAD_REQUEST, "invalid_range", message);
    }
    // 导出从头开始，不受页面游标影响
    filter.before = None;
    filter.before_id = None;
    filter.limit = 500;

    let mut rows: Vec<audit::Record> = Vec::new();
    let mut truncated = false;
    loop {
        if let Err(message) = check_range(ctx.db(), &filter).await {
            return error_response(StatusCode::BAD_REQUEST, "invalid_range", message);
        }
        match audit::list(ctx.db(), &filter).await {
            Ok((page, has_more)) => {
                let Some(last) = page.last() else {
                    break;
                };
                filter.before = Some(last.created_at.clone());
                filter.before_id = Some(last.id.clone());
                rows.extend(page);
                if rows.len() >= EXPORT_CAP {
                    rows.truncate(EXPORT_CAP);
                    truncated = true;
                    break;
                }
                if !has_more {
                    break;
                }
            }
            Err(err) => {
                tracing::error!(error = %err, "导出审计失败");
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "store_error",
                    "导出审计失败",
                );
            }
        }
    }

    let mut out =
        String::from("时间,操作人,来源 IP,动作,对象类型,对象标识,结果,空间,版本,旧值,新值\n");
    for row in &rows {
        let fields = [
            row.created_at.as_str(),
            row.actor.as_str(),
            row.client_ip.as_deref().unwrap_or(""),
            row.action.as_str(),
            row.resource_type.as_str(),
            row.resource_key.as_str(),
            row.result.as_str(),
            row.namespace_id.as_deref().unwrap_or(""),
            &row.xds_version.map(|v| v.to_string()).unwrap_or_default(),
            row.old_value.as_deref().unwrap_or(""),
            row.new_value.as_deref().unwrap_or(""),
        ];
        out.push_str(
            &fields
                .iter()
                .map(|field| csv_field(field))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push('\n');
    }
    if truncated {
        out.push_str(&format!(
            "\n# 已截断：只导出最近 {EXPORT_CAP} 条，请用筛选条件缩小范围后再导出\n"
        ));
    }
    // BOM：Excel 打开 UTF-8 CSV 不加这个会显示乱码，而这份文件多半就是拿去给 Excel 看的
    // BOM 必须是一个字面字符：`format!` 里写 `\u{{feff}}` 会被当成占位符的转义
    let mut body = String::from('\u{feff}');
    body.push_str(&out);
    let filename = format!("xdsd-audits-{}.csv", xdsd_store::now_us() / 1_000_000);
    (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
            // 导出是敏感数据，别让中间层缓存
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        body,
    )
        .into_response()
}

/// CSV 单元格转义。
///
/// 除了引号/逗号/换行，还要挡住「公式注入」：以 `= + - @` 开头的单元格在 Excel 里会被
/// 当公式执行，而对象标识里放一个 `=cmd|...` 是可控的。前面加个单引号让它老实当文本。
fn csv_field(raw: &str) -> String {
    let guarded = if raw.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{raw}")
    } else {
        raw.to_string()
    };
    if guarded.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", guarded.replace('"', "\"\""))
    } else {
        guarded
    }
}

/// 校验时间窗口，并把存储层的错误翻成人能看懂的一句话。
async fn check_range(db: &xdsd_store::Db, filter: &audit::Filter) -> Result<(), &'static str> {
    let (Some(from), Some(to)) = (filter.from.as_deref(), filter.to.as_deref()) else {
        return Err("必须指定时间窗口（from 与 to）");
    };
    match audit::check_range(db, from, to).await {
        Ok(()) => Ok(()),
        Err(audit::RangeError::Malformed) => Err("时间格式不合法，需要 RFC3339"),
        Err(audit::RangeError::Empty) => Err("结束时间必须晚于起始时间"),
        Err(audit::RangeError::TooWide) => Err("时间跨度最多 30 天，请缩小范围"),
    }
}

fn view(record: audit::Record) -> AuditView {
    AuditView {
        id: record.id,
        namespace_id: record.namespace_id,
        actor: record.actor,
        client_ip: record.client_ip,
        action: record.action,
        resource_type: record.resource_type,
        resource_key: record.resource_key,
        result: record.result,
        xds_version: record.xds_version,
        created_at: record.created_at,
    }
}
