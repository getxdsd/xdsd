//! 实例列表（`GET /api/v1/namespaces/{ns}/instances`）。
//!
//! 数据来自 Redis 注册快照：它回答的是「此刻谁还活着」——过期由 TTL 判定，不维护
//! 「上次心跳」这种会过时的冗余字段。所以响应里**没有注册时间与心跳时间**，
//! 与「谁能连上来」这个事实保持一致。
//!
//! 快照是 `BTreeMap<服务名, 实例>`，这里摊平成一维并按服务名 + 实例 id 排序，
//! 前端拿到的顺序与 ADS 下发的顺序一致。

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::Ctx;
use super::error_response;
use xdsd_core::dto::{InstanceListResponse, InstancePushView, InstanceSummary};

/// `GET /api/v1/namespaces/{ns}/instances`：该空间当前存活的实例。
pub async fn list(State(ctx): State<Ctx>, Path(ns): Path<String>) -> Response {
    let Some(registry) = ctx.instance_registry() else {
        // 没有 Redis 连接 = 这个部署形态本来就不提供注册表查询，不是「空列表」
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "registry_unavailable",
            "注册表未连接，实例列表暂不可用",
        );
    };

    let snapshot = {
        let mut guard = registry.lock().await;
        match guard.snapshot(&ns).await {
            Ok(snapshot) => snapshot,
            Err(err) => {
                tracing::error!(error = %err, namespace = %ns, "读取注册快照失败");
                // **503 而不是 500**：Redis 不可用是「依赖暂时拿不到」，不是本服务代码出错。
                // 语义差别很实际——500 会被当成 bug 去翻代码，503 告诉运维「等依赖恢复」，
                // 也绝不会被误读成「这个空间一个实例都没有」。
                return error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "registry_error",
                    "注册表读取失败，实例列表暂不可用",
                );
            }
        }
    };

    // 存储侧档案：快照只回答「现在长什么样」，注册/心跳/重启次数在下表里
    let services = match xdsd_store::service::list(ctx.db(), &ns).await {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!(error = %err, "读服务列表失败，实例只带运行时字段");
            Vec::new()
        }
    };
    let mut lifecycle: std::collections::HashMap<String, xdsd_store::instance::Lifecycle> =
        std::collections::HashMap::new();
    for service in &services {
        match xdsd_store::instance::list_lifecycle(ctx.db(), &service.id).await {
            Ok(rows) => {
                for row in rows {
                    lifecycle.insert(row.instance_key.clone(), row);
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, service = %service.name, "读实例档案失败");
            }
        }
    }

    let metrics = ctx.metrics();
    let mut instances = Vec::with_capacity(snapshot.instance_count());
    for (service, list) in &snapshot.services {
        for item in list {
            // 最近一次回执只在内存里（协议带 node.id，`push_results` 是按版本聚合的）
            let last_push =
                metrics
                    .client_push(&ns, &item.instance_key)
                    .map(|stat| InstancePushView {
                        version: stat.version,
                        acked: stat.acked,
                        at_secs: stat.at.elapsed().as_secs(),
                    });
            let record = lifecycle.get(&item.instance_key);
            instances.push(InstanceSummary {
                instance_id: item.runtime_id.clone(),
                instance_key: item.instance_key.clone(),
                client_addr: record
                    .map(|row| row.client_addr.clone())
                    .unwrap_or_default(),
                status: record
                    .map(|row| row.status.clone())
                    .unwrap_or_else(|| "active".into()),
                offline_reason: record.and_then(|row| row.offline_reason.clone()),
                restart_count: record.map(|row| row.restart_count).unwrap_or(0),
                registered_at: record
                    .map(|row| row.registered_at.clone())
                    .unwrap_or_default(),
                last_seen_at: record
                    .map(|row| row.last_seen_at.clone())
                    .unwrap_or_default(),
                offline_at: record.and_then(|row| row.offline_at.clone()),
                service: service.clone(),
                endpoint: item.endpoint.clone(),
                host: item.host.clone(),
                port: item.port,
                weight: item.weight,
                tags: item.tags.clone(),
                health_check_url: item.health_check_url.clone(),
                last_push,
            });
        }
    }

    Json(InstanceListResponse { instances }).into_response()
}
