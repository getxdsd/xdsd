//! 主动探测结果：每个实例一个短命键。
//!
//! 键的 TTL 是三个探测周期，所以**探测停了就等于结论没了**——不需要任何清理逻辑，
//! 也不会出现「探测器已经死了，界面还在显示 100% 健康」这种事。
//!
//! 值只有两种，没有第三种：键不存在就是「不知道」。把 `unknown` 也写成值会让
//! 「没探过」和「探过但说不清」混在一起，而这两件事的处理方式完全不同。

use std::collections::HashMap;

use redis::AsyncCommands;
use redis::aio::ConnectionManager;

use crate::redis::keys;

/// 结果在 Redis 里的存活时间。探测器周期 10 秒，取 3 倍留两次容错。
pub const TTL_SECS: u64 = 30;

/// 一条待写的结果。
pub struct Sample<'a> {
    pub namespace_id: &'a str,
    pub service: &'a str,
    pub runtime_id: &'a str,
    pub healthy: bool,
}

/// 跨空间、跨服务定位一条健康探测结果的键。
#[derive(Debug, Clone, Copy)]
pub struct HealthKey<'a> {
    pub namespace_id: &'a str,
    pub service: &'a str,
    pub runtime_id: &'a str,
}

/// 批量写结果。一轮探测几百上千条，逐条 SET 就是几百次往返，用管道合成一次。
pub async fn record_many(
    conn: &mut ConnectionManager,
    samples: &[Sample<'_>],
) -> redis::RedisResult<()> {
    if samples.is_empty() {
        return Ok(());
    }
    let mut pipe = redis::pipe();
    for sample in samples {
        pipe.cmd("SET")
            .arg(keys::health(
                sample.namespace_id,
                sample.service,
                sample.runtime_id,
            ))
            .arg(if sample.healthy { "1" } else { "0" })
            .arg("EX")
            .arg(TTL_SECS);
    }
    pipe.query_async::<()>(conn).await
}

/// 写一条结果（单测与少量场景用）。
pub async fn record(
    conn: &mut ConnectionManager,
    namespace_id: &str,
    service: &str,
    runtime_id: &str,
    healthy: bool,
) -> redis::RedisResult<()> {
    let key = keys::health(namespace_id, service, runtime_id);
    conn.set_ex::<_, _, ()>(key, if healthy { "1" } else { "0" }, TTL_SECS)
        .await
}

/// 读一批结果。**只返回真的探到过的**：键不存在或已过期的实例不在结果里，
/// 调用方据此区分「健康」「不健康」「不知道」。
pub async fn read_many(
    conn: &mut ConnectionManager,
    namespace_id: &str,
    service: &str,
    runtime_ids: &[String],
) -> redis::RedisResult<HashMap<String, bool>> {
    if runtime_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut pipe = redis::pipe();
    for id in runtime_ids {
        pipe.cmd("GET").arg(keys::health(namespace_id, service, id));
    }
    let values: Vec<Option<String>> = pipe.query_async(conn).await?;

    Ok(runtime_ids
        .iter()
        .zip(values)
        .filter_map(|(id, value)| value.map(|raw| (id.clone(), raw == "1")))
        .collect())
}

/// 一次 Redis 往返读取多个服务的探测结果。
pub async fn read_many_scoped(
    conn: &mut ConnectionManager,
    health_keys: &[HealthKey<'_>],
) -> redis::RedisResult<HashMap<(String, String, String), bool>> {
    if health_keys.is_empty() {
        return Ok(HashMap::new());
    }
    let mut pipe = redis::pipe();
    for key in health_keys {
        pipe.cmd("GET")
            .arg(keys::health(key.namespace_id, key.service, key.runtime_id));
    }
    let values: Vec<Option<String>> = pipe.query_async(conn).await?;

    Ok(health_keys
        .iter()
        .zip(values)
        .filter_map(|(key, value)| {
            value.map(|raw| {
                (
                    (
                        key.namespace_id.to_owned(),
                        key.service.to_owned(),
                        key.runtime_id.to_owned(),
                    ),
                    raw == "1",
                )
            })
        })
        .collect())
}
