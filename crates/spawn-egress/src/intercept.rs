use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use http::header::{CONNECTION, HOST, HeaderName, UPGRADE};
use http::uri::{Authority, Scheme};
use http::{HeaderValue, Request, Response, StatusCode, Uri, Version};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite, copy_bidirectional};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::secrets::{Secret, inject};
use crate::sniff::request_host_is;
use crate::tls::Ca;

pub type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;
pub type Dialer = Arc<
    dyn Fn(String, u16) -> Pin<Box<dyn Future<Output = Result<TcpStream>> + Send>> + Send + Sync,
>;

#[derive(Clone, Debug)]
pub struct RequestReport {
    pub host: String,
    pub method: String,
    pub status: Option<u16>,
    pub secrets: Vec<(String, u32)>,
    pub refused: Option<&'static str>,
}

pub type RequestReporter = Arc<dyn Fn(RequestReport) + Send + Sync>;
pub type SecretsLookup = Arc<dyn Fn(&str) -> Vec<(Arc<Secret>, String)> + Send + Sync>;

pub struct InterceptContext {
    pub sandbox: String,
    pub ca: Arc<Ca>,
    pub client: Arc<ClientConfig>,
    pub http1_client: Arc<ClientConfig>,
    pub dial: Dialer,
    pub secrets: SecretsLookup,
    pub report: RequestReporter,
}

pub async fn serve<S>(ctx: Arc<InterceptContext>, stream: S, host: &str, port: u16) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let config = ctx.ca.server_config(host)?;
    let client = TlsAcceptor::from(config)
        .accept(stream)
        .await
        .context("TLS from the sandbox")?;
    let is_h2 = client.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
    let upstream = Arc::new(Mutex::new(Upstream {
        host: host.to_owned(),
        port,
        client: Arc::clone(&ctx.client),
        dial: Arc::clone(&ctx.dial),
        h2: None,
        h2_task: None,
        h1_pool: Vec::new(),
    }));
    let host_owned = host.to_owned();
    let service = service_fn(move |req| {
        forward(
            Arc::clone(&ctx),
            Arc::clone(&upstream),
            host_owned.clone(),
            port,
            req,
        )
    });
    if is_h2 {
        hyper::server::conn::http2::Builder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(client), service)
            .await
            .context("HTTP/2 from the sandbox")
    } else {
        hyper::server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(client), service)
            .with_upgrades()
            .await
            .context("HTTP from the sandbox")
    }
}

async fn forward(
    ctx: Arc<InterceptContext>,
    upstream: Arc<Mutex<Upstream>>,
    host: String,
    port: u16,
    mut req: Request<Incoming>,
) -> Result<Response<Incoming>, BoxError> {
    if !request_host_is(req.uri(), req.headers(), &host) {
        const REASON: &str = "Host does not match the TLS name";
        eprintln!(
            "egress: sandbox={} host={host} request={} verdict=deny reason={REASON:?}",
            ctx.sandbox,
            req.method(),
        );
        (ctx.report)(RequestReport {
            host,
            method: req.method().to_string(),
            status: None,
            secrets: Vec::new(),
            refused: Some(REASON),
        });
        return Err(BoxError::from(REASON));
    }
    let secrets = (ctx.secrets)(&host);
    let pairs: Vec<_> = secrets
        .iter()
        .map(|(secret, placeholder)| (Arc::clone(secret), placeholder.as_str()))
        .collect();
    let used = inject(req.headers_mut(), &pairs);
    let method = req.method().clone();
    let is_upgrade = req.headers().contains_key(UPGRADE);

    let response = if is_upgrade {
        forward_upgrade(&ctx, &host, port, req).await
    } else {
        forward_standard(&upstream, &host, req).await
    };

    let status = response.as_ref().ok().map(|r| r.status().as_u16());
    let names: Vec<_> = used
        .iter()
        .map(|(name, v)| format!("{name}@v{v}"))
        .collect();
    eprintln!(
        "egress: sandbox={} host={host} request={method} status={} secrets={}",
        ctx.sandbox,
        status.map_or_else(|| "error".to_owned(), |s| s.to_string()),
        if names.is_empty() {
            "-".to_owned()
        } else {
            names.join(",")
        },
    );
    (ctx.report)(RequestReport {
        host,
        method: method.to_string(),
        status,
        secrets: used,
        refused: None,
    });
    response
}

async fn forward_upgrade(
    ctx: &InterceptContext,
    host: &str,
    port: u16,
    mut req: Request<Incoming>,
) -> Result<Response<Incoming>, BoxError> {
    prepare_http1_request(&mut req, host)?;
    let client_upgrade = hyper::upgrade::on(&mut req);

    let tcp = (ctx.dial)(host.to_owned(), port)
        .await
        .map_err(BoxError::from)?;
    let name = ServerName::try_from(host.to_owned()).map_err(BoxError::from)?;
    let tls = TlsConnector::from(Arc::clone(&ctx.http1_client))
        .connect(name, tcp)
        .await
        .with_context(|| format!("TLS to {host}"))
        .map_err(BoxError::from)?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .map_err(BoxError::from)?;
    tokio::spawn(async move {
        let _ = connection.with_upgrades().await;
    });

    let mut resp = sender.send_request(req).await.map_err(BoxError::from)?;
    if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        let upstream_upgrade = hyper::upgrade::on(&mut resp);
        tokio::spawn(async move {
            let Ok(client_io) = client_upgrade.await else {
                return;
            };
            let Ok(upstream_io) = upstream_upgrade.await else {
                return;
            };
            let mut client_io = TokioIo::new(client_io);
            let mut upstream_io = TokioIo::new(upstream_io);
            let _ = copy_bidirectional(&mut client_io, &mut upstream_io).await;
        });
    }
    Ok(resp)
}

async fn forward_standard(
    upstream: &Arc<Mutex<Upstream>>,
    host: &str,
    mut req: Request<Incoming>,
) -> Result<Response<Incoming>, BoxError> {
    let sender = {
        let mut guard = upstream.lock().await;
        guard.acquire().await.map_err(BoxError::from)?
    };
    match sender {
        UpstreamSender::Http2(mut h2) => {
            prepare_http2_request(&mut req, host)?;
            h2.send_request(req).await.map_err(BoxError::from)
        }
        UpstreamSender::Http1(mut h1) => {
            prepare_http1_request(&mut req, host)?;
            let resp = h1.send_request(req).await.map_err(BoxError::from)?;
            if h1.is_ready() {
                upstream.lock().await.release_http1(h1);
            }
            Ok(resp)
        }
    }
}

fn prepare_http1_request(req: &mut Request<Incoming>, host: &str) -> Result<(), BoxError> {
    *req.version_mut() = Version::HTTP_11;
    if !req.headers().contains_key(HOST) {
        let value = HeaderValue::from_str(host).map_err(BoxError::from)?;
        req.headers_mut().insert(HOST, value);
    }
    if req.uri().authority().is_some() {
        let path_and_query = req.uri().path_and_query().map_or("/", |pq| pq.as_str());
        *req.uri_mut() = path_and_query.parse::<Uri>().map_err(BoxError::from)?;
    }
    Ok(())
}

fn prepare_http2_request(req: &mut Request<Incoming>, host: &str) -> Result<(), BoxError> {
    *req.version_mut() = Version::HTTP_2;
    let authority: Authority = req
        .headers()
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse().ok())
        .or_else(|| req.uri().authority().cloned())
        .unwrap_or_else(|| host.parse().expect("validated host"));
    let mut parts = req.uri().clone().into_parts();
    parts.scheme = Some(Scheme::HTTPS);
    parts.authority = Some(authority);
    if parts.path_and_query.is_none() {
        parts.path_and_query = Some("/".parse().expect("root path"));
    }
    *req.uri_mut() = Uri::from_parts(parts).map_err(BoxError::from)?;
    req.headers_mut().remove(HOST);
    strip_hop_by_hop(req.headers_mut());
    Ok(())
}

fn strip_hop_by_hop(headers: &mut http::HeaderMap) {
    let extra: Vec<HeaderName> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in extra {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

enum UpstreamSender {
    Http1(hyper::client::conn::http1::SendRequest<Incoming>),
    Http2(hyper::client::conn::http2::SendRequest<Incoming>),
}

struct Upstream {
    host: String,
    port: u16,
    client: Arc<ClientConfig>,
    dial: Dialer,
    h2: Option<hyper::client::conn::http2::SendRequest<Incoming>>,
    h2_task: Option<JoinHandle<()>>,
    h1_pool: Vec<hyper::client::conn::http1::SendRequest<Incoming>>,
}

impl Upstream {
    async fn acquire(&mut self) -> Result<UpstreamSender> {
        if let Some(sender) = &mut self.h2 {
            if sender.ready().await.is_ok() {
                return Ok(UpstreamSender::Http2(sender.clone()));
            }
            self.h2 = None;
            if let Some(task) = self.h2_task.take() {
                task.abort();
            }
        }
        while let Some(mut sender) = self.h1_pool.pop() {
            if sender.ready().await.is_ok() {
                return Ok(UpstreamSender::Http1(sender));
            }
        }
        let tcp = (self.dial)(self.host.clone(), self.port).await?;
        let name = ServerName::try_from(self.host.clone())?;
        let tls = TlsConnector::from(Arc::clone(&self.client))
            .connect(name, tcp)
            .await
            .with_context(|| format!("TLS to {}", self.host))?;
        let is_h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2".as_slice());
        if is_h2 {
            let (sender, connection) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                    .await?;
            self.h2_task = Some(tokio::spawn(async move {
                let _ = connection.await;
            }));
            self.h2 = Some(sender.clone());
            Ok(UpstreamSender::Http2(sender))
        } else {
            let (sender, connection) =
                hyper::client::conn::http1::handshake(TokioIo::new(tls)).await?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            Ok(UpstreamSender::Http1(sender))
        }
    }

    fn release_http1(&mut self, sender: hyper::client::conn::http1::SendRequest<Incoming>) {
        if self.h1_pool.len() < 8 {
            self.h1_pool.push(sender);
        }
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        if let Some(task) = self.h2_task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use rustls::RootCertStore;
    use rustls::pki_types::pem::PemObject;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use crate::secrets::Kind;
    use crate::tls::{generate_ca, provider};

    const PH: &str = "sbx_ph_test_secret";

    fn trust_ca(ca: &Ca, alpn: Vec<Vec<u8>>) -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        let der = rustls::pki_types::CertificateDer::from_pem_slice(ca.cert_pem().as_bytes())
            .expect("ca der");
        roots.add(der).expect("add ca");
        let mut cfg = ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .expect("tls versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = alpn;
        Arc::new(cfg)
    }

    fn test_secret() -> Arc<Secret> {
        Arc::new(Secret {
            name: "api".into(),
            kind: Kind::HttpHeader,
            value: "sk-real-value".into(),
            hosts: vec!["api.example.test".into()],
            header: "Authorization".into(),
            format: "Bearer {value}".into(),
            username: String::new(),
            version: 1,
            inject_missing: false,
        })
    }

    fn build_ctx(ca: Arc<Ca>, upstream_addr: std::net::SocketAddr) -> Arc<InterceptContext> {
        let client = trust_ca(&ca, vec![b"h2".to_vec(), b"http/1.1".to_vec()]);
        let http1_client = trust_ca(&ca, vec![b"http/1.1".to_vec()]);
        let secret = test_secret();
        Arc::new(InterceptContext {
            sandbox: "sbx_test".into(),
            ca,
            client,
            http1_client,
            dial: Arc::new(move |_host, _port| {
                Box::pin(async move {
                    TcpStream::connect(upstream_addr)
                        .await
                        .context("connect test upstream")
                })
            }),
            secrets: Arc::new(move |_host| vec![(Arc::clone(&secret), PH.to_owned())]),
            report: Arc::new(|_| {}),
        })
    }

    #[tokio::test]
    async fn intercepts_http2_and_injects_secret() {
        let (cert, key) = generate_ca().expect("ca");
        let ca = Arc::new(Ca::load(&cert, &key).expect("load ca"));
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let upstream_addr = upstream_listener.local_addr().expect("addr");
        let upstream_ca = Arc::clone(&ca);

        tokio::spawn(async move {
            let (sock, _) = upstream_listener.accept().await.expect("accept");
            let tls =
                TlsAcceptor::from(upstream_ca.server_config("api.example.test").expect("cfg"))
                    .accept(sock)
                    .await
                    .expect("tls");
            assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
            let svc = service_fn(|req: Request<Incoming>| async move {
                let auth = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                Ok::<_, std::convert::Infallible>(Response::new(Full::new(Bytes::from(auth))))
            });
            let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(tls), svc)
                .await;
        });

        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        let ctx = build_ctx(Arc::clone(&ca), upstream_addr);
        tokio::spawn(async move {
            let _ = serve(ctx, server_end, "api.example.test", 443).await;
        });

        let client_tls_cfg = trust_ca(&ca, vec![b"h2".to_vec()]);
        let tls = TlsConnector::from(client_tls_cfg)
            .connect(
                ServerName::try_from("api.example.test".to_owned()).expect("name"),
                client_end,
            )
            .await
            .expect("client tls");
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
        let (mut sender, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .expect("h2 handshake");
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = Request::builder()
            .uri("https://api.example.test/v1/test")
            .header("authorization", format!("Bearer {PH}"))
            .body(Full::new(Bytes::new()))
            .expect("req");
        let resp = sender.send_request(req).await.expect("send");
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.expect("body").to_bytes();
        assert_eq!(&body[..], b"Bearer sk-real-value");
    }

    #[tokio::test]
    async fn intercepts_websocket_upgrade_and_tunnels_bytes() {
        let (cert, key) = generate_ca().expect("ca");
        let ca = Arc::new(Ca::load(&cert, &key).expect("load ca"));
        let upstream_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let upstream_addr = upstream_listener.local_addr().expect("addr");
        let upstream_ca = Arc::clone(&ca);

        tokio::spawn(async move {
            let (sock, _) = upstream_listener.accept().await.expect("accept");
            let tls =
                TlsAcceptor::from(upstream_ca.server_config("api.example.test").expect("cfg"))
                    .accept(sock)
                    .await
                    .expect("tls");
            let svc = service_fn(|mut req: Request<Incoming>| async move {
                let auth = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                assert_eq!(auth, "Bearer sk-real-value");
                let on_upgrade = hyper::upgrade::on(&mut req);
                tokio::spawn(async move {
                    let upgraded = on_upgrade.await.expect("upstream upgrade");
                    let mut io = TokioIo::new(upgraded);
                    let mut buf = [0u8; 5];
                    io.read_exact(&mut buf).await.expect("read");
                    assert_eq!(&buf, b"hello");
                    io.write_all(b"world").await.expect("write");
                    let _ = io.shutdown().await;
                });
                let resp = Response::builder()
                    .status(StatusCode::SWITCHING_PROTOCOLS)
                    .header(CONNECTION, "upgrade")
                    .header(UPGRADE, "websocket")
                    .body(Full::new(Bytes::new()))
                    .expect("resp");
                Ok::<_, std::convert::Infallible>(resp)
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(tls), svc)
                .with_upgrades()
                .await;
        });

        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        let ctx = build_ctx(Arc::clone(&ca), upstream_addr);
        tokio::spawn(async move {
            let _ = serve(ctx, server_end, "api.example.test", 443).await;
        });

        let client_tls_cfg = trust_ca(&ca, vec![b"http/1.1".to_vec()]);
        let tls = TlsConnector::from(client_tls_cfg)
            .connect(
                ServerName::try_from("api.example.test".to_owned()).expect("name"),
                client_end,
            )
            .await
            .expect("client tls");
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .expect("h1 handshake");
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });

        let req = Request::builder()
            .uri("/v1/realtime")
            .header(HOST, "api.example.test")
            .header(CONNECTION, "upgrade")
            .header(UPGRADE, "websocket")
            .header("authorization", format!("Bearer {PH}"))
            .body(Full::new(Bytes::new()))
            .expect("req");
        let mut resp = sender.send_request(req).await.expect("send");
        assert_eq!(resp.status(), StatusCode::SWITCHING_PROTOCOLS);
        let upgraded = hyper::upgrade::on(&mut resp).await.expect("client upgrade");
        let mut io = TokioIo::new(upgraded);
        io.write_all(b"hello").await.expect("write");
        let mut reply = [0u8; 5];
        io.read_exact(&mut reply).await.expect("read");
        assert_eq!(&reply, b"world");
    }
}
