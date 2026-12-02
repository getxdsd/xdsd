//! 变更推送通道：`GET /api/ws`。

use std::time::Duration;

use axum::Extension;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use serde_json::json;
use std::net::SocketAddr;

use super::auth::Actor;
use super::{Ctx, error_response};

/// 心跳间隔。要小于常见反代的 60s 空闲超时，否则连接会在中间被掐。
const HEARTBEAT: Duration = Duration::from_secs(25);

/// 一条要推给浏览器的消息。
///
/// `kind` 就是协议里的 `type`；`data` 可以为空（「变了，自己去重读」这类信号
/// 不需要内容）。帧的编码只在这里做一次，别处只负责说「发生了一件事」。
#[derive(Debug, Clone)]
pub struct Frame {
    pub kind: &'static str,
    pub data: Option<serde_json::Value>,
}

impl Frame {
    fn encode(&self) -> String {
        match &self.data {
            Some(data) => json!({ "type": self.kind, "data": data.clone() }).to_string(),
            None => json!({ "type": self.kind }).to_string(),
        }
    }
}

/// 推送总线：**进程内**，每条连接订阅一份。
///
/// 这里只认「有件事要告诉客户端」，不认具体是哪件事——`presence`、`settings.changed`
/// 以及将来的事件都是同一个通道里的帧。加一种事件 = 在业务代码里 `publish` 一次，
/// 传输层不动。
///
/// 除同步发布外还提供 [`Events::publish_debounced`]：连续触发合并成一次。
#[derive(Debug)]
pub struct Events {
    tx: tokio::sync::broadcast::Sender<Frame>,
    /// 去抖序号，**按事件类型分开**：`settings.changed` 与其它事件互不干扰
    debounce: std::sync::Mutex<std::collections::HashMap<&'static str, u64>>,
}

impl Default for Events {
    fn default() -> Self {
        // 缓冲只兜住瞬时抖动：订阅者跟不上会被丢事件（前端下次拉取自会纠正）
        let (tx, _) = tokio::sync::broadcast::channel(128);
        Self {
            tx,
            debounce: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }
}

impl Events {
    /// 立刻广播一帧。没人在线时发送失败是正常的，不算错误。
    pub fn publish(&self, kind: &'static str, data: Option<serde_json::Value>) {
        let _ = self.tx.send(Frame { kind, data });
    }

    /// 去抖广播：窗口内的连续触发（同一种 `kind`）只发一次。
    ///
    /// 做法是每次调用递增该类型的序号并 sleep 一个窗口，醒来时若序号没变
    /// （窗口内没有新触发）才真正广播——后面的调用会让最后一个任务成为唯一广播者。
    /// 需要 tokio 运行时（调用点都在请求任务里）。
    pub fn publish_debounced(self: &std::sync::Arc<Self>, kind: &'static str, window: Duration) {
        let stamp = {
            let mut map = self.debounce.lock().expect("去抖表锁中毒");
            let slot = map.entry(kind).or_insert(0);
            *slot += 1;
            *slot
        };
        let this = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            tokio::time::sleep(window).await;
            let current = this
                .debounce
                .lock()
                .expect("去抖表锁中毒")
                .get(kind)
                .copied()
                .unwrap_or(0);
            if current == stamp {
                let _ = this.tx.send(Frame { kind, data: None });
            }
        });
    }

    /// 订阅总线（每条 ws 连接各持一份）。
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Frame> {
        self.tx.subscribe()
    }
}

/// 在线连接登记表。
///
/// 在线是「此刻有没有一条活着的连接」这个事实的直接映射，而连接只存在于本进程里：
/// 库里的副本在崩溃/重启后会立刻说错话，内存里的表天然正确（连接没了，记录也没了）。
///
/// 除了查，它还在上下线时往总线发 `presence`——人员列表的在线小圆点靠这个实时变，
/// 不必轮询。
#[derive(Debug)]
pub struct Online {
    /// session_id → user_id；同一个账号可能有多个会话同时在线
    sessions: std::sync::Mutex<std::collections::HashMap<String, String>>,
    /// 变化统一从总线出去，不再自己维护第二个广播通道
    events: std::sync::Arc<Events>,
}

/// 一条在线状态变化（`presence` 帧的内容）。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Presence {
    pub user_id: String,
    pub online: bool,
}

impl Online {
    pub fn new(events: std::sync::Arc<Events>) -> Self {
        Self {
            sessions: std::sync::Mutex::new(std::collections::HashMap::new()),
            events,
        }
    }

    /// 一条连接建立。返回「这个账号是否刚刚从离线变在线」。
    pub fn attach(&self, session_id: &str, user_id: &str) -> bool {
        let mut sessions = self.sessions.lock().expect("在线表锁中毒");
        let was_online = sessions.values().any(|known| known == user_id);
        sessions.insert(session_id.to_string(), user_id.to_string());
        if was_online {
            return false;
        }
        self.events.publish(
            "presence",
            Some(json!(Presence {
                user_id: user_id.to_string(),
                online: true,
            })),
        );
        true
    }

    /// 一条连接断开。返回「这个账号是否已经没有连接了」。
    pub fn detach(&self, session_id: &str) -> Option<String> {
        let mut sessions = self.sessions.lock().expect("在线表锁中毒");
        let user_id = sessions.remove(session_id)?;
        if sessions.values().any(|known| *known == user_id) {
            return None;
        }
        self.events.publish(
            "presence",
            Some(json!(Presence {
                user_id: user_id.clone(),
                online: false,
            })),
        );
        Some(user_id)
    }

    /// 当前在线的账号集合（列人员时一次性取走，别按行加锁）。
    pub fn online_users(&self) -> std::collections::HashSet<String> {
        let sessions = self.sessions.lock().expect("在线表锁中毒");
        sessions.values().cloned().collect()
    }
}

/// 同源校验中间件。
///
/// 放在 `WebSocketUpgrade` 提取器**之前**：那个提取器在没有真实连接时会先拒掉请求
/// （`oneshot` 测试就是这样），把来源判断放在它后面就没法验证了；而且「谁允许握手」
/// 本来就该在协议层之前决定。
pub async fn require_same_origin(req: Request, next: Next) -> Response {
    if origin_allowed(req.headers()) {
        return next.run(req).await;
    }
    tracing::warn!(
        origin = ?req.headers().get(header::ORIGIN),
        host = ?req.headers().get(header::HOST),
        "WebSocket 握手来源与 Host 不一致，拒绝"
    );
    error_response(
        StatusCode::FORBIDDEN,
        "forbidden_origin",
        "跨站来源不允许建立 WebSocket 连接",
    )
}

/// 票据认证中间件：`?ticket=...` 或 `Authorization: Bearer <ticket>`。
///
/// 放在升级之前，未持票一律 401——**握手阶段就把人挡住**，不会先建连再踢人。
pub async fn require_ticket(State(ctx): State<Ctx>, mut req: Request, next: Next) -> Response {
    let Some(ticket) = ticket_of(&req) else {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "缺少 WebSocket 连接票据",
        );
    };
    let Some(session_id) = xdsd_store::auth::verify_ws_ticket(&ticket) else {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "票据无效或已过期，请重新获取",
        );
    };
    // 票据只是「刚认证过」的证明；会话本身可能已经被吊销或到期
    let authenticated = match xdsd_store::auth::authenticate_session(ctx.db(), &session_id).await {
        Ok(Some(authenticated)) => authenticated,
        Ok(None) => {
            return error_response(StatusCode::UNAUTHORIZED, "unauthorized", "令牌无效或已过期");
        }
        Err(err) => {
            tracing::error!(error = %err, "WebSocket 票据校验失败");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "鉴权查询失败",
            );
        }
    };
    let client_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    let actor = Actor::from_authenticated(authenticated, client_ip);
    req.extensions_mut().insert(actor);
    next.run(req).await
}

/// `GET /api/ws`：升级。票据与来源校验都由中间件完成，这里只做协议层的事。
pub async fn upgrade(
    ws: WebSocketUpgrade,
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
) -> Response {
    let online = ctx.online().clone();
    let events = ctx.events().clone();
    // 心跳要顺带刷新会话的最近活动时间，所以把库句柄一起带进去
    let db = ctx.db().clone();
    let metrics = ctx.metrics();
    ws.on_upgrade(move |socket| session(socket, actor, online, events, db, metrics))
}

/// 取票据：查询串优先（浏览器的 `new WebSocket` 只能放在 URL 里），
/// 没有再看 `Authorization: Bearer`（给脚本与 CLI 用）。
fn ticket_of(req: &Request) -> Option<String> {
    if let Some(query) = req.uri().query() {
        for pair in query.split('&') {
            if let Some(value) = pair.strip_prefix("ticket=")
                && !value.is_empty()
            {
                return Some(value.to_string());
            }
        }
    }
    req.headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// WebSocket 连接数守卫：构造即 +1，drop 即 -1。
struct WsConnectionGuard(std::sync::Arc<crate::metrics::Metrics>);

impl WsConnectionGuard {
    fn new(metrics: std::sync::Arc<crate::metrics::Metrics>) -> Self {
        metrics.ws_connections.inc();
        Self(metrics)
    }
}

impl Drop for WsConnectionGuard {
    fn drop(&mut self) {
        self.0.ws_connections.dec();
    }
}

/// 一条连接的一生：登记在线、打个招呼，然后靠心跳和总线撑着，直到断开。
async fn session(
    mut socket: WebSocket,
    actor: Actor,
    online: std::sync::Arc<Online>,
    events: std::sync::Arc<Events>,
    db: xdsd_store::Db,
    metrics: std::sync::Arc<crate::metrics::Metrics>,
) {
    // 连接数守卫：握手成功后 +1，任何退出路径（正常关闭、读错误、panic）都 -1。
    let _ws_guard = WsConnectionGuard::new(metrics);
    let session_id = actor.session_id.clone();
    let mut frames = events.subscribe();
    if let Some(user_id) = actor.user_id.as_deref() {
        online.attach(&session_id, user_id);
    }
    // hello 只带「这条连接是谁的」：够排障，也不掺「上次登录」这类会过时的字段
    let hello = json!({
        "type": "hello",
        "data": {
            "sessionId": actor.session_id,
            "kind": actor.kind,
            "user": actor.user_id.as_ref().map(|id| json!({
                "id": id,
                "email": actor.email,
                "nickname": actor.nickname,
            })),
        },
    });
    if socket
        .send(Message::Text(hello.to_string().into()))
        .await
        .is_err()
    {
        // 刚连上就写不出去：对端已经走了，什么都不用做
        return;
    }
    tracing::debug!(%session_id, kind = %actor.kind, "WebSocket 已连接");

    let mut heartbeat = tokio::time::interval(HEARTBEAT);
    // 卡顿（GC、断点）之后不要补发一串心跳，直接按新节奏走
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
                // 顺带刷新「最近活动」：只挂着 WS、不发 HTTP 的会话否则会一直停在握手那一刻。
                // 存储层按分钟节流，这里每个心跳调用一次即可，不用自己算间隔。
                if let Err(err) = xdsd_store::auth::touch_session(&db, &session_id).await {
                    tracing::debug!(error = %err, "更新会话活跃时间失败");
                }
            }
            // 总线上任何一帧：原样转给自己这条连接，不在这里判断事件类型
            frame = frames.recv() => match frame {
                Ok(frame) => {
                    if socket
                        .send(Message::Text(frame.encode().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                // 跟不上被丢帧不算错误：下一次拉取（列表、设置）自己会纠正
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            incoming = socket.recv() => match incoming {
                // `None` = 对端关闭或连接已断
                None => break,
                Some(Err(err)) => {
                    tracing::debug!(%session_id, error = %err, "WebSocket 读取出错，断开");
                    break;
                }
                Some(Ok(Message::Close(_))) => break,
                // 浏览器现在不发消息；将来按 `type` 分派，未知类型直接忽略
                Some(Ok(_)) => {}
            },
        }
    }

    if actor.user_id.is_some() {
        online.detach(&session_id);
    }
    tracing::debug!(%session_id, "WebSocket 已断开");
    // 主动关一次，让对端拿到正常的关闭帧而不是 TCP RST
    let _ = socket.send(Message::Close(None)).await;
}

/// 同源校验：带 `Origin` 时，它的主机名必须与 `Host` 一致（**端口不比**）。
///
/// 不比端口是为了开发期：vite 在 15002、管理面在 15001，跨端口但同一台机器。
/// 跨站攻击的差异在主机名（`evil.example` vs `xdsd.local`），这一层就拦住了。
fn origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        // 非浏览器客户端（CLI、测试脚本）：它们没有同源概念，令牌本来就在自己手里
        return true;
    };
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    match (origin_host(origin), host_only(host)) {
        (Some(origin), Some(host)) => origin.eq_ignore_ascii_case(&host),
        _ => false,
    }
}

/// `http://127.0.0.1:15002` → `127.0.0.1`；`ws://[::1]:15001` → `::1`。
fn origin_host(origin: &str) -> Option<String> {
    let rest = origin.split_once("://")?.1;
    // 去掉路径与查询
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    host_only(authority)
}

/// `127.0.0.1:15002` → `127.0.0.1`；`[::1]:15001` → `::1`。
fn host_only(authority: &str) -> Option<String> {
    if authority.is_empty() {
        return None;
    }
    // IPv6 字面量用方括号包着，里面的冒号不是端口分隔
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, _) = rest.split_once(']')?;
        return (!host.is_empty()).then(|| host.to_string());
    }
    let host = authority
        .rsplit_once(':')
        .filter(|(_, port)| port.chars().all(|ch| ch.is_ascii_digit()))
        .map_or(authority, |(host, _)| host);
    (!host.is_empty()).then(|| host.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    /// 同一种事件在窗口内连续触发只广播一次；窗口过后再触发，才会再广播。
    #[tokio::test]
    async fn debounced_events_are_coalesced() {
        let events = std::sync::Arc::new(Events::default());
        let mut rx = events.subscribe();
        let window = Duration::from_millis(50);

        events.publish_debounced("test.changed", window);
        tokio::time::sleep(Duration::from_millis(20)).await;
        events.publish_debounced("test.changed", window);
        tokio::time::sleep(Duration::from_millis(20)).await;
        events.publish_debounced("test.changed", window);

        // 前两次醒来时序号已经变了，只有最后一次广播
        tokio::time::sleep(Duration::from_millis(100)).await;
        let frame = rx.try_recv().expect("窗口静默期满应广播一次");
        assert_eq!(frame.kind, "test.changed");
        assert!(frame.data.is_none(), "去抖信号不带内容");
        assert!(rx.try_recv().is_err(), "窗口内的多次触发应合并成一次");

        // 静默期过后再触发：这是一次新的变更，应该再广播
        events.publish_debounced("test.changed", window);
        tokio::time::sleep(Duration::from_millis(100)).await;
        rx.try_recv().expect("下一次触发应再广播一次");
        assert!(rx.try_recv().is_err());
    }

    /// 去抖按事件类型分开：一种事件的重置不该吞掉另一种。
    #[tokio::test]
    async fn debounce_is_per_event_kind() {
        let events = std::sync::Arc::new(Events::default());
        let mut rx = events.subscribe();
        let window = Duration::from_millis(50);

        events.publish_debounced("a.changed", window);
        events.publish_debounced("b.changed", window);
        tokio::time::sleep(Duration::from_millis(120)).await;

        let first = rx.try_recv().expect("两种事件都该发出");
        let second = rx.try_recv().expect("两种事件都该发出");
        let kinds = [first.kind, second.kind];
        assert!(kinds.contains(&"a.changed") && kinds.contains(&"b.changed"));
    }

    /// 同步发布：立刻到达，内容原样携带。
    #[tokio::test]
    async fn publish_delivers_immediately() {
        let events = Events::default();
        let mut rx = events.subscribe();
        events.publish("hello.world", Some(json!({ "n": 1 })));
        let frame = rx.try_recv().expect("应立刻收到");
        assert_eq!(frame.kind, "hello.world");
        assert_eq!(frame.data.unwrap()["n"], 1);
    }

    fn headers(origin: Option<&str>, host: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(origin) = origin {
            headers.insert(
                header::ORIGIN,
                HeaderValue::from_str(origin).expect("origin"),
            );
        }
        if let Some(host) = host {
            headers.insert(header::HOST, HeaderValue::from_str(host).expect("host"));
        }
        headers
    }

    /// 同一个账号多条连接只算一个「在线」；最后一条断开才算下线，并往总线发一条 `presence`。
    #[tokio::test]
    async fn online_counts_sessions_but_reports_users() {
        let events = std::sync::Arc::new(Events::default());
        let online = Online::new(events.clone());
        let mut rx = events.subscribe();

        assert!(online.attach("s1", "u1"), "第一条连接就是「上线」");
        assert!(
            online.attach("s2", "u1") == false,
            "同一账号第二条连接不算新上线"
        );
        assert_eq!(online.online_users().len(), 1, "两条连接只算一个人");

        let frame = rx.try_recv().expect("上线应广播一条");
        assert_eq!(frame.kind, "presence");
        let data = frame.data.expect("presence 要带内容");
        assert_eq!(
            (data["userId"].as_str(), data["online"].as_bool()),
            (Some("u1"), Some(true))
        );

        assert_eq!(online.detach("s1"), None, "还有一条连着，不算下线");
        assert_eq!(online.detach("s2").as_deref(), Some("u1"), "最后一条断开");
        assert!(online.online_users().is_empty());
        let frame = rx.try_recv().expect("下线应广播一条");
        assert_eq!(frame.kind, "presence");
        let data = frame.data.expect("presence 要带内容");
        assert_eq!(
            (data["userId"].as_str(), data["online"].as_bool()),
            (Some("u1"), Some(false))
        );

        // 重复断开是幂等的（连接可能被两边同时收拾）
        assert_eq!(online.detach("s2"), None);
    }

    #[test]
    fn same_hostname_is_allowed_even_across_ports() {
        // 开发期：vite 15002 代理到管理面 15001，主机名相同就该放行
        assert!(origin_allowed(&headers(
            Some("http://127.0.0.1:15002"),
            Some("127.0.0.1:15002")
        )));
        // 生产同源
        assert!(origin_allowed(&headers(
            Some("https://xdsd.internal"),
            Some("xdsd.internal")
        )));
        // 大小写不敏感
        assert!(origin_allowed(&headers(
            Some("https://XDSD.Internal"),
            Some("xdsd.internal")
        )));
    }

    #[test]
    fn foreign_origin_is_rejected() {
        assert!(!origin_allowed(&headers(
            Some("https://evil.example"),
            Some("xdsd.internal")
        )));
        // 少了 Origin 对应的 Host 也拒（拿不到比较基准，按拒绝处理）
        assert!(!origin_allowed(&headers(
            Some("https://xdsd.internal"),
            None
        )));
        assert!(!origin_allowed(&headers(
            Some("null"),
            Some("xdsd.internal")
        )));
    }

    #[test]
    fn non_browser_clients_are_allowed() {
        // 没有 Origin：CLI / 脚本，令牌在它们自己手里
        assert!(origin_allowed(&headers(None, Some("xdsd.internal"))));
    }

    #[test]
    fn ipv6_literals_keep_their_colons() {
        assert_eq!(origin_host("ws://[::1]:15001"), Some("::1".to_string()));
        assert!(origin_allowed(&headers(
            Some("http://[::1]:15002"),
            Some("[::1]:15001")
        )));
        assert_eq!(
            host_only("[2001:db8::1]:443"),
            Some("2001:db8::1".to_string())
        );
    }

    #[test]
    fn origin_with_path_is_still_parsed() {
        assert_eq!(
            origin_host("https://xdsd.internal:8443/console"),
            Some("xdsd.internal".to_string())
        );
        assert_eq!(origin_host("nonsense"), None);
    }

    #[test]
    fn connection_guard_tracks_live_sockets() {
        let metrics = std::sync::Arc::new(crate::metrics::Metrics::default());
        let guard = WsConnectionGuard::new(metrics.clone());
        assert_eq!(metrics.ws_connections.get(), 1);
        drop(guard);
        assert_eq!(metrics.ws_connections.get(), 0);
    }
}
