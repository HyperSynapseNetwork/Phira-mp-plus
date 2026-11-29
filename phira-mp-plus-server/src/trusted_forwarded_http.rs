//! Trusted-forwarded-for compatibility middleware (not PROXY v1/v2).
//!
//! On the dedicated trusted-proxy listener we accept `X-Forwarded-For` headers
//! set by a reverse proxy (HAProxy, Nginx) and inject the real client IP
//! into request extensions via [`RealClientIp`].  Direct ports skip this.
//!
//! # Architecture
//! - **Direct port** (default 12346 / `--port`): No middleware — the TCP
//!   peer address is authoritative.
//! - **Trusted proxy port** (default 0 / `--trusted-forwarded-http-port`, e.g. 12344): The
//!   [`TrustForwardedForLayer`] is applied so that `X-Forwarded-For` headers
//!   from the reverse proxy are trusted.

use std::net::IpAddr;

type Request<B> = axum::http::Request<B>;
type Response<B> = axum::http::Response<B>;

/// Extension key injected into requests that arrived via the trusted proxy port.
///
/// Read this from `req.extensions().get::<RealClientIp>()` in handlers
/// that need the original client IP behind a reverse proxy.
#[derive(Debug, Clone, Copy)]
pub struct RealClientIp(pub IpAddr);

/// Tower layer that trusts `X-Forwarded-For` headers and injects
/// [`RealClientIp`] into request extensions.
///
/// Only apply this layer on a listener reachable exclusively through a trusted proxy.
#[derive(Clone)]
pub struct TrustForwardedForLayer {
    /// CIDRs of the reverse proxies allowed to set X-Forwarded-For. Without an
    /// allowlist the header is ignored (fail-closed).
    allow_cidr: Option<String>,
}

impl TrustForwardedForLayer {
    pub fn new(allow_cidr: Option<String>) -> Self {
        Self { allow_cidr }
    }
}

impl<S> tower::Layer<S> for TrustForwardedForLayer {
    type Service = TrustForwardedFor<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TrustForwardedFor {
            inner,
            allow_cidr: self.allow_cidr.clone(),
        }
    }
}

/// Tower service wrapping [`TrustForwardedForLayer`].
#[derive(Clone)]
pub struct TrustForwardedFor<S> {
    inner: S,
    allow_cidr: Option<String>,
}

impl<S, ReqBody, ResBody> tower::Service<Request<ReqBody>> for TrustForwardedFor<S>
where
    S: tower::Service<Request<ReqBody>, Response = Response<ResBody>>,
    S::Future: Send + 'static,
    ReqBody: Send + 'static,
    ResBody: Default + Send + 'static,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Self::Response, Self::Error>> + Send>,
    >;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        tower::Service::poll_ready(&mut self.inner, cx)
    }

    fn call(&mut self, mut req: Request<ReqBody>) -> Self::Future {
        // Only trust X-Forwarded-For when the TCP peer is itself a configured
        // trusted proxy. Without an allowlist the header is ignored.
        let peer = req
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|info| info.0.ip());
        let trusted = |ip: &IpAddr| {
            self.allow_cidr
                .as_deref()
                .is_some_and(|cidr| crate::server::proxy_protocol::ip_matches_any_cidr(ip, cidr))
        };
        let peer_trusted = peer.as_ref().is_some_and(trusted);
        if peer_trusted {
            if let Some(value) = req.headers().get("x-forwarded-for") {
                if let Ok(header_str) = value.to_str() {
                    // X-Forwarded-For appends hops left-to-right. Walk from the
                    // nearest proxy to the left, skipping trusted proxies; the
                    // first untrusted address is the real client.
                    let hops: Vec<IpAddr> = header_str
                        .split(',')
                        .filter_map(|part| part.trim().parse::<IpAddr>().ok())
                        .collect();
                    let real = hops
                        .iter()
                        .rev()
                        .find(|ip| !trusted(*ip))
                        .or_else(|| hops.first());
                    if let Some(ip) = real {
                        req.extensions_mut().insert(RealClientIp(*ip));
                    }
                }
            }
        }

        let fut = self.inner.call(req);
        Box::pin(async move { fut.await })
    }
}
