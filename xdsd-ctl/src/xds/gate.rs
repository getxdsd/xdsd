//! 推送闸门：全局 + 按空间两级暂停。
//!
//! 暂停的含义是**变更不再推给已有流**——资源照常构建、新流照常拿到首份配置，
//! 否则出事时重连的代理会空手而归，比停推更糟。恢复时向所有流发一次信号，
//! 流自己去取最新版本：`StreamState` 只认识当前版本，中间那些版本不会被补发。

use std::collections::BTreeSet;
use std::sync::RwLock;

use tokio::sync::broadcast;

/// 一个空间的暂停判定快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PauseState {
    /// 全局开关
    pub global: bool,
    /// 被单独暂停的空间 id
    pub namespaces: BTreeSet<String>,
}

impl PauseState {
    pub fn paused(&self, namespace_id: &str) -> bool {
        self.global || self.namespaces.contains(namespace_id)
    }

    pub fn anything_paused(&self) -> bool {
        self.global || !self.namespaces.is_empty()
    }
}

/// 推送闸门。`Refresher` 每秒从库里重读一次状态并 `replace`，
/// 因此直接改库（`settings` / `namespaces.push_paused`）也会在一秒内生效。
pub struct PushGate {
    state: RwLock<PauseState>,
    /// 解除暂停时广播：收到即重算一次，版本没变的流不会重复下发
    resumed: broadcast::Sender<()>,
}

impl Default for PushGate {
    fn default() -> Self {
        Self::new()
    }
}

impl PushGate {
    pub fn new() -> Self {
        let (resumed, _) = broadcast::channel(16);
        Self {
            state: RwLock::new(PauseState::default()),
            resumed,
        }
    }

    pub fn paused(&self, namespace_id: &str) -> bool {
        self.state
            .read()
            .expect("闸门状态锁未被毒化")
            .paused(namespace_id)
    }

    pub fn anything_paused(&self) -> bool {
        self.state
            .read()
            .expect("闸门状态锁未被毒化")
            .anything_paused()
    }

    /// 订阅「解除暂停」信号。
    pub fn subscribe(&self) -> broadcast::Receiver<()> {
        self.resumed.subscribe()
    }

    /// 用库里的最新状态替换；有变化时通知所有流重算。返回是否发生变化。
    pub fn replace(&self, next: PauseState) -> bool {
        let changed = {
            let mut state = self.state.write().expect("闸门状态锁未被毒化");
            if *state == next {
                false
            } else {
                *state = next;
                true
            }
        };
        if changed {
            // 没有订阅者（还没代理连上来）时发送失败是正常情况
            let _ = self.resumed.send(());
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_pause_covers_every_namespace() {
        let gate = PushGate::new();
        assert!(!gate.paused("ns-a"));

        let changed = gate.replace(PauseState {
            global: true,
            namespaces: BTreeSet::new(),
        });
        assert!(changed);
        assert!(gate.paused("ns-a"));
        assert!(gate.paused("ns-b"));
    }

    #[test]
    fn namespace_pause_is_scoped() {
        let gate = PushGate::new();
        gate.replace(PauseState {
            global: false,
            namespaces: BTreeSet::from(["ns-a".to_string()]),
        });
        assert!(gate.paused("ns-a"));
        assert!(!gate.paused("ns-b"));
    }

    #[test]
    fn same_state_does_not_notify() {
        let gate = PushGate::new();
        let mut resumed = gate.subscribe();

        gate.replace(PauseState::default());
        assert!(resumed.try_recv().is_err(), "状态没变不该打扰流");

        assert!(gate.replace(PauseState {
            global: true,
            namespaces: BTreeSet::new(),
        }));
        assert!(resumed.try_recv().is_ok(), "状态变了要通知流重算");
    }
}
