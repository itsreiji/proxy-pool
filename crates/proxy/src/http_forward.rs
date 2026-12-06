use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use http_body_util::BodyExt;
use hyper::{
    Request, Response, StatusCode,
    body::{Body, Incoming},
    header::{self, HeaderMap, HeaderName},
};
use tokio::time::timeout;

use crate::{
    fetch::{CountingBody, FetchAttempt, connection_target},
    server::{ProxyBody, ProxyState, text_response},
};

pub(crate) async fn handle(req: Request<Incoming>, state: &ProxyState) -> Response<ProxyBody> {
    if !matches!(req.uri().scheme_str(), Some("http" | "https")) {
        return text_response(StatusCode::BAD_REQUEST, "unsupported URI scheme\n");
    }

    let connection = connection_target(req.uri()).and_then(|target| {
        state
            .shared
            .connections
            .register(state.peer.to_string(), state.listener.id(), target)
            .map(Arc::new)
    });
    let (mut parts, body) = req.into_parts();
    strip_hop_by_hop(&mut parts.headers);
    let attempt = FetchAttempt::new(
        state.shared.attempt(None, None),
        None,
        connection.clone(),
        body.size_hint().exact().is_some(),
    );
    let req = Request::from_parts(parts, CountingBody::upload(body, Arc::clone(&attempt)));

    let connect_timeout = Duration::from_millis(state.cfg.connect_timeout_ms);
    let started = Instant::now();
    match timeout(connect_timeout, state.client.request(req)).await {
        Ok(Ok(response)) => {
            attempt.success(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
            if let Some(connection) = &connection {
                connection.set_active();
            }
            response.map(|body| CountingBody::download(body, Arc::clone(&attempt)).boxed())
        }
        Ok(Err(error)) => {
            attempt.record_send_failure();
            attempt.failure();
            tracing::debug!(%error, "upstream request failed");
            text_response(StatusCode::BAD_GATEWAY, "bad gateway\n")
        }
        Err(_) => {
            attempt.record_send_failure();
            attempt.failure();
            text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n")
        }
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
