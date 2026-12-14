pub mod layer;

mod http;
mod raw;
mod socks4;
mod socks5;

pub use http::HttpProxy;
pub use raw::Raw;
pub use socks4::Socks4Proxy;
pub use socks5::Socks5Proxy;

use crate::{
    inbound::http::http_proxy::RequestConfig,
    outbound::layer::Layer,
    utils::{Body, SocketAddr},
    Connection, Error, PROXY,
};

use async_trait::async_trait;
use dns_parser::QueryType;
use dyn_clone::DynClone;
use hyper::{upgrade::OnUpgrade, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io;

/// 宛先への接続とHTTPプロキシ転送を提供するoutboundの共通インターフェース
#[async_trait]
pub trait ProxyOutBound: Send + Sync {
    /// 設定されたoutboundの連鎖を使い, 指定した宛先への接続を作る
    async fn connect(
        &self,
        proxies: ProxyStack<'_>,
        addr: &SocketAddr,
    ) -> Result<Connection, Error>;

    /// HTTP リクエストを処理する
    async fn http_proxy(
        &self,
        proxies: ProxyStack<'_>,
        scheme: &str,
        req_conf: &RequestConfig,
        request: Request<Body>,
    ) -> Result<Response<Body>, Error> {
        self.http_proxy_(proxies, scheme, req_conf, request).await
    }
}

/// 複数のoutbound実装で共有する処理
#[async_trait]
pub trait ProxyOutBoundDefaultMethods: ProxyOutBound {
    /// DoHが有効な場合は自前でIPv6とIPv4でアドレス解決と接続を並列に試す
    /// これら両方が失敗した場合やDoHが無効な場合はプロキシの標準的な方法でアドレス解決と接続を行う
    async fn happy_eyeballs(
        &self,
        proxies: ProxyStack<'_>,
        addr: &SocketAddr,
    ) -> Result<Connection, Error> {
        let proxy = PROXY.get().ok_or("")?;
        if proxy.config.doh.is_none() || addr.hostname.is_ipaddr() {
            return self.connect(proxies, addr).await;
        }

        let mut doh_failed_v6 = true;
        let mut doh_failed_v4 = true;
        let conn;

        // IPv6とIPv4のどちらか先に成功した接続を採用する
        tokio::select! {
            Ok(conn_) = async {
                let ip = addr.hostname.dns_resolve(QueryType::AAAA).await?;
                doh_failed_v6 = false;
                let addr = SocketAddr::new(ip.ok_or("")?, addr.port);
                let proxies = dyn_clone::clone_box(&*proxies);
                let conn = self.connect(proxies, &addr).await?;
                Ok::<_, Error>(conn)
            } => conn = conn_,
            Ok(conn_) = async {
                let ip = addr.hostname.dns_resolve(QueryType::A).await?;
                doh_failed_v4 = false;
                let addr = SocketAddr::new(ip.ok_or("")?, addr.port);
                let proxies = dyn_clone::clone_box(&*proxies);
                let conn = self.connect(proxies, &addr).await?;
                Ok::<_, Error>(conn)
            } => conn = conn_,
            else => {
                // 両方失敗した場合, DoH無効にフォールバックする
                if doh_failed_v6 || doh_failed_v4 {
                    eprintln!("[Warning] DoH failed and fallbacked to DoH disable.");
                }
                conn = self
                    .connect(proxies, addr)
                    .await?;
            }
        }

        Ok(conn)
    }

    /// 宛先へ接続し, 必要ならTLS接続も行いHTTPリクエストを転送する
    async fn http_proxy_(
        &self,
        proxies: ProxyStack<'_>,
        scheme: &str,
        req_conf: &RequestConfig,
        mut request: Request<Body>,
    ) -> Result<Response<Body>, Error> {
        // Hostヘッダの情報から接続先のアドレスを決定する
        let host = request.headers().get("host").ok_or("")?.to_str()?;
        let (hostname, port) = SocketAddr::parse_host_header(host)?;
        let port = match port {
            Some(s) => s,
            None => match scheme {
                "http" => 80,
                "https" => 443,
                _ => return Err("".into()),
            },
        };
        let addr = SocketAddr::new(hostname, port);

        // 接続設定で偽装ホスト名が指定されている場合はそれを使う
        let fake_addr = SocketAddr::new(
            req_conf.fake_host.clone().unwrap_or(addr.hostname.clone()),
            addr.port,
        );

        // 末端のプロキシサーバーには偽装ホスト名を伝えつつ, 相手サーバーへの接続を確立する
        let mut server;
        if req_conf.doh {
            server = self.happy_eyeballs(proxies, &fake_addr).await?;
        } else {
            server = self.connect(proxies, &fake_addr).await?;
        }

        // TLSの証明書検証には本来のホスト名を使う
        if scheme == "https" {
            server = layer::TlsClient::new().wrap(server, &addr).await?;
        }

        // 接続をHyperに引き渡す
        let server = TokioIo::new(server);
        let (mut sender, conn) = hyper::client::conn::http1::handshake(server).await?;
        tokio::spawn(conn.with_upgrades());

        // リクエストを送信する
        let client = hyper::upgrade::on(&mut request);
        let mut response = sender.send_request(request).await?;
        let server = hyper::upgrade::on(&mut response);

        // Upgradeが行われた場合, クライアントとサーバー間でバイト列を双方向にコピーする
        if response.status() == StatusCode::SWITCHING_PROTOCOLS {
            tokio::spawn(Self::proxy_upgrade(client, server));
        }

        Ok(Body::convert_response(response))
    }

    /// Upgrade後のクライアントとサーバー間でバイト列を双方向にコピーする
    async fn proxy_upgrade(client: OnUpgrade, server: OnUpgrade) -> Result<(), Error> {
        let (client, server) = tokio::join!(client, server);
        let mut client = TokioIo::new(client?);
        let mut server = TokioIo::new(server?);

        let _ = io::copy_bidirectional(&mut client, &mut server).await;
        Ok(())
    }
}
impl<P> ProxyOutBoundDefaultMethods for P where P: ProxyOutBound + ?Sized {}

// 複製可能なoutboundの連鎖
pub type ProxyStack<'a> =
    Box<dyn ClonableIterator<Item = &'a dyn ProxyOutBound> + Send + Sync + 'a>;

/// `ProxyStack`の定義に使うための補助trait
pub trait ClonableIterator: Iterator + DynClone {}
impl<T: Iterator + DynClone> ClonableIterator for T {}
