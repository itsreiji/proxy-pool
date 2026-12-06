//! Absolute-form fetch dispatch: explicit HTTPS through a bound pool.
//!
//! Bound HTTP targets are rejected without dialing anything: the approved
//! decision is HTTPS-only for the fetch relay, with no rewrite or direct
//! fallback. CONNECT stays a separate opaque tunnel path.

use std::{
    collections::HashMap,
    error::Error as StdError,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use http_body_util::{BodyExt, Empty, combinators::UnsyncBoxBody};
use hyper::{
    Request, Response, StatusCode,
    body::{Body, Bytes, Frame, Incoming, SizeHint},
    header::{self, HeaderMap, HeaderName},
};
use proxy_pool_core::{
    config::{EndpointConfig, PoolConfig},
    fetch::{FetchTarget, validate_method},
    pool::Resolution,
    strategy::SelectionKey,
};
use proxy_pool_transport::{
    Error as TransportError,
    fetch::{FetchRequest, SendError},
};
use tokio::{sync::OwnedSemaphorePermit, time::timeout};

use crate::{
    connect::{MAX_ATTEMPTS, setup_deadline},
    http_forward,
    observe::{ConnectionCounters, ConnectionHandle},
    pool::{AttemptCounters, PoolCapability, PoolRuntime},
    server::{ProxyBody, ProxyState, text_response},
};

type BoxError = Box<dyn StdError + Send + Sync>;
type RequestBody = UnsyncBoxBody<Bytes, BoxError>;

/// The single-use request body for one attempt.
///
/// The client body can be spent by a failed attempt, so a retry is only
/// possible when the original body was already empty; then an empty body is
/// used instead of cloning or rewinding anything.
fn request_body(incoming: Option<Incoming>) -> RequestBody {
    match incoming {
        Some(body) => body
            .map_err(|error| -> BoxError { Box::new(error) })
            .boxed_unsync(),
        None => Empty::<Bytes>::new()
            .map_err(|never| -> BoxError { match never {} })
            .boxed_unsync(),
    }
}

// Early response headers can leave the upload owned by the HTTP connection task.
pub(crate) struct FetchAttempt {
    traffic: AttemptCounters,
    bytes: ConnectionCounters,
    resolved: AtomicBool,
    send_failed: AtomicBool,
    _permit: Option<OwnedSemaphorePermit>,
    connection: Option<Arc<ConnectionHandle>>,
}

impl FetchAttempt {
    pub(crate) fn new(
        traffic: AttemptCounters,
        permit: Option<OwnedSemaphorePermit>,
        connection: Option<Arc<ConnectionHandle>>,
        known_upload: bool,
    ) -> Arc<Self> {
        traffic.begin();
        if known_upload {
            traffic.record_known_upload();
        }
        Arc::new(Self {
            traffic,
            bytes: ConnectionCounters::default(),
            resolved: AtomicBool::new(false),
            send_failed: AtomicBool::new(false),
            _permit: permit,
            connection,
        })
    }

    pub(crate) fn success(&self, latency_ms: u64) {
        if !self.resolved.swap(true, Ordering::Relaxed) {
            self.traffic.success(latency_ms);
        }
    }

    pub(crate) fn failure(&self) {
        if !self.resolved.swap(true, Ordering::Relaxed) {
            self.traffic.failure();
        }
    }

    pub(crate) fn record_send_failure(&self) {
        if !self.send_failed.swap(true, Ordering::Relaxed) {
            self.traffic.record_send_failure();
        }
    }
}

impl Drop for FetchAttempt {
    fn drop(&mut self) {
        if !self.resolved.load(Ordering::Relaxed) {
            self.record_send_failure();
            self.failure();
        }
        self.traffic.add_upload(self.bytes.up());
        self.traffic.add_download(self.bytes.down());
        self.traffic.end();
    }
}

pub(crate) struct CountingBody<B: Body<Data = Bytes>> {
    inner: Option<B>,
    attempt: Option<Arc<FetchAttempt>>,
    download: bool,
}

impl<B: Body<Data = Bytes>> CountingBody<B> {
    pub(crate) fn upload(inner: B, attempt: Arc<FetchAttempt>) -> Self {
        Self::new(inner, attempt, false)
    }

    pub(crate) fn download(inner: B, attempt: Arc<FetchAttempt>) -> Self {
        Self::new(inner, attempt, true)
    }

    fn new(inner: B, attempt: Arc<FetchAttempt>, download: bool) -> Self {
        let mut body = Self {
            inner: Some(inner),
            attempt: Some(attempt),
            download,
        };
        // HTTP may skip polling an already-empty body entirely.
        if body.inner.as_ref().is_some_and(Body::is_end_stream) {
            body.finish(false);
        }
        body
    }

    fn finish(&mut self, error: bool) {
        if let Some(attempt) = self.attempt.take() {
            if self.download {
                if error {
                    attempt.traffic.record_download_error();
                } else {
                    attempt.traffic.record_complete_download();
                }
            } else if error {
                attempt.record_send_failure();
            }
            drop(self.inner.take());
        }
    }
}

impl<B: Body<Data = Bytes>> Drop for CountingBody<B> {
    fn drop(&mut self) {
        if let Some(attempt) = self.attempt.take() {
            if self.download {
                if self.inner.as_ref().is_some_and(Body::is_end_stream) {
                    attempt.traffic.record_complete_download();
                } else {
                    attempt.traffic.record_cancelled_download();
                }
            }
            drop(self.inner.take());
        }
    }
}

impl<B: Body<Data = Bytes> + Unpin> Body for CountingBody<B> {
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let Some(inner) = this.inner.as_mut() else {
            return Poll::Ready(None);
        };
        let result = Pin::new(inner).poll_frame(cx);
        match &result {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    let bytes = data.len() as u64;
                    if let Some(attempt) = &this.attempt {
                        if this.download {
                            attempt.bytes.add_down(bytes);
                            if let Some(connection) = &attempt.connection {
                                connection.counters().add_down(bytes);
                            }
                        } else {
                            attempt.bytes.add_up(bytes);
                            if let Some(connection) = &attempt.connection {
                                connection.counters().add_up(bytes);
                            }
                        }
                    }
                }
                if frame.is_trailers() || this.inner.as_ref().is_some_and(Body::is_end_stream) {
                    this.finish(false);
                }
            }
            Poll::Ready(Some(Err(_))) => this.finish(true),
            Poll::Ready(None) => this.finish(false),
            Poll::Pending => {}
        }
        result
    }

    fn is_end_stream(&self) -> bool {
        self.inner.as_ref().is_none_or(Body::is_end_stream)
    }

    fn size_hint(&self) -> SizeHint {
        self.inner
            .as_ref()
            .map_or_else(|| SizeHint::with_exact(0), Body::size_hint)
    }
}

pub(crate) fn connection_target(uri: &hyper::Uri) -> Option<String> {
    let authority = uri.authority()?;
    let host = authority.host();
    let port = if authority.as_str().rsplit('@').next()? == host {
        match uri.scheme_str()? {
            "http" => 80,
            "https" => 443,
            _ => return None,
        }
    } else {
        authority.port_u16()?
    };
    if host.is_empty() || port == 0 {
        return None;
    }
    Some(format!("{host}:{port}"))
}

pub(crate) async fn handle(req: Request<Incoming>, state: ProxyState) -> Response<ProxyBody> {
    // The endpoint deadline starts at admission, so permit waiting is inside it.
    let admission = Instant::now();
    let Some(pools) = state.pools.clone() else {
        return http_forward::handle(req, &state).await;
    };
    match pools.registry.resolve(state.listener.id()) {
        Resolution::Legacy => http_forward::handle(req, &state).await,
        Resolution::Unbound => {
            tracing::debug!("absolute-form request has no usable pool");
            text_response(StatusCode::BAD_GATEWAY, "fetch relay is not available\n")
        }
        Resolution::Bound(pool) => handle_bound(req, &state, &pools, pool, admission).await,
    }
}

/// Parses an explicit HTTPS absolute-form target.
///
/// A bound HTTP target is a deliberate 502 with no dial and no rewrite.
fn fetch_target(req: &Request<Incoming>) -> Result<FetchTarget, Response<ProxyBody>> {
    let uri = req.uri();
    match uri.scheme_str() {
        Some("https") => {}
        Some("http") => {
            return Err(text_response(
                StatusCode::BAD_GATEWAY,
                "fetch relay is not available\n",
            ));
        }
        _ => {
            return Err(text_response(
                StatusCode::BAD_REQUEST,
                "unsupported URI scheme\n",
            ));
        }
    }
    let Some(authority) = uri.authority() else {
        return Err(text_response(
            StatusCode::BAD_REQUEST,
            "absolute-form request required (configure this as an HTTP proxy)\n",
        ));
    };
    let origin = format!("https://{}", authority.as_str());
    let path = uri.path_and_query().map_or("/", |path| path.as_str());
    FetchTarget::from_wire(&[&origin], &[path])
        .map_err(|_| text_response(StatusCode::BAD_REQUEST, "invalid fetch destination\n"))
}

fn has_upgrade(headers: &HeaderMap) -> bool {
    if headers.contains_key(header::UPGRADE) {
        return true;
    }
    headers.get_all(header::CONNECTION).iter().any(|value| {
        value.to_str().is_ok_and(|tokens| {
            tokens
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
        })
    })
}

/// The absolute request deadline for an attempt.
///
/// The first attempted endpoint anchors it at admission. A later endpoint
/// never replaces or extends it, even when its own `timeout_ms` is larger.
fn anchor_deadline(
    admission: Instant,
    anchored: Option<Instant>,
    endpoint: &EndpointConfig,
) -> Option<Instant> {
    match anchored {
        Some(deadline) => Some(deadline),
        None => admission.checked_add(Duration::from_millis(endpoint.timeout_ms)),
    }
}

async fn handle_bound(
    req: Request<Incoming>,
    state: &ProxyState,
    pools: &Arc<PoolRuntime>,
    pool: &PoolConfig,
    admission: Instant,
) -> Response<ProxyBody> {
    let target = match fetch_target(&req) {
        Ok(target) => target,
        Err(response) => return response,
    };
    if validate_method(req.method().as_str(), has_upgrade(req.headers())).is_err() {
        return text_response(StatusCode::BAD_REQUEST, "unsupported fetch method\n");
    }
    let connection = connection_target(req.uri()).and_then(|target| {
        state
            .shared
            .connections
            .register(state.peer.to_string(), state.listener.id(), target)
            .map(Arc::new)
    });

    let candidates = pools.eligible(pool, PoolCapability::Fetch(&target));
    if candidates.is_empty() {
        tracing::debug!(pool = %pool.name, "fetch has no eligible endpoint");
        return text_response(StatusCode::BAD_GATEWAY, "fetch relay is not available\n");
    }

    // Setup, including permit waiting, also shares the connect budget.
    let Some(setup_deadline) = setup_deadline(
        admission,
        Duration::from_millis(state.cfg.connect_timeout_ms),
    ) else {
        return text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n");
    };

    let peer = state.peer.to_string();
    let origin = target.origin().to_string();
    let (parts, incoming) = req.into_parts();
    let method = parts.method;
    let headers = parts.headers;
    // A non-empty body cannot be replayed after an attempt consumed it.
    let retryable = incoming.is_end_stream();
    let known_upload = incoming.size_hint().exact().is_some();
    let mut body = Some(incoming);
    let mut tries: HashMap<String, u32> = HashMap::new();
    let mut anchored: Option<Instant> = None;
    let mut last_timed_out = false;

    loop {
        let attempted: usize = tries.values().map(|count| *count as usize).sum();
        if attempted >= MAX_ATTEMPTS {
            break;
        }
        let available: Vec<_> = candidates
            .iter()
            .filter(|(endpoint, _)| {
                tries.get(&endpoint.id).copied().unwrap_or(0)
                    < endpoint.max_retries.saturating_add(1)
            })
            .copied()
            .collect();
        if available.is_empty() {
            break;
        }

        let key = SelectionKey {
            target: &origin,
            client: &peer,
        };
        let Some(index) = pools.select(pool, &available, &key, Instant::now()) else {
            break;
        };
        let (endpoint, _member) = available[index];

        let Some(deadline) = anchor_deadline(admission, anchored, endpoint) else {
            last_timed_out = true;
            break;
        };
        anchored = Some(deadline);

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            last_timed_out = true;
            break;
        }
        let Some(semaphore) = pools.permit(&endpoint.id) else {
            *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
            continue;
        };
        // Waiting for the endpoint permit is setup too, so the shared connect
        // budget bounds it as well as the absolute endpoint deadline.
        let now = Instant::now();
        let wait = deadline
            .saturating_duration_since(now)
            .min(setup_deadline.saturating_duration_since(now));
        if wait.is_zero() {
            last_timed_out = true;
            break;
        }
        let permit = match timeout(wait, semaphore.acquire_owned()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => {
                *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
                continue;
            }
            Err(_) => {
                last_timed_out = true;
                break;
            }
        };

        // The endpoint cap and the remaining absolute deadline both apply;
        // setup is additionally bounded by what is left of the connect budget.
        let remaining = deadline.saturating_duration_since(Instant::now());
        let attempt_budget = remaining.min(Duration::from_millis(endpoint.timeout_ms));
        let setup_remaining = setup_deadline.saturating_duration_since(Instant::now());
        let setup_budget = setup_remaining.min(attempt_budget);
        if attempt_budget.is_zero() || setup_budget.is_zero() {
            last_timed_out = true;
            drop(permit);
            break;
        }

        if let Some(connection) = &connection {
            connection.set_route(Some(pool.id.clone()), Some(endpoint.id.clone()));
        }
        let attempt = FetchAttempt::new(
            state
                .shared
                .attempt(pools.stats(&endpoint.id), Some(&pool.id)),
            Some(permit),
            connection.clone(),
            known_upload,
        );
        let client = match pools.fetch_client(endpoint, attempt_budget) {
            Ok(client) => client,
            Err(error) => {
                tracing::debug!(endpoint = %endpoint.id, %error, "fetch client setup failed");
                attempt.failure();
                *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
                continue;
            }
        };
        tracing::debug!(
            pool = %pool.name,
            endpoint = %endpoint.id,
            transport = "fetch",
            origin = %origin,
            "fetch"
        );
        let started = Instant::now();
        let sent = timeout(
            setup_budget,
            client.send(FetchRequest::new(
                method.clone(),
                target.clone(),
                headers.clone(),
                CountingBody::upload(request_body(body.take()), Arc::clone(&attempt)),
            )),
        )
        .await;

        match sent {
            Ok(Ok(response)) => {
                let latency = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                attempt.success(latency);
                if let Some(connection) = &connection {
                    connection.set_active();
                }
                let status = response.status;
                let mut headers = response.headers;
                filter_response_headers(&mut headers);
                let body = CountingBody::download(response.body, Arc::clone(&attempt));
                let mut result = Response::new(body.boxed());
                *result.status_mut() = status;
                *result.headers_mut() = headers;
                return result;
            }
            Ok(Err(error)) => {
                let timed_out = matches!(
                    &error,
                    SendError::PreDispatch(TransportError::Timeout)
                        | SendError::Terminal(TransportError::Timeout)
                );
                let retry = retryable && matches!(error, SendError::PreDispatch(_));
                attempt.record_send_failure();
                attempt.failure();
                *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
                tracing::debug!(origin = %origin, endpoint = %endpoint.id, %error, "fetch attempt failed");
                last_timed_out = timed_out;
                if retry {
                    continue;
                }
                return if timed_out {
                    text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n")
                } else {
                    text_response(StatusCode::BAD_GATEWAY, "bad gateway\n")
                };
            }
            Err(_) => {
                attempt.record_send_failure();
                attempt.failure();
                *tries.entry(endpoint.id.clone()).or_insert(0) += 1;
                last_timed_out = true;
                break;
            }
        }
    }

    if last_timed_out {
        text_response(StatusCode::GATEWAY_TIMEOUT, "gateway timeout\n")
    } else {
        text_response(StatusCode::BAD_GATEWAY, "bad gateway\n")
    }
}

/// Removes hop-by-hop, proxy and relay-internal response fields before the
/// origin response is written back to the client.
fn filter_response_headers(headers: &mut HeaderMap) {
    let mut nominated = Vec::new();
    for value in headers.get_all(header::CONNECTION) {
        if let Ok(value) = value.to_str() {
            nominated.extend(
                value
                    .split(',')
                    .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok()),
            );
        }
    }
    for name in nominated {
        headers.remove(name);
    }
    let reserved: Vec<HeaderName> = headers
        .keys()
        .filter(|name| name.as_str().starts_with("x-relay-"))
        .cloned()
        .collect();
    for name in reserved {
        headers.remove(name);
    }
    for name in [
        header::CONNECTION,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
    ] {
        headers.remove(name);
    }
    headers.remove("keep-alive");
    headers.remove("proxy-connection");
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        io,
        pin::Pin,
        sync::Arc,
        task::{Context, Poll},
        time::{Duration, Instant},
    };

    use http_body_util::{BodyExt, Empty, Full};
    use hyper::{
        HeaderMap,
        body::{Body, Bytes, Frame, SizeHint},
    };
    use proxy_pool_core::{
        config::{Config, EndpointConfig},
        stats::TrafficSnapshot,
    };
    use tokio::sync::Semaphore;

    use crate::pool::SharedRuntime;

    use super::{CountingBody, FetchAttempt, anchor_deadline, connection_target};

    #[test]
    fn connection_targets_are_valid_host_ports_without_uri_secrets() {
        for (index, (uri, expected)) in [
            ("http://example.test/path?hidden=1", Some("example.test:80")),
            ("https://example.test/", Some("example.test:443")),
            (
                "https://operator:fixture-only@example.test:8443/private",
                Some("example.test:8443"),
            ),
            ("http://[::1]:8080/", Some("[::1]:8080")),
            ("http://example.test:invalid/", None),
            ("http://example.test:99999/", None),
            ("http://example.test:0/", None),
        ]
        .into_iter()
        .enumerate()
        {
            let uri = uri.parse().expect("fixture URI syntax");
            assert!(
                connection_target(&uri).as_deref() == expected,
                "target case {index}"
            );
        }
    }

    struct Frames {
        frames: VecDeque<Result<Frame<Bytes>, io::Error>>,
        hint: SizeHint,
    }

    impl Frames {
        fn new(frames: impl IntoIterator<Item = Result<Frame<Bytes>, io::Error>>) -> Self {
            Self {
                frames: frames.into_iter().collect(),
                hint: SizeHint::default(),
            }
        }
    }

    impl Body for Frames {
        type Data = Bytes;
        type Error = io::Error;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
            Poll::Ready(self.frames.pop_front())
        }

        fn size_hint(&self) -> SizeHint {
            self.hint
        }
    }

    fn attempt(shared: &SharedRuntime, known: bool) -> Arc<FetchAttempt> {
        FetchAttempt::new(
            shared.attempt(
                Some(shared.stats.get_or_create("ep_fetch")),
                Some("pool_fetch"),
            ),
            None,
            None,
            known,
        )
    }

    fn assert_rows(shared: &SharedRuntime, expected: TrafficSnapshot) {
        assert_eq!(shared.overall.snapshot(), expected);
        assert_eq!(shared.pool_counters("pool_fetch").snapshot(), expected);
        assert_eq!(
            shared.stats.get("ep_fetch").unwrap().traffic().snapshot(),
            expected
        );
        assert_eq!(shared.direct.snapshot(), TrafficSnapshot::default());
        assert_eq!(shared.stats.get("ep_fetch").unwrap().in_flight(), 0);
    }

    #[tokio::test]
    async fn a_fully_read_response_records_a_complete_download() {
        let shared = SharedRuntime::from_config(&Config::default());
        let attempt = attempt(&shared, true);
        attempt.success(1);
        let body = CountingBody::download(Full::new(Bytes::from_static(b"abcd")), attempt);
        assert_eq!(body.collect().await.unwrap().to_bytes(), "abcd");
        assert_rows(
            &shared,
            TrafficSnapshot {
                attempts: 1,
                successes: 1,
                known_upload_attempts: 1,
                download_bytes: 4,
                complete_download_attempts: 1,
                ..TrafficSnapshot::default()
            },
        );
    }

    #[tokio::test]
    async fn dropping_a_response_early_records_a_cancelled_download() {
        let shared = SharedRuntime::from_config(&Config::default());
        let attempt = attempt(&shared, false);
        attempt.success(1);
        let mut body = CountingBody::download(
            Frames::new([
                Ok(Frame::data(Bytes::from_static(b"abc"))),
                Ok(Frame::data(Bytes::from_static(b"defgh"))),
            ]),
            attempt,
        );
        assert_eq!(
            body.frame().await.unwrap().unwrap().into_data().unwrap(),
            "abc"
        );
        assert!(!body.is_end_stream());
        drop(body);
        assert_rows(
            &shared,
            TrafficSnapshot {
                attempts: 1,
                successes: 1,
                download_bytes: 3,
                cancelled_downloads: 1,
                ..TrafficSnapshot::default()
            },
        );
    }

    #[tokio::test]
    async fn a_download_error_is_not_also_cancelled_or_complete() {
        let shared = SharedRuntime::from_config(&Config::default());
        let attempt = attempt(&shared, false);
        attempt.success(1);
        let mut body = CountingBody::download(
            Frames::new([
                Ok(Frame::data(Bytes::from_static(b"abc"))),
                Err(io::Error::other("fixture body error")),
            ]),
            attempt,
        );
        body.frame().await.unwrap().unwrap();
        assert!(body.frame().await.unwrap().is_err());
        assert!(body.is_end_stream());
        assert!(body.frame().await.is_none());
        drop(body);
        assert_rows(
            &shared,
            TrafficSnapshot {
                attempts: 1,
                successes: 1,
                download_bytes: 3,
                download_errors: 1,
                ..TrafficSnapshot::default()
            },
        );
    }

    #[tokio::test]
    async fn trailers_are_not_download_payload() {
        let shared = SharedRuntime::from_config(&Config::default());
        let attempt = attempt(&shared, false);
        attempt.success(1);
        let mut trailers = HeaderMap::new();
        trailers.insert("x-fixture", "not payload".parse().unwrap());
        let body = CountingBody::download(
            Frames::new([
                Ok(Frame::data(Bytes::from_static(b"abc"))),
                Ok(Frame::trailers(trailers)),
            ]),
            attempt,
        );
        assert_eq!(body.collect().await.unwrap().to_bytes(), "abc");
        assert_rows(
            &shared,
            TrafficSnapshot {
                attempts: 1,
                successes: 1,
                download_bytes: 3,
                complete_download_attempts: 1,
                ..TrafficSnapshot::default()
            },
        );
    }

    #[tokio::test]
    async fn a_terminal_trailer_frame_completes_without_an_extra_eof_poll() {
        let shared = SharedRuntime::from_config(&Config::default());
        let attempt = attempt(&shared, false);
        attempt.success(1);
        let mut body = CountingBody::download(
            Frames::new([
                Ok(Frame::data(Bytes::from_static(b"abc"))),
                Ok(Frame::trailers(HeaderMap::new())),
            ]),
            attempt,
        );
        body.frame().await.unwrap().unwrap();
        assert!(body.frame().await.unwrap().unwrap().is_trailers());
        assert!(body.is_end_stream());
        assert_rows(
            &shared,
            TrafficSnapshot {
                attempts: 1,
                successes: 1,
                download_bytes: 3,
                complete_download_attempts: 1,
                ..TrafficSnapshot::default()
            },
        );
    }

    #[test]
    fn an_empty_end_stream_finishes_without_a_poll() {
        let shared = SharedRuntime::from_config(&Config::default());
        let attempt = attempt(&shared, true);
        attempt.success(1);
        let body = CountingBody::download(Empty::<Bytes>::new(), attempt);
        assert!(body.is_end_stream());
        assert_eq!(body.size_hint().exact(), Some(0));
        assert_rows(
            &shared,
            TrafficSnapshot {
                attempts: 1,
                successes: 1,
                known_upload_attempts: 1,
                complete_download_attempts: 1,
                ..TrafficSnapshot::default()
            },
        );
        drop(body);
        assert_eq!(shared.overall.snapshot().complete_download_attempts, 1);
    }

    #[tokio::test]
    async fn the_last_data_frame_finishes_without_an_extra_eof_poll() {
        let shared = SharedRuntime::from_config(&Config::default());
        let attempt = attempt(&shared, false);
        attempt.success(1);
        let mut body = CountingBody::download(Full::new(Bytes::from_static(b"abc")), attempt);
        assert_eq!(body.size_hint().exact(), Some(3));
        assert!(!body.is_end_stream());
        body.frame().await.unwrap().unwrap();
        assert!(body.is_end_stream());
        assert_eq!(body.size_hint().exact(), Some(0));
        assert_rows(
            &shared,
            TrafficSnapshot {
                attempts: 1,
                successes: 1,
                download_bytes: 3,
                complete_download_attempts: 1,
                ..TrafficSnapshot::default()
            },
        );
    }

    #[test]
    fn a_zero_size_hint_does_not_complete_an_unread_body() {
        let shared = SharedRuntime::from_config(&Config::default());
        let attempt = attempt(&shared, false);
        attempt.success(1);
        let mut frames = Frames::new([Ok(Frame::data(Bytes::from_static(b"abc")))]);
        frames.hint = SizeHint::with_exact(0);
        let body = CountingBody::download(frames, attempt);
        assert_eq!(body.size_hint().exact(), Some(0));
        assert!(!body.is_end_stream());
        drop(body);
        assert_rows(
            &shared,
            TrafficSnapshot {
                attempts: 1,
                successes: 1,
                cancelled_downloads: 1,
                ..TrafficSnapshot::default()
            },
        );
    }

    #[tokio::test]
    async fn upload_frames_survive_send_error_and_are_not_double_counted() {
        let shared = SharedRuntime::from_config(&Config::default());
        let attempt = attempt(&shared, false);
        let mut body = CountingBody::upload(
            Frames::new([
                Ok(Frame::data(Bytes::from_static(b"abc"))),
                Err(io::Error::other("fixture upload error")),
            ]),
            Arc::clone(&attempt),
        );
        body.frame().await.unwrap().unwrap();
        assert!(body.frame().await.unwrap().is_err());
        attempt.record_send_failure();
        attempt.failure();
        drop(attempt);
        drop(body);
        assert_rows(
            &shared,
            TrafficSnapshot {
                attempts: 1,
                failures: 1,
                upload_bytes: 3,
                send_failures: 1,
                ..TrafficSnapshot::default()
            },
        );
    }

    #[tokio::test]
    async fn upload_and_response_owners_release_the_attempt_and_permit_only_once() {
        let shared = SharedRuntime::from_config(&Config::default());
        let semaphore = Arc::new(Semaphore::new(1));
        let permit = Arc::clone(&semaphore).acquire_owned().await.unwrap();
        let attempt = FetchAttempt::new(
            shared.attempt(
                Some(shared.stats.get_or_create("ep_fetch")),
                Some("pool_fetch"),
            ),
            Some(permit),
            None,
            true,
        );
        let mut upload = CountingBody::upload(
            Frames::new([Ok(Frame::data(Bytes::from_static(b"abc")))]),
            Arc::clone(&attempt),
        );
        upload.frame().await.unwrap().unwrap();
        attempt.success(1);
        let response = CountingBody::download(Empty::<Bytes>::new(), Arc::clone(&attempt));
        drop(attempt);
        drop(response);
        assert_eq!(shared.stats.get("ep_fetch").unwrap().in_flight(), 1);
        assert_eq!(semaphore.available_permits(), 0);
        assert!(upload.frame().await.is_none());
        assert_eq!(semaphore.available_permits(), 1);
        let next = FetchAttempt::new(
            shared.attempt(
                Some(shared.stats.get_or_create("ep_fetch")),
                Some("pool_fetch"),
            ),
            None,
            None,
            true,
        );
        assert_eq!(shared.stats.get("ep_fetch").unwrap().in_flight(), 1);
        drop(upload);
        assert_eq!(shared.stats.get("ep_fetch").unwrap().in_flight(), 1);
        drop(next);
        assert_rows(
            &shared,
            TrafficSnapshot {
                attempts: 2,
                successes: 1,
                failures: 1,
                known_upload_attempts: 2,
                upload_bytes: 3,
                complete_download_attempts: 1,
                send_failures: 1,
                ..TrafficSnapshot::default()
            },
        );
    }

    #[tokio::test]
    async fn cancelling_a_send_finalizes_its_submitted_prefix() {
        let shared = SharedRuntime::from_config(&Config::default());
        let attempt = attempt(&shared, true);
        let mut upload = CountingBody::upload(
            Frames::new([
                Ok(Frame::data(Bytes::from_static(b"abc"))),
                Ok(Frame::data(Bytes::from_static(b"unsubmitted"))),
            ]),
            attempt,
        );
        upload.frame().await.unwrap().unwrap();
        drop(upload);
        assert_rows(
            &shared,
            TrafficSnapshot {
                attempts: 1,
                failures: 1,
                known_upload_attempts: 1,
                upload_bytes: 3,
                send_failures: 1,
                ..TrafficSnapshot::default()
            },
        );
    }

    fn endpoint(timeout_ms: u64) -> EndpointConfig {
        EndpointConfig {
            timeout_ms,
            ..EndpointConfig::default()
        }
    }

    #[test]
    fn a_later_endpoint_never_extends_the_admission_deadline() {
        let admission = Instant::now();
        let first = anchor_deadline(admission, None, &endpoint(1_000)).expect("deadline");
        assert_eq!(first, admission + Duration::from_millis(1_000));
        let later = anchor_deadline(admission, Some(first), &endpoint(5_000)).expect("deadline");
        assert_eq!(
            later, first,
            "a larger later timeout must not grant a fresh budget"
        );

        let admission = Instant::now();
        let first = anchor_deadline(admission, None, &endpoint(5_000)).expect("deadline");
        let later = anchor_deadline(admission, Some(first), &endpoint(1_000)).expect("deadline");
        assert_eq!(
            later, first,
            "a smaller later timeout does not move the absolute deadline either"
        );
    }

    #[test]
    fn an_unrepresentable_admission_deadline_fails_closed() {
        // Find the largest whole-second offset this platform's `Instant` can
        // represent; one more second then cannot be added, so the deadline
        // must fail closed instead of wrapping.
        let now = Instant::now();
        let (mut low, mut high) = (0u64, u64::MAX);
        while low < high {
            let mid = low + (high - low) / 2 + 1;
            if now.checked_add(Duration::from_secs(mid)).is_some() {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        let Some(near_max) = now.checked_add(Duration::from_secs(low)) else {
            return;
        };
        if near_max.checked_add(Duration::from_millis(1_000)).is_some() {
            // This platform's `Instant` range exceeds any u64-millisecond
            // duration, so the overflow branch is unreachable here.
            return;
        }
        assert!(anchor_deadline(near_max, None, &endpoint(1_000)).is_none());
    }
}
