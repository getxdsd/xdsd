//! Redis：注册活性层与变更事件。键由 `keys` 统一构造，脚本放在 `scripts`。
//!
//! 事件流各管一件事、互不复用：`events` 是注册变更（驱动快照重建），
//! `config_events` 是配置变更（驱动配置订阅推送），`webhook_queue` 是
//! PostgreSQL outbox 的跨进程唤醒信号。

pub mod config_events;
pub mod events;
pub mod health;
pub mod holder;
pub mod keys;
pub mod purge;
pub mod rate_limit;
pub mod registry;
pub mod snapshot;
pub mod webhook_queue;

/// Redis 往返耗时的上报钩子。
///
/// store 不依赖上层的指标模块（分层方向不能反），这里只留一个函数指针：
/// 进程启动时由上层装上，之后每个「一次 Redis 往返」的入口都调 [`observe`]。
///
/// `op` 是**固定的短名**（`register` / `renew` / `snapshot` / `deregister`），
/// 不是命令原文或脚本名——把原文当标签，基数会跟着脚本演进而变。
pub type Observer = fn(&'static str, f64);

static OBSERVER: std::sync::OnceLock<Observer> = std::sync::OnceLock::new();

/// 安装耗时 observer（重复调用无副作用，只有第一次生效）。
pub fn set_observer(observer: Observer) {
    let _ = OBSERVER.set(observer);
}

/// 记一次 Redis 往返的耗时（秒）。没装 observer 时什么都不做。
pub fn observe(op: &'static str, started: std::time::Instant) {
    if let Some(observer) = OBSERVER.get() {
        observer(op, started.elapsed().as_secs_f64());
    }
}
