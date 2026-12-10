//! 首页工作台：按调用者权限过滤的跨空间运维摘要。

use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::collections::HashMap;

use super::auth::Actor;
use super::{Ctx, error_response};
use xdsd_core::dto::{
    DashboardDeletionJobView, DashboardExpiringTokenView, DashboardPushFailureView,
    DashboardServiceHealthSummary, DashboardServiceHealthView, DashboardSummaryResponse,
    DashboardWebhookFailureView,
};
use xdsd_store::{deletion, namespace, proxy_token, push_result, rbac, service, webhook};

const PUSH_FAILURE_LIMIT: u64 = 20;
const SERVICE_HEALTH_ANOMALY_LIMIT: usize = 10;

/// `GET /api/v1/dashboard`：只返回调用者能读的空间与数据。
///
/// 这条路由在 handler 内做空间级授权（响应聚合了多个独立空间），因此不登记
/// 在路由权限表里；它是 [`authorize`](super::authorize) 文档里说明的唯一业务例外。
pub async fn summary(State(ctx): State<Ctx>, Extension(actor): Extension<Actor>) -> Response {
    let (
        viewer,
        system_admin,
        global_instance_read,
        global_webhook_read,
        global_token_read,
        namespace_permissions,
    ) = if let Some(user_id) = actor.user_id.as_deref() {
        let system_roles = match rbac::system_role_keys(ctx.db(), user_id).await {
            Ok(roles) => roles,
            Err(err) => return internal(err, "查系统级角色"),
        };
        let effective = match rbac::effective(ctx.db(), user_id).await {
            Ok(effective) => effective,
            Err(err) => return internal(err, "计算有效权限"),
        };
        let system_admin = system_roles.iter().any(|role| role == "admin");
        (
            user_id.to_owned(),
            system_admin,
            system_admin || can_read_instances(&effective.system),
            system_admin || can_read_webhook_hooks(&effective.system),
            can_read_tokens(&effective.system),
            effective.namespaces,
        )
    } else {
        // CLI 通道凭据按系统级管理员处理：系统级读取权限一视同仁
        (String::new(), true, true, true, true, HashMap::new())
    };

    let visible = match namespace::list_visible(ctx.db(), &viewer, system_admin).await {
        Ok(items) => items,
        Err(err) => return internal(err, "列出可见空间"),
    };
    let token_namespace_ids: Vec<_> = visible
        .iter()
        .filter(|item| {
            item.status.as_str() != "deleting"
                && (system_admin
                    || global_token_read
                    || namespace_permissions
                        .get(&item.id)
                        .is_some_and(|permissions| can_read_tokens(permissions)))
        })
        .map(|item| item.id.clone())
        .collect();
    let authorized: Vec<_> = visible
        .into_iter()
        .filter(|item| {
            system_admin
                || global_instance_read
                || namespace_permissions
                    .get(&item.id)
                    .is_some_and(|permissions| can_read_instances(permissions))
        })
        .collect();
    let readable: Vec<_> = authorized
        .iter()
        .filter(|item| item.status.as_str() != "deleting")
        .collect();

    let namespace_names: HashMap<_, _> = readable
        .iter()
        .map(|item| (item.id.clone(), item.name.clone()))
        .collect();
    let namespace_ids: Vec<_> = namespace_names.keys().cloned().collect();
    let authorized_namespace_ids: Vec<_> = authorized.iter().map(|item| item.id.clone()).collect();

    let services = match service::list_for_namespaces(ctx.db(), &namespace_ids).await {
        Ok(services) => services,
        Err(err) => return internal(err, "读取可见空间服务"),
    };
    let mut snapshots = HashMap::new();
    let online_instances = match ctx.instance_registry() {
        Some(registry) => {
            let mut total = 0_u64;
            let mut available = true;
            for item in &readable {
                match registry.lock().await.snapshot(&item.id).await {
                    Ok(snapshot) => {
                        total += snapshot.instance_count() as u64;
                        snapshots.insert(item.id.clone(), snapshot);
                    }
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            namespace = %item.id,
                            "读取首页实例汇总失败"
                        );
                        available = false;
                    }
                }
            }
            available.then_some(total)
        }
        None => None,
    };
    let health_keys: Vec<_> = services
        .iter()
        .flat_map(|service| {
            snapshots
                .get(&service.namespace_id)
                .and_then(|snapshot| snapshot.services.get(&service.name))
                .into_iter()
                .flatten()
                .filter(|instance| {
                    instance
                        .health_check_url
                        .as_deref()
                        .is_some_and(|url| !url.trim().is_empty())
                })
                .map(|instance| xdsd_store::redis::health::HealthKey {
                    namespace_id: &service.namespace_id,
                    service: &service.name,
                    runtime_id: &instance.runtime_id,
                })
        })
        .collect();
    let health_results = match ctx.instance_registry() {
        Some(registry) => {
            let mut registry = registry.lock().await;
            match xdsd_store::redis::health::read_many_scoped(registry.connection(), &health_keys)
                .await
            {
                Ok(results) => Some(results),
                Err(err) => {
                    tracing::warn!(error = %err, "读取首页服务健康探测结果失败");
                    None
                }
            }
        }
        None => None,
    };
    let expiring_tokens = match proxy_token::expiring(ctx.db(), &token_namespace_ids, 10).await {
        Ok(items) => items
            .into_iter()
            .map(|token| DashboardExpiringTokenView {
                token_id: token.id,
                namespace_id: token.namespace_id,
                namespace_name: token.namespace_name,
                name: token.name,
                expires_at: token.expires_at,
            })
            .collect(),
        Err(err) => return internal(err, "读取即将过期的数据面令牌"),
    };
    let mut service_health = DashboardServiceHealthSummary {
        total: services.len() as u64,
        up: 0,
        degraded: 0,
        down: 0,
        unknown: 0,
        anomalies: Vec::new(),
    };
    for service in &services {
        let namespace_name = namespace_names
            .get(&service.namespace_id)
            .cloned()
            .unwrap_or_default();
        let (state, healthy_instances, total_instances) = match snapshots.get(&service.namespace_id)
        {
            None => (xdsd_core::availability::State::Unknown, 0, 0),
            Some(snapshot) => {
                let instances = snapshot
                    .services
                    .get(&service.name)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                current_service_health(
                    &service.namespace_id,
                    &service.name,
                    instances,
                    health_results.as_ref(),
                )
            }
        };
        match state {
            xdsd_core::availability::State::Up => service_health.up += 1,
            xdsd_core::availability::State::Degraded => service_health.degraded += 1,
            xdsd_core::availability::State::Down => service_health.down += 1,
            xdsd_core::availability::State::Unknown => service_health.unknown += 1,
        }
        if matches!(
            state,
            xdsd_core::availability::State::Down | xdsd_core::availability::State::Degraded
        ) {
            service_health.anomalies.push(DashboardServiceHealthView {
                namespace_id: service.namespace_id.clone(),
                namespace_name,
                service_id: service.id.clone(),
                service_name: service.name.clone(),
                state: state.as_str().to_owned(),
                healthy_instances: healthy_instances as u64,
                total_instances: total_instances as u64,
            });
        }
    }
    service_health.anomalies.sort_by(|left, right| {
        (left.state != "down")
            .cmp(&(right.state != "down"))
            .then_with(|| left.namespace_name.cmp(&right.namespace_name))
            .then_with(|| left.service_name.cmp(&right.service_name))
    });
    service_health
        .anomalies
        .truncate(SERVICE_HEALTH_ANOMALY_LIMIT);

    let push_failures =
        match push_result::recent_nacks(ctx.db(), &namespace_ids, PUSH_FAILURE_LIMIT).await {
            Ok(results) => results
                .into_iter()
                .filter_map(|item| {
                    namespace_names
                        .get(&item.namespace_id)
                        .map(|name| DashboardPushFailureView {
                            namespace_id: item.namespace_id,
                            namespace_name: name.clone(),
                            version: item.version,
                            nack_count: item.nack_count,
                            updated_at: item.updated_at,
                        })
                })
                .collect(),
            Err(err) => return internal(err, "读取近期推送失败"),
        };

    let webhook_failures = if global_webhook_read {
        match webhook::recent_failures(ctx.db(), 10).await {
            Ok(items) => items
                .into_iter()
                .map(|item| DashboardWebhookFailureView {
                    delivery_id: item.delivery_id,
                    webhook_id: item.webhook_id,
                    webhook_name: item.webhook_name,
                    event: item.event,
                    attempts: item.attempts,
                    http_code: item.http_code,
                    created_at: item.created_at,
                })
                .collect(),
            Err(err) => return internal(err, "读取近期 Webhook 失败"),
        }
    } else {
        Vec::new()
    };

    let deletion_jobs = match deletion::recent_active_or_degraded(
        ctx.db(),
        &authorized_namespace_ids,
        system_admin,
        10,
    )
    .await
    {
        Ok(items) => items
            .into_iter()
            .map(|job| DashboardDeletionJobView {
                job_id: job.id,
                namespace_id: job.namespace_id,
                namespace_name: job.namespace_name,
                phase: job.phase.as_str().to_owned(),
                started_at: job.started_at,
                updated_at: job.updated_at,
            })
            .collect(),
        Err(err) => return internal(err, "读取近期空间删除作业"),
    };

    axum::Json(DashboardSummaryResponse {
        online_instances,
        service_health,
        expiring_tokens,
        push_failures,
        webhook_failures,
        deletion_jobs,
    })
    .into_response()
}

fn current_service_health(
    namespace_id: &str,
    service_name: &str,
    instances: &[xdsd_core::snapshot::InstanceView],
    health_results: Option<&HashMap<(String, String, String), bool>>,
) -> (xdsd_core::availability::State, usize, usize) {
    let total = instances.len();
    if total == 0 {
        return (xdsd_core::availability::State::Down, 0, 0);
    }

    let mut healthy = 0;
    let mut unknown = 0;
    for instance in instances {
        let probed = instance
            .health_check_url
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty());
        match (probed, health_results) {
            (false, _) => healthy += 1,
            (true, Some(results)) => {
                match results.get(&(
                    namespace_id.to_owned(),
                    service_name.to_owned(),
                    instance.runtime_id.clone(),
                )) {
                    Some(true) => healthy += 1,
                    Some(false) => {}
                    None => unknown += 1,
                }
            }
            (true, None) => unknown += 1,
        }
    }
    let state = if unknown == total {
        xdsd_core::availability::State::Unknown
    } else {
        xdsd_core::availability::instances(healthy, total)
    };
    (state, healthy, total)
}

fn can_read_instances(permissions: &[String]) -> bool {
    permissions
        .iter()
        .any(|permission| permission == "instance:read" || permission == "*:*")
}

fn can_read_webhook_hooks(permissions: &[String]) -> bool {
    permissions
        .iter()
        .any(|permission| permission == "webhook_hook:read" || permission == "*:*")
}

fn can_read_tokens(permissions: &[String]) -> bool {
    permissions
        .iter()
        .any(|permission| permission == "token:read" || permission == "*:*")
}

fn internal(error: impl std::fmt::Display, operation: &str) -> Response {
    tracing::error!(%error, operation, "读取首页汇总失败");
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "读取首页汇总失败",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use xdsd_core::snapshot::InstanceView;

    fn instance(runtime_id: &str, probed: bool) -> InstanceView {
        InstanceView {
            instance_key: runtime_id.to_owned(),
            runtime_id: runtime_id.to_owned(),
            endpoint: "127.0.0.1:8080".into(),
            host: "127.0.0.1".into(),
            port: 8080,
            health_check_url: probed.then(|| "http://127.0.0.1/healthz".into()),
            weight: 1,
            tags: Vec::new(),
        }
    }

    #[test]
    fn service_without_live_instances_is_down() {
        assert_eq!(
            current_service_health("ns", "svc", &[], Some(&HashMap::new())),
            (xdsd_core::availability::State::Down, 0, 0)
        );
    }

    #[test]
    fn service_with_only_unknown_probes_is_unknown() {
        let instances = [instance("one", true)];
        assert_eq!(
            current_service_health("ns", "svc", &instances, Some(&HashMap::new())).0,
            xdsd_core::availability::State::Unknown
        );
    }

    #[test]
    fn probe_failures_distinguish_degraded_and_down() {
        let instances = [instance("one", true), instance("two", true)];
        let partial = HashMap::from([
            (("ns".into(), "svc".into(), "one".into()), true),
            (("ns".into(), "svc".into(), "two".into()), false),
        ]);
        assert_eq!(
            current_service_health("ns", "svc", &instances, Some(&partial)).0,
            xdsd_core::availability::State::Degraded
        );

        let failed = HashMap::from([
            (("ns".into(), "svc".into(), "one".into()), false),
            (("ns".into(), "svc".into(), "two".into()), false),
        ]);
        assert_eq!(
            current_service_health("ns", "svc", &instances, Some(&failed)).0,
            xdsd_core::availability::State::Down
        );
    }
}
