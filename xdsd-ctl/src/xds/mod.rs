//! 下行链路：资源集索引（[`Hub`]）与快照刷新（[`Refresher`]）。
//!
//! ADS 的协议判定在 `xdsd-core::ads`；这里只负责把「当前该发什么」喂给它，
//! 并在数据变化时敲门。

pub mod availability;
pub mod deadlines;
pub mod gate;
pub mod health;
pub mod hub;
pub mod lifecycle;
pub mod push;
pub mod refresh;
pub mod webhook;

pub use availability::Recorder;
pub use deadlines::Deadlines;
pub use gate::PushGate;
pub use hub::Hub;
pub use push::PushRecorder;
pub use refresh::Refresher;
pub use webhook::Notifier;

use std::sync::Arc;
use tokio::sync::Notify;

/// 进程内的两个信号源：实例到期闹钟（谁最先到点）与管理面变更（有人改了库）。
///
/// 做成一个结构是为了「一处构造、多处持有」：注册路径往里记到期时刻，
/// 管理面写接口往里喊一声，刷新循环只认这两个 + Redis 事件——没有周期性查询。
#[derive(Clone)]
pub struct Signals {
    pub deadlines: Arc<Deadlines>,
    pub admin: Arc<Notify>,
}

impl Default for Signals {
    fn default() -> Self {
        Self {
            deadlines: Arc::new(Deadlines::new()),
            admin: Arc::new(Notify::new()),
        }
    }
}
