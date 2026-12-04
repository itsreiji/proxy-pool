use std::time::Duration;

use http_body_util::BodyExt;
use hyper::{
    Request, Response, StatusCode,
    body::Incoming,
    header::{self, HeaderMap, HeaderName},
};
use tokio::time::timeout;

use crate::server::{ProxyBody, ProxyState, text_response};

pub(crate) async fn handle(req: Request<Incoming>, state: &ProxyState) -> Response<ProxyBody> {
    if !matches!(req.uri().scheme_str(), Some("http" | "https")) {
        return text_response(StatusCode::BAD_REQUEST, "unsupported URI scheme\n");
    }

    let (mut parts, body) = req.into_parts();
    strip_hop_by_hop(&mut parts.headers);
    let req = Request::from_parts(parts, body);

    let connect_timeout = Duration::from_millis(state.cfg.connect_timeout_ms);
    match timeout(connect_timeout, state.client.request(req)).await {
        Ok(Ok(response)) => response.map(|body| body.boxed()),
        Ok(Err(error)) => {
            tracing::debug!(%error, "upstream request failed");
            text_response(StatusCode::BAD_GATEWAY, "bad gateway\n")
        }
        Err(_) => text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n"),
    }
}

fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|token| token.trim().parse().ok())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for name in [
        header::PROXY_AUTHORIZATION,
        header::CONNECTION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
    ] {
        headers.remove(name);
    }
    headers.remove("proxy-connection");
    headers.remove("keep-alive");
}
