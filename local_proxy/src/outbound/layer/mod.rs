mod fragment;
mod tls;

pub use fragment::Fragment;
pub use tls::TlsClient;

use super::{ProxyOutBound, ProxyOutBoundDefaultMethods};
use crate::{
    inbound::http::http_proxy::RequestConfig,
    outbound::ProxyStack,
    utils::{Body, SocketAddr},
    Connection, Error,
};

use async_trait::async_trait;
use hyper::{Request, Response};
use tokio::io::{AsyncRead, AsyncWrite};

/// ストリームをラップする層のtrait
#[async_trait]
pub trait Layer: Sync + Send {
    /// `stream`を受け取り, ラップして返す
    /// `addr`はTLSのSNIのように接続先情報必要なラッパーが使う
    async fn wrap<RW>(&self, stream: RW, addr: &SocketAddr) -> Result<Connection, Error>
    where
        RW: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// 平文httpのときに, この層を素通しして次段のhttp_proxyメソッドに処理を任せて良いか
    /// デフォルト実装としてfalse(素通ししない)を返すだけの実装を提供する
    /// HTTPには加工が必要ないことがわかっている場合はtrueを返すことで, 無駄な加工を避けることができる
    fn is_http_passthrough(&self) -> bool {
        false
    }
}

/// すべてのLayer実装に対するProxyOutBoundの一括実装
/// これにより全てのLayerはプロキシスタックの1段として組み込める
#[async_trait]
impl<L> ProxyOutBound for L
where
    L: Layer,
{
    /// スタックの次段に接続させ, 返ってきた接続を自身でラップする
    /// 次段が無い場合は失敗する
    async fn connect(
        &self,
        mut proxies: ProxyStack<'_>,
        addr: &SocketAddr,
    ) -> Result<Connection, Error> {
        let server = proxies.next().ok_or("")?.connect(proxies, addr).await?;
        self.wrap(server, addr).await
    }

    /// 平文HTTPかつhttp_passthroughなラッパーの場合は, 自身は何も処理せず次段のhttp_proxyメソッドに処理を委譲する
    /// それ以外の場合は既定実装の`ProxyOutBoundDefaultMethods::http_proxy_`を使うことで, 自身がラップした接続でHTTPを処理する
    async fn http_proxy(
        &self,
        mut proxies: ProxyStack<'_>,
        scheme: &str,
        req_conf: &RequestConfig,
        request: Request<Body>,
    ) -> Result<Response<Body>, Error> {
        if self.is_http_passthrough() && scheme == "http" {
            proxies
                .next()
                .ok_or("")?
                .http_proxy(proxies, scheme, req_conf, request)
                .await
        } else {
            self.http_proxy_(proxies, scheme, req_conf, request).await
        }
    }
}
