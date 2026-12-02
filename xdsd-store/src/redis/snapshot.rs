//! 活性快照构建：按空间枚举服务与实例，纯读 Redis，不出现 `SCAN` / `KEYS`。

use std::collections::HashMap;
use std::sync::LazyLock;

use redis::AsyncCommands;
use redis::aio::ConnectionManager;
use xdsd_core::snapshot::{InstanceView, Snapshot};

use crate::redis::keys;

/// 一次管道里最多取多少个实例详情，避免单次响应过大。
const DETAIL_CHUNK: usize = 512;

static EMPTY_INDEX: LazyLock<redis::Script> =
    LazyLock::new(|| redis::Script::new(include_str!("scripts/empty_index.lua")));

/// 构建某个空间的快照。已过期（详情键消失）的实例不会出现在结果里，
/// 并从服务索引里尽力剔除。
pub async fn build(
    conn: &mut ConnectionManager,
    namespace_id: &str,
) -> redis::RedisResult<Snapshot> {
    let mut snapshot = Snapshot::new(namespace_id);

    // 1. 枚举服务（一次 HGETALL，不做键空间扫描）。hash 的 value 是服务 id，
    //    记账器按它归档可用性——快照自包含 id，消费方不必再查库
    let entries: Vec<(String, String)> = conn.hgetall(keys::services(namespace_id)).await?;
    if entries.is_empty() {
        return Ok(snapshot);
    }
    let services: Vec<String> = entries.iter().map(|(name, _)| name.clone()).collect();
    for (name, id) in &entries {
        snapshot.service_ids.insert(name.clone(), id.clone());
    }

    // 2. 一次管道取全部服务的实例索引
    let mut pipe = redis::pipe();
    for service in &services {
        pipe.cmd("SMEMBERS")
            .arg(keys::service_index(namespace_id, service));
    }
    let indexed: Vec<Vec<String>> = pipe.query_async(conn).await?;

    let mut pairs: Vec<(usize, String)> = Vec::new();
    for (service_pos, ids) in indexed.into_iter().enumerate() {
        for id in ids {
            pairs.push((service_pos, id));
        }
    }
    let mut stale: Vec<(String, String)> = Vec::new();

    // 3. 分批取实例详情
    for chunk in pairs.chunks(DETAIL_CHUNK) {
        let mut pipe = redis::pipe();
        for (service_pos, instance_id) in chunk {
            pipe.cmd("HGETALL").arg(keys::instance(
                namespace_id,
                &services[*service_pos],
                instance_id,
            ));
        }
        let details: Vec<HashMap<String, String>> = pipe.query_async(conn).await?;

        for ((service_pos, instance_id), detail) in chunk.iter().zip(details) {
            match parse_instance(instance_id, &detail) {
                Some(view) => snapshot
                    .services
                    .entry(services[*service_pos].clone())
                    .or_default()
                    .push(view),
                // 详情键已过期：索引里的残留，记下来稍后清理
                None => stale.push((services[*service_pos].clone(), instance_id.clone())),
            }
        }
    }

    // 4. 实例按 id 升序，保证快照稳定可比
    for instances in snapshot.services.values_mut() {
        instances.sort_by(|a, b| a.instance_key.cmp(&b.instance_key));
    }

    // 5. 清理过期实例的索引残留（尽力而为，失败不影响快照）
    if !stale.is_empty() {
        let mut pipe = redis::pipe();
        for (service, instance_id) in &stale {
            pipe.cmd("SREM")
                .arg(keys::service_index(namespace_id, service))
                .arg(instance_id)
                .ignore();
        }
        let _: redis::RedisResult<()> = pipe.query_async(conn).await;
    }

    // 6. 一个实例都不剩的服务：索引与空间集合里的服务名一起清掉。
    //    空 set 没有 TTL，不清理就是永久占位；判断「空了」与删除必须原子
    //    （脚本里先 SCARD 再删），否则会误删并发注册刚写进来的成员。
    for service in &services {
        let live = snapshot
            .services
            .get(service)
            .map(|instances| instances.len())
            .unwrap_or_default();
        if live > 0 {
            continue;
        }
        let result: redis::RedisResult<i64> = EMPTY_INDEX
            .key(keys::service_index(namespace_id, service))
            .key(keys::services(namespace_id))
            .arg(service)
            .invoke_async(conn)
            .await;
        if let Err(err) = result {
            tracing::debug!(error = %err, namespace = %namespace_id, service = %service, "清理空服务索引失败");
        }
    }

    Ok(snapshot)
}

/// 避免在循环里反复分配命名空间字符串。
fn parse_instance(instance_key: &str, detail: &HashMap<String, String>) -> Option<InstanceView> {
    let endpoint = detail.get("endpoint")?.clone();
    let host = detail.get("host")?.clone();
    let port = detail.get("port")?.parse::<u16>().ok()?;
    let weight = detail
        .get("weight")
        .and_then(|raw| raw.parse::<u32>().ok())
        .unwrap_or(1);
    let tags = detail
        .get("tags")
        .map(|raw| {
            raw.split(',')
                .filter(|tag| !tag.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let health_check_url = detail
        .get("health_check_url")
        .filter(|v| !v.is_empty())
        .cloned();
    let runtime_id = detail.get("runtime_id").cloned().unwrap_or_default();

    Some(InstanceView {
        instance_key: instance_key.to_string(),
        runtime_id,
        endpoint,
        host,
        port,
        health_check_url,
        weight,
        tags,
    })
}
