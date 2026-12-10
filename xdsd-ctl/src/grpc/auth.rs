//! 数据面鉴权：gRPC 面统一校验 `x-xdsd-token`。
//!
//! 为什么是 tower 层而不是 `with_interceptor`：拦截器是同步函数，塞不进数据库
//! 查询，而凭证的有效性只有查库才知道（吊销与过期都是库里的状态）。
//!
//! 三条口径：
//! - **校验通过后把空间作用域塞进请求 extensions**，各服务自己断言「请求声称的
//!   空间 == 凭证绑定的空间」——令牌绑空间，不绑具体代理（1.0 不做单代理粒度）。
//! - **开关 `data_plane.auth` 缺省 `required`**：读不到、写错都按「要求凭证」。
//!   关闭时放行并标 `Anonymous`，由各服务退回原来的「按标签归属」行为。
//!   开关在启动时读一次：它是升级过渡用的，不是运行期热开关，改完重启即可。
//! - 失败一律回 `UNAUTHENTICATED`：令牌不存在、已吊销、已过期对外不区分。

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use tonic::Status;
use tonic::body::Body;
use tonic::codegen::http;
use tower::{Layer, Service};
use xdsd_store::Db;

/// 数据面凭证的 metadata 键。
pub const TOKEN_METADATA: &str = "x-xdsd-token";

/// 已认证的调用方：凭证绑定的空间。
#[derive(Clone, Debug)]
pub struct SpaceScope {
    pub namespace_id: String,
    pub name: String,
}

/// 本次调用的身份。总是出现在请求 extensions 里：
/// 开关关闭时是 `Anonymous`，各服务据此退回「不校验」的老行为。
#[derive(Clone, Debug)]
pub enum Caller {
    Verified(SpaceScope),
    Anonymous,
}

impl Caller {
    /// 断言「请求声称的空间」与凭证绑定的空间一致。
    ///
    /// `Anonymous` 直接通过：那意味着数据面鉴权关着，没人可对。
    pub fn enforce(&self, claimed: &str) -> Result<(), Status> {
        match self {
            Self::Anonymous => Ok(()),
            Self::Verified(scope) if scope.namespace_id == claimed => Ok(()),
            Self::Verified(scope) => Err(Status::permission_denied(format!(
                "凭证绑定的空间是 {}，与请求声明的 {claimed} 不一致",
                scope.namespace_id
            ))),
        }
    }

    /// 凭证绑定的空间；匿名调用返回 `None`。
    pub fn namespace_id(&self) -> Option<&str> {
        match self {
            Self::Verified(scope) => Some(&scope.namespace_id),
            Self::Anonymous => None,
        }
    }
}

/// 从请求里取调用方身份。图层没跑过（测试直连服务）时按匿名处理。
pub fn caller<T>(request: &tonic::Request<T>) -> Caller {
    request
        .extensions()
        .get::<Caller>()
        .cloned()
        .unwrap_or(Caller::Anonymous)
}

/// 鉴权图层。
#[derive(Clone)]
pub struct AuthLayer {
    db: Db,
    /// 是否要求凭证。启动时按 `settings['data_plane.auth']` 决定。
    required: bool,
}

impl AuthLayer {
    pub fn new(db: Db, required: bool) -> Self {
        Self { db, required }
    }
}

impl<S> Layer<S> for AuthLayer {
    type Service = AuthService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        AuthService {
            inner,
            db: self.db.clone(),
            required: self.required,
        }
    }
}

#[derive(Clone)]
pub struct AuthService<S> {
    inner: S,
    db: Db,
    required: bool,
}

impl<S> Service<http::Request<Body>> for AuthService<S>
where
    S: Service<http::Request<Body>, Response = http::Response<Body>> + Clone + Send + 'static,
    S::Future: Send + 'static,
{
    type Response = http::Response<Body>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    /// `Routes` 恒就绪，所以这里不必真的转发 `poll_ready`；
    /// 每次 `call` 用克隆出来的内层服务，避免跨 await 借用 `&mut self`。
    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, mut request: http::Request<Body>) -> Self::Future {
        let db = self.db.clone();
        let required = self.required;
        let mut inner = self.inner.clone();
        Box::pin(async move {
            if !required {
                request.extensions_mut().insert(Caller::Anonymous);
                return inner.call(request).await;
            }
            // 令牌先取成 owned 值：`&Request<Body>` 不是 `Send`（body 不是 `Sync`），
            // 拿引用跨 await 会让整个 future 掉出 `Send`
            let token = request
                .headers()
                .get(TOKEN_METADATA)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let Some(token) = token else {
                return Ok(deny(Status::unauthenticated(format!(
                    "缺少 {TOKEN_METADATA}"
                ))));
            };
            match verify(&db, &token).await {
                Ok(scope) => {
                    request.extensions_mut().insert(Caller::Verified(scope));
                    inner.call(request).await
                }
                Err(status) => Ok(deny(status)),
            }
        })
    }
}

/// 按令牌查库。格式不对、吊销、过期都是 `UNAUTHENTICATED`。
async fn verify(db: &Db, token: &str) -> Result<SpaceScope, Status> {
    match xdsd_store::proxy_token::authenticate(db, token).await {
        Ok(Some(scope)) => Ok(SpaceScope {
            namespace_id: scope.namespace_id,
            name: scope.name,
        }),
        Ok(None) => Err(Status::unauthenticated("凭证无效、已吊销或已过期")),
        Err(err) => {
            tracing::error!(error = %err, "数据面凭证校验失败");
            Err(Status::unavailable("凭证校验暂时不可用"))
        }
    }
}

/// 不进入服务、直接在 HTTP 层回一个 gRPC 错误。
///
/// gRPC 的「trailers-only」响应：200 + `grpc-status` 头，body 为空。
/// 消息要按 gRPC 规范做百分号编码，否则中文与非 ASCII 会破坏头部。
fn deny(status: Status) -> http::Response<Body> {
    let mut response = http::Response::new(Body::empty());
    let headers = response.headers_mut();
    headers.insert(
        "content-type",
        "application/grpc".parse().expect("常量合法"),
    );
    headers.insert(
        "grpc-status",
        (status.code() as i32)
            .to_string()
            .parse()
            .expect("数字合法"),
    );
    headers.insert(
        "grpc-message",
        percent_encode(status.message())
            .parse()
            .unwrap_or_else(|_| "error".parse().expect("常量合法")),
    );
    response
}

/// gRPC 头部要求的百分号编码：只保留可见 ASCII 里安全的那部分。
fn percent_encode(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    for byte in message.bytes() {
        if byte.is_ascii_graphic() && byte != b'%' || byte == b' ' {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anonymous_passes_any_space() {
        assert!(Caller::Anonymous.enforce("任何空间").is_ok());
    }

    #[test]
    fn verified_caller_must_match_space() {
        let scope = Caller::Verified(SpaceScope {
            namespace_id: "01a1".into(),
            name: "prod".into(),
        });
        assert!(scope.enforce("01a1").is_ok());
        let err = scope.enforce("01a2").expect_err("跨空间必须拒绝");
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
    }

    #[test]
    fn message_is_percent_encoded() {
        // 空格可保留，非 ASCII 必须编码
        assert_eq!(percent_encode("bad token"), "bad token");
        assert_eq!(percent_encode("凭证"), "%E5%87%AD%E8%AF%81");
        assert_eq!(percent_encode("100%"), "100%25");
    }

    mod e2e {
        use xdsd_proto::registry::v1::registry_client::RegistryClient;
        use xdsd_proto::registry::v1::{DeregisterRequest, HeartbeatRequest, JoinRequest};
        use xdsd_store::namespace;

        fn meta() -> xdsd_store::audit::Meta {
            xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            }
        }

        /// 真 PG + 进程内 gRPC 服务：没有凭证进不来，跨空间被拒，
        /// 空 namespace 按凭证绑定的空间归属，吊销后立刻失效。
        #[tokio::test]
        async fn anonymous_and_cross_space_are_rejected() {
            let db = crate::testdb::db().await;
            let pid = std::process::id();
            let ns_a =
                namespace::create(&db, &meta(), &format!("t-auth-a-{pid}"), None, None, None)
                    .await
                    .expect("建空间 A");
            let ns_b =
                namespace::create(&db, &meta(), &format!("t-auth-b-{pid}"), None, None, None)
                    .await
                    .expect("建空间 B");

            // 本面要求凭证
            let (addr, server) = crate::testdb::grpc_face(db.clone(), true).await;
            let mut client = RegistryClient::connect(format!("http://{addr}"))
                .await
                .expect("连接 gRPC 失败");
            let join = |namespace: &str| JoinRequest {
                namespace: namespace.to_string(),
                service: "orders".into(),
                tags: vec![],
            };

            // 没带凭证
            let err = client
                .join(join(&ns_a.id))
                .await
                .expect_err("无凭证必须拒绝");
            assert_eq!(
                err.code(),
                tonic::Code::Unauthenticated,
                "{}",
                err.message()
            );

            // 伪造凭证
            let forged = "a".repeat(64);
            let err = client
                .join(crate::testdb::with_token(join(&ns_a.id), &forged))
                .await
                .expect_err("伪造凭证必须拒绝");
            assert_eq!(err.code(), tonic::Code::Unauthenticated);

            // 空间 A 的凭证去请求空间 B
            let token_a = crate::testdb::data_plane_token(&db, &ns_a.id).await;
            let err = client
                .join(crate::testdb::with_token(join(&ns_b.id), &token_a))
                .await
                .expect_err("跨空间必须拒绝");
            assert_eq!(
                err.code(),
                tonic::Code::PermissionDenied,
                "{}",
                err.message()
            );

            // 空 namespace = 凭证绑定的空间（不再按 selector 猜）
            let joined = client
                .join(crate::testdb::with_token(join(""), &token_a))
                .await
                .expect("空 namespace 应按凭证归属")
                .into_inner();
            assert_eq!(joined.namespace_id, ns_a.id);

            // 用空间 name 声明同一空间也算一致
            let joined = client
                .join(crate::testdb::with_token(join(&ns_a.name), &token_a))
                .await
                .expect("name 与 id 应等价")
                .into_inner();
            assert_eq!(joined.namespace_id, ns_a.id);

            // 注册与心跳走同一条校验：跨空间的心跳被拒
            let registered = client
                .register(crate::testdb::with_token(
                    xdsd_proto::registry::v1::RegisterRequest {
                        namespace: ns_a.id.clone(),
                        service: "orders".into(),
                        endpoint: "10.0.0.1:8080".into(),
                        health_check_url: String::new(),
                        weight: 1,
                        tags: vec![],
                        instance_key: "pod-test".into(),
                    },
                    &token_a,
                ))
                .await
                .expect("带凭证注册应通过")
                .into_inner();
            let err = client
                .heartbeat(crate::testdb::with_token(
                    HeartbeatRequest {
                        namespace_id: ns_b.id.clone(),
                        service: "orders".into(),
                        instance_key: registered.instance_key.clone(),
                    },
                    &token_a,
                ))
                .await
                .expect_err("替别的空间续命必须拒绝");
            assert_eq!(err.code(), tonic::Code::PermissionDenied);

            // 吊销后立刻失效
            let issued = xdsd_store::proxy_token::list(&db, &ns_a.id)
                .await
                .expect("读凭证失败");
            for record in issued {
                xdsd_store::proxy_token::revoke(&db, &meta(), &ns_a.id, &record.id)
                    .await
                    .expect("吊销失败");
            }
            let err = client
                .join(crate::testdb::with_token(join(&ns_a.id), &token_a))
                .await
                .expect_err("吊销后必须拒绝");
            assert_eq!(err.code(), tonic::Code::Unauthenticated);

            // 注销走的是同一枚已吊销凭证：也进不来
            let err = client
                .deregister(crate::testdb::with_token(
                    DeregisterRequest {
                        namespace_id: ns_a.id.clone(),
                        service: "orders".into(),
                        instance_key: registered.instance_key,
                    },
                    &token_a,
                ))
                .await
                .expect_err("吊销后注销也该被拒");
            assert_eq!(err.code(), tonic::Code::Unauthenticated);

            server.abort();
            for ns in [&ns_a, &ns_b] {
                namespace::delete(&db, &meta(), &ns.id)
                    .await
                    .expect("删空间失败");
            }
        }

        /// 开关关闭时退回老行为：不要求凭证，selector 重新参与归属判定。
        #[tokio::test]
        async fn switch_off_restores_anonymous_access() {
            let db = crate::testdb::db().await;
            let pid = std::process::id();
            let ns =
                namespace::create(&db, &meta(), &format!("t-auth-off-{pid}"), None, None, None)
                    .await
                    .expect("建空间");

            let (addr, server) = crate::testdb::grpc_face(db.clone(), false).await;
            let mut client = RegistryClient::connect(format!("http://{addr}"))
                .await
                .expect("连接 gRPC 失败");
            let joined = client
                .join(JoinRequest {
                    namespace: ns.id.clone(),
                    service: "orders".into(),
                    tags: vec![],
                })
                .await
                .expect("关闭鉴权时应放行")
                .into_inner();
            assert_eq!(joined.namespace_id, ns.id);

            server.abort();
            namespace::delete(&db, &meta(), &ns.id)
                .await
                .expect("删空间失败");
        }
    }
}
