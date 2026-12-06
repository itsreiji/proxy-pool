use std::{
    collections::HashMap,
    io::{self, IoSlice},
    pin::Pin,
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Instant,
};

use proxy_pool_core::api::ConnectionSummary;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub const CONNECTION_CAPACITY: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Active,
}

/// Independent live payload totals, viewed from the upstream stream.
#[derive(Default)]
pub struct ConnectionCounters {
    up: AtomicU64,
    down: AtomicU64,
}

impl ConnectionCounters {
    pub fn up(&self) -> u64 {
        self.up.load(Ordering::Relaxed)
    }

    pub fn down(&self) -> u64 {
        self.down.load(Ordering::Relaxed)
    }

    pub fn add_up(&self, bytes: u64) {
        self.up.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn add_down(&self, bytes: u64) {
        self.down.fetch_add(bytes, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct ConnectionRegistry {
    inner: Arc<RegistryInner>,
}

struct RegistryInner {
    state: Mutex<RegistryState>,
    next_id: AtomicU64,
    capacity: usize,
    dropped: AtomicU64,
}

#[derive(Default)]
struct RegistryState {
    entries: HashMap<u64, Entry>,
    overflow_logged: bool,
}

#[derive(Clone)]
struct Entry {
    client: String,
    listener: &'static str,
    target: String,
    pool: Option<String>,
    endpoint: Option<String>,
    state: ConnectionState,
    started: Instant,
    counters: Arc<ConnectionCounters>,
}

impl ConnectionRegistry {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(RegistryInner {
                state: Mutex::new(RegistryState::default()),
                next_id: AtomicU64::new(1),
                capacity,
                dropped: AtomicU64::new(0),
            }),
        }
    }

    /// `client` is the peer address and `target` is an already-sanitized host:port.
    pub fn register(
        &self,
        client: String,
        listener: &'static str,
        target: String,
    ) -> Option<ConnectionHandle> {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if state.entries.len() >= self.inner.capacity {
            // All dropped-count updates are serialized by this lock.
            let dropped = self.inner.dropped.load(Ordering::Relaxed);
            self.inner
                .dropped
                .store(dropped.saturating_add(1), Ordering::Relaxed);
            let log_overflow = !state.overflow_logged;
            state.overflow_logged = true;
            drop(state);
            if log_overflow {
                tracing::warn!(
                    capacity = self.inner.capacity,
                    "connection registry full; connection not listed"
                );
            }
            return None;
        }

        let id = loop {
            let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
            if !state.entries.contains_key(&id) {
                break id;
            }
        };
        let counters = Arc::new(ConnectionCounters::default());
        state.entries.insert(
            id,
            Entry {
                client,
                listener,
                target,
                pool: None,
                endpoint: None,
                state: ConnectionState::Connecting,
                started: Instant::now(),
                counters: Arc::clone(&counters),
            },
        );
        Some(ConnectionHandle {
            registry: Arc::downgrade(&self.inner),
            id,
            counters,
        })
    }

    pub fn snapshot(&self) -> Vec<ConnectionSummary> {
        let entries: Vec<_> = {
            let state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state
                .entries
                .iter()
                .map(|(&id, entry)| (id, entry.clone()))
                .collect()
        };
        let mut rows: Vec<_> = entries
            .into_iter()
            .map(|(id, entry)| ConnectionSummary {
                id,
                client: entry.client,
                listener: entry.listener.into(),
                target: entry.target,
                pool: entry.pool,
                endpoint: entry.endpoint,
                state: match entry.state {
                    ConnectionState::Connecting => "connecting",
                    ConnectionState::Active => "active",
                }
                .into(),
                duration_ms: u64::try_from(entry.started.elapsed().as_millis()).unwrap_or(u64::MAX),
                up_bytes: entry.counters.up(),
                down_bytes: entry.counters.down(),
            })
            .collect();
        rows.sort_unstable_by_key(|row| row.id);
        rows
    }

    pub fn dropped(&self) -> u64 {
        self.inner.dropped.load(Ordering::Relaxed)
    }
}

/// The sole owner of a row's lifetime; counter clones do not keep it listed.
pub struct ConnectionHandle {
    registry: Weak<RegistryInner>,
    id: u64,
    counters: Arc<ConnectionCounters>,
}

impl ConnectionHandle {
    pub fn counters(&self) -> Arc<ConnectionCounters> {
        Arc::clone(&self.counters)
    }

    pub fn set_route(&self, pool: Option<String>, endpoint: Option<String>) {
        if let Some(registry) = self.registry.upgrade() {
            let mut state = registry
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = state.entries.get_mut(&self.id) {
                entry.pool = pool;
                entry.endpoint = endpoint;
            }
        }
    }

    pub fn set_active(&self) {
        if let Some(registry) = self.registry.upgrade() {
            let mut state = registry
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = state.entries.get_mut(&self.id) {
                entry.state = ConnectionState::Active;
            }
        }
    }
}

impl Drop for ConnectionHandle {
    fn drop(&mut self) {
        if let Some(registry) = self.registry.upgrade() {
            let mut state = registry
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.entries.remove(&self.id).is_some() {
                state.overflow_logged = false;
            }
        }
    }
}

/// Wrap the upstream side: reads are download bytes and writes are upload bytes.
pub struct CountingIo<T> {
    inner: T,
    counters: Arc<ConnectionCounters>,
}

impl<T> CountingIo<T> {
    pub fn new(inner: T, counters: Arc<ConnectionCounters>) -> Self {
        Self { inner, counters }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for CountingIo<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let result = Pin::new(&mut this.inner).poll_read(cx, buf);
        if matches!(result, Poll::Ready(Ok(()))) {
            this.counters.add_down((buf.filled().len() - before) as u64);
        }
        result
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for CountingIo<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(bytes)) = result {
            this.counters.add_up(bytes as u64);
        }
        result
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let result = Pin::new(&mut this.inner).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(bytes)) = result {
            this.counters.add_up(bytes as u64);
        }
        result
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fmt,
        io::{self, IoSlice},
        pin::Pin,
        sync::{Arc, Mutex, OnceLock, atomic::Ordering},
        task::{Context, Poll, Waker},
    };

    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
    use tracing::{
        Event, Metadata, Subscriber,
        field::{Field, Visit},
        span::{Attributes, Id, Record},
    };

    use super::{ConnectionCounters, ConnectionRegistry, CountingIo};

    #[tokio::test]
    async fn counting_io_counts_reads_as_down_and_writes_as_up() {
        let (mut client, server) = tokio::io::duplex(64);
        let counters = Arc::new(ConnectionCounters::default());
        let mut io = CountingIo::new(server, Arc::clone(&counters));
        client.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        io.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
        io.write_all(b"world!").await.unwrap();
        let mut reply = [0; 6];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"world!");
        assert_eq!(counters.down(), 5);
        assert_eq!(counters.up(), 6);
    }

    #[tokio::test]
    async fn reads_count_only_newly_filled_bytes_and_ignore_pending_and_eof() {
        let (mut peer, inner) = tokio::io::duplex(8);
        let counters = Arc::new(ConnectionCounters::default());
        let mut io = CountingIo::new(inner, Arc::clone(&counters));
        let mut cx = Context::from_waker(Waker::noop());
        let mut buf = [0; 4];
        let mut read = ReadBuf::new(&mut buf);
        read.put_slice(b"old");
        assert!(Pin::new(&mut io).poll_read(&mut cx, &mut read).is_pending());
        assert_eq!(counters.down(), 0);

        peer.write_all(b"abc").await.unwrap();
        assert!(matches!(
            Pin::new(&mut io).poll_read(&mut cx, &mut read),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(read.filled(), b"olda");
        assert_eq!(counters.down(), 1);
        let mut rest = [0; 8];
        let mut read = ReadBuf::new(&mut rest);
        assert!(matches!(
            Pin::new(&mut io).poll_read(&mut cx, &mut read),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(read.filled(), b"bc");
        assert_eq!(counters.down(), 3);
        assert!(Pin::new(&mut io).poll_read(&mut cx, &mut read).is_pending());
        assert_eq!(counters.down(), 3);

        peer.shutdown().await.unwrap();
        assert!(matches!(
            Pin::new(&mut io).poll_read(&mut cx, &mut read),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(read.filled(), b"bc");
        assert_eq!(counters.down(), 3);
        assert_eq!(counters.up(), 0);
    }

    #[tokio::test]
    async fn writes_count_partial_successes_not_pending_zero_or_errors() {
        let (mut peer, inner) = tokio::io::duplex(3);
        let counters = Arc::new(ConnectionCounters::default());
        let mut io = CountingIo::new(inner, Arc::clone(&counters));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            Pin::new(&mut io).poll_write(&mut cx, b""),
            Poll::Ready(Ok(0))
        ));
        assert_eq!(counters.up(), 0);
        assert!(matches!(
            Pin::new(&mut io).poll_write(&mut cx, b"abcdef"),
            Poll::Ready(Ok(3))
        ));
        assert_eq!(counters.up(), 3);
        assert!(Pin::new(&mut io).poll_write(&mut cx, b"def").is_pending());
        assert_eq!(counters.up(), 3);
        let mut received = [0; 3];
        peer.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, b"abc");
        assert!(matches!(
            Pin::new(&mut io).poll_write(&mut cx, b"de"),
            Poll::Ready(Ok(2))
        ));
        assert_eq!(counters.up(), 5);
        drop(peer);
        assert!(matches!(
            Pin::new(&mut io).poll_write(&mut cx, b"f"),
            Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe
        ));
        assert_eq!(counters.up(), 5);
        assert_eq!(counters.down(), 0);
    }

    #[tokio::test]
    async fn vectored_writes_forward_slices_and_count_only_accepted_bytes() {
        let (mut peer, inner) = tokio::io::duplex(4);
        let counters = Arc::new(ConnectionCounters::default());
        let mut io = CountingIo::new(inner, Arc::clone(&counters));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(io.is_write_vectored());
        let slices = [IoSlice::new(b"abc"), IoSlice::new(b"def")];
        assert!(matches!(
            Pin::new(&mut io).poll_write_vectored(&mut cx, &[]),
            Poll::Ready(Ok(0))
        ));
        assert_eq!(counters.up(), 0);
        assert!(matches!(
            Pin::new(&mut io).poll_write_vectored(&mut cx, &slices),
            Poll::Ready(Ok(4))
        ));
        assert_eq!(counters.up(), 4);
        assert!(
            Pin::new(&mut io)
                .poll_write_vectored(&mut cx, &slices)
                .is_pending()
        );
        assert_eq!(counters.up(), 4);
        let mut received = [0; 4];
        peer.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, b"abcd");
        drop(peer);
        assert!(matches!(
            Pin::new(&mut io).poll_write_vectored(&mut cx, &slices),
            Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe
        ));
        assert_eq!(counters.up(), 4);
        assert_eq!(counters.down(), 0);
    }

    #[tokio::test]
    async fn shutdown_keeps_reads_open_and_flush_does_not_count_bytes() {
        let (mut peer, inner) = tokio::io::duplex(8);
        let counters = Arc::new(ConnectionCounters::default());
        let mut io = CountingIo::new(inner, Arc::clone(&counters));
        io.write_all(b"up").await.unwrap();
        io.flush().await.unwrap();
        io.shutdown().await.unwrap();
        let mut sent = Vec::new();
        peer.read_to_end(&mut sent).await.unwrap();
        assert_eq!(sent, b"up");
        assert_eq!(counters.up(), 2);
        peer.write_all(b"down").await.unwrap();
        let mut received = [0; 4];
        io.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, b"down");
        assert_eq!(counters.down(), 4);
    }

    struct ErrorIo;

    impl AsyncRead for ErrorIo {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::ErrorKind::ConnectionReset.into()))
        }
    }

    impl AsyncWrite for ErrorIo {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::ErrorKind::NotConnected.into()))
        }
    }

    #[test]
    fn errors_and_nonvectored_fallback_are_forwarded_without_counting() {
        let counters = Arc::new(ConnectionCounters::default());
        counters.add_up(7);
        counters.add_down(11);
        let mut io = CountingIo::new(ErrorIo, Arc::clone(&counters));
        let mut cx = Context::from_waker(Waker::noop());
        let mut buf = [0; 8];
        let mut read = ReadBuf::new(&mut buf);
        read.put_slice(b"old");
        assert!(matches!(
            Pin::new(&mut io).poll_read(&mut cx, &mut read),
            Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::ConnectionReset
        ));
        assert_eq!(read.filled(), b"old");
        assert!(!io.is_write_vectored());
        assert!(matches!(
            Pin::new(&mut io).poll_write(&mut cx, b"new"),
            Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe
        ));
        assert!(matches!(
            Pin::new(&mut io).poll_write_vectored(&mut cx, &[IoSlice::new(b"new")]),
            Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe
        ));
        assert!(matches!(
            Pin::new(&mut io).poll_flush(&mut cx),
            Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::BrokenPipe
        ));
        assert!(matches!(
            Pin::new(&mut io).poll_shutdown(&mut cx),
            Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::NotConnected
        ));
        assert_eq!(counters.up(), 7);
        assert_eq!(counters.down(), 11);
    }

    struct PendingIo;

    impl AsyncWrite for PendingIo {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Pending
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    #[test]
    fn flush_and_shutdown_forward_pending_without_counting() {
        let counters = Arc::new(ConnectionCounters::default());
        let mut io = CountingIo::new(PendingIo, Arc::clone(&counters));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut io).poll_flush(&mut cx).is_pending());
        assert!(Pin::new(&mut io).poll_shutdown(&mut cx).is_pending());
        assert_eq!(counters.up(), 0);
        assert_eq!(counters.down(), 0);
    }

    #[test]
    fn a_connection_handle_does_not_keep_the_registry_alive() {
        let registry = ConnectionRegistry::new(1);
        let weak = Arc::downgrade(&registry.inner);
        let handle = registry.register("c".into(), "http", "t:1".into()).unwrap();
        drop(registry);
        assert!(weak.upgrade().is_none());
        handle.set_route(Some("pool".into()), Some("ep".into()));
        handle.set_active();
        handle.counters().add_up(3);
        assert_eq!(handle.counters().up(), 3);
        drop(handle);
    }

    #[test]
    fn registration_does_not_replace_a_live_entry_if_the_id_sequence_wraps() {
        let registry = ConnectionRegistry::new(3);
        let first = registry
            .register("first".into(), "http", "t:1".into())
            .unwrap();
        let first_id = registry.snapshot()[0].id;
        registry.inner.next_id.store(first_id, Ordering::Relaxed);
        let second = registry
            .register("second".into(), "http", "t:2".into())
            .unwrap();
        let rows = registry.snapshot();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, first_id);
        assert_eq!(rows[0].client, "first");
        assert_ne!(rows[1].id, first_id);
        drop(first);
        assert_eq!(registry.snapshot()[0].client, "second");
        drop(second);

        registry.inner.next_id.store(u64::MAX, Ordering::Relaxed);
        let _last = registry
            .register("last".into(), "http", "t:3".into())
            .unwrap();
        let _wrapped = registry
            .register("wrapped".into(), "http", "t:4".into())
            .unwrap();
        let rows = registry.snapshot();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, 0);
        assert_eq!(rows[1].id, u64::MAX);
    }

    #[test]
    fn dropped_count_saturates_instead_of_wrapping() {
        let registry = ConnectionRegistry::new(0);
        registry.inner.dropped.store(u64::MAX, Ordering::Relaxed);
        assert!(
            registry
                .register("c".into(), "http", "t:1".into())
                .is_none()
        );
        assert_eq!(registry.dropped(), u64::MAX);
    }

    #[derive(Default)]
    struct Fields(Vec<(String, String)>);

    impl Visit for Fields {
        fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
            self.0.push((field.name().to_owned(), format!("{value:?}")));
        }
    }

    struct OverflowSubscriber {
        registry: ConnectionRegistry,
        events: Arc<Mutex<Vec<Fields>>>,
    }

    impl OverflowSubscriber {
        fn dispatch(self) -> tracing::Dispatch {
            // Two live dispatchers avoid caching the unsubscribed thread's
            // interest when that thread first registers the shared callsite.
            static CACHE_ANCHOR: OnceLock<tracing::Dispatch> = OnceLock::new();
            CACHE_ANCHOR.get_or_init(|| {
                tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default())
            });
            tracing::Dispatch::new(self)
        }
    }

    impl Subscriber for OverflowSubscriber {
        fn enabled(&self, _: &Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }

        fn record(&self, _: &Id, _: &Record<'_>) {}
        fn record_follows_from(&self, _: &Id, _: &Id) {}
        fn enter(&self, _: &Id) {}
        fn exit(&self, _: &Id) {}

        fn event(&self, event: &Event<'_>) {
            assert!(
                self.registry.inner.state.try_lock().is_ok(),
                "subscribers must be called without holding the registry lock"
            );
            assert_eq!(*event.metadata().level(), tracing::Level::WARN);
            let mut fields = Fields::default();
            event.record(&mut fields);
            self.events.lock().unwrap().push(fields);
        }
    }

    #[test]
    fn overflow_capture_survives_first_callsite_use_on_an_unsubscribed_thread() {
        let registry = ConnectionRegistry::new(0);
        let events = Arc::new(Mutex::new(Vec::new()));
        let dispatch = OverflowSubscriber {
            registry: registry.clone(),
            events: Arc::clone(&events),
        }
        .dispatch();
        std::thread::spawn(|| {
            let unrelated = ConnectionRegistry::new(0);
            assert!(
                unrelated
                    .register("peer".into(), "http", "target:443".into())
                    .is_none()
            );
        })
        .join()
        .unwrap();
        tracing::dispatcher::with_default(&dispatch, || {
            assert!(
                registry
                    .register("peer".into(), "http", "target:443".into())
                    .is_none()
            );
        });
        assert_eq!(events.lock().unwrap().len(), 1);
        assert_eq!(registry.dropped(), 1);
    }

    #[test]
    fn overflow_logs_once_per_full_episode_outside_the_lock_without_dispatch_fields() {
        let registry = ConnectionRegistry::new(1);
        let events = Arc::new(Mutex::new(Vec::new()));
        let dispatch = OverflowSubscriber {
            registry: registry.clone(),
            events: Arc::clone(&events),
        }
        .dispatch();
        tracing::dispatcher::with_default(&dispatch, || {
            for episode in 1..=2 {
                let handle = registry
                    .register("peer-marker".into(), "http", "target-marker:443".into())
                    .unwrap();
                for _ in 0..3 {
                    assert!(
                        registry
                            .register("peer-marker".into(), "http", "target-marker:443".into())
                            .is_none()
                    );
                }
                assert_eq!(events.lock().unwrap().len(), episode);
                assert_eq!(registry.dropped(), episode as u64 * 3);
                drop(handle);
            }
        });
        let events = events.lock().unwrap();
        for fields in events.iter() {
            assert!(fields.0.iter().any(|(name, _)| name == "message"));
            assert!(fields.0.iter().all(|(name, value)| {
                matches!(name.as_str(), "message" | "capacity" | "dropped")
                    && !value.contains("peer-marker")
                    && !value.contains("target-marker")
            }));
        }
    }

    #[test]
    fn zero_capacity_logs_only_once() {
        let registry = ConnectionRegistry::new(0);
        let events = Arc::new(Mutex::new(Vec::new()));
        let dispatch = OverflowSubscriber {
            registry: registry.clone(),
            events: Arc::clone(&events),
        }
        .dispatch();
        tracing::dispatcher::with_default(&dispatch, || {
            for _ in 0..3 {
                assert!(
                    registry
                        .register("c".into(), "http", "t:1".into())
                        .is_none()
                );
            }
        });
        assert_eq!(events.lock().unwrap().len(), 1);
        assert_eq!(registry.dropped(), 3);
    }
}
