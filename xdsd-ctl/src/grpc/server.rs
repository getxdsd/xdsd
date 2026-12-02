//! gRPC 面装配：ADS、Registry、Config 挂在同一个 Server 上，鉴权由图层统一处理。

use envoy_types::pb::envoy::service::discovery::v3::aggregated_discovery_service_server::AggregatedDiscoveryServiceServer;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tonic::transport::Server;
use tonic::transport::server::{Connected, TcpConnectInfo};
use tracing::{error, info};
use xdsd_proto::config::v1::config_server::ConfigServer;
use xdsd_proto::registry::v1::registry_server::RegistryServer;
use xdsd_store::Db;

use super::BIND_PORT;
use super::ads::AdsService;
use super::auth::AuthLayer;
use super::config::ConfigService;
use super::service::RegistryService;

/// 带对端地址的连接。
///
/// tonic 只在 `serve_with_incoming` 的元素自身实现 `Connected` 时，才会把连接信息
/// 放进请求 extensions；裸 `TcpStream` 的 `remote_addr()` 永远是 `None`。这里把
/// accept 时拿到的地址挂在连接上，读写照旧透传。
#[derive(Debug)]
struct ConnWithAddr {
    inner: TcpStream,
    addr: SocketAddr,
}

impl AsyncRead for ConnWithAddr {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for ConnWithAddr {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
}

impl Connected for ConnWithAddr {
    type ConnectInfo = TcpConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        TcpConnectInfo {
            local_addr: self.inner.local_addr().ok(),
            remote_addr: Some(self.addr),
        }
    }
}

/// 绑定端口并启动服务，返回后台任务句柄。绑定失败直接退出进程。
pub async fn run(
    registry: RegistryService,
    ads: AdsService,
    config: ConfigService,
    db: Db,
    auth_required: bool,
    shutdown: watch::Receiver<bool>,
) -> JoinHandle<std::io::Result<()>> {
    let addr = crate::utils::bind_addr(BIND_PORT);
    let listener = match TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(err) => {
            error!("gRPC 面绑定 {addr} 失败：{err}");
            std::process::exit(1);
        }
    };

    info!(%addr, auth = if auth_required { "required" } else { "off" }, "gRPC 面已启动");
    tokio::spawn(serve_on_with_shutdown(
        listener,
        registry,
        ads,
        config,
        db,
        auth_required,
        async move {
            let mut shutdown = shutdown;
            let _ = shutdown.wait_for(|value| *value).await;
        },
    ))
}

/// 在给定监听器上服务，供入口与测试复用；测试不传停机信号。
#[cfg(test)]
pub async fn serve_on(
    listener: TcpListener,
    registry: RegistryService,
    ads: AdsService,
    config: ConfigService,
    db: Db,
    auth_required: bool,
) -> std::io::Result<()> {
    serve_on_with_shutdown(
        listener,
        registry,
        ads,
        config,
        db,
        auth_required,
        std::future::pending(),
    )
    .await
}

/// 带停机信号的版本：信号触发后 tonic 停止 accept，ADS 流由 `AdsService` 自己结束。
pub async fn serve_on_with_shutdown<F>(
    listener: TcpListener,
    registry: RegistryService,
    ads: AdsService,
    config: ConfigService,
    db: Db,
    auth_required: bool,
    shutdown: F,
) -> std::io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    // 把对端地址一并交给 tonic：`serve_with_incoming` 只有在流元素带地址时才会往
    // 请求 extensions 里塞 `TcpConnectInfo`，否则 `Request::remote_addr()` 恒为 None。
    // 代价是 accept 后多一次 `peer_addr()`，换来 handler 能拿到调用方。
    let incoming = tokio_stream::StreamExt::map(
        tokio_stream::wrappers::TcpListenerStream::new(listener),
        |result: std::io::Result<TcpStream>| {
            result.and_then(|stream| {
                let addr = stream.peer_addr()?;
                Ok(ConnWithAddr {
                    inner: stream,
                    addr,
                })
            })
        },
    );
    // 鉴权图层挂在整个路由外层：新加服务自动受保护，不用逐个记得加
    Server::builder()
        .layer(AuthLayer::new(db, auth_required))
        .add_service(RegistryServer::new(registry))
        .add_service(AggregatedDiscoveryServiceServer::new(ads))
        .add_service(ConfigServer::new(config))
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await
        .map_err(|err| std::io::Error::other(err.to_string()))
}
