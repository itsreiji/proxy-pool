use std::{fmt, sync::Arc};

use proxy_pool_core::observability::{LogBuffer, LogLevel};
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{Layer, layer::Context};

pub struct BufferLayer {
    logs: Arc<LogBuffer>,
}

impl BufferLayer {
    pub fn new(logs: Arc<LogBuffer>) -> Self {
        Self { logs }
    }
}

impl<S: Subscriber> Layer<S> for BufferLayer {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut visitor = FieldVisitor::default();
        event.record(&mut visitor);
        let metadata = event.metadata();
        let level = match *metadata.level() {
            tracing::Level::TRACE => LogLevel::Trace,
            tracing::Level::DEBUG => LogLevel::Debug,
            tracing::Level::INFO => LogLevel::Info,
            tracing::Level::WARN => LogLevel::Warn,
            tracing::Level::ERROR => LogLevel::Error,
        };
        self.logs.push(level, metadata.target(), &visitor.message);
    }
}

#[derive(Default)]
struct FieldVisitor {
    message: String,
}

impl FieldVisitor {
    fn sensitive(field: &Field) -> bool {
        let name = field.name().to_ascii_lowercase();
        [
            "token",
            "password",
            "pass",
            "secret",
            "authorization",
            "cookie",
            "jwt",
        ]
        .iter()
        .any(|part| name.contains(part))
    }

    fn append(&mut self, field: &Field, value: &str) {
        if !self.message.is_empty() {
            self.message.push(' ');
        }
        self.message.push_str(field.name());
        self.message.push('=');
        self.message.push_str(value);
    }
}

impl Visit for FieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if Self::sensitive(field) {
            self.append(field, "[redacted]");
        } else {
            self.append(field, &format!("{value:?}"));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.append(
            field,
            if Self::sensitive(field) {
                "[redacted]"
            } else {
                value
            },
        );
    }
}

#[cfg(test)]
pub(crate) fn test_dispatch(
    subscriber: impl Subscriber + Send + Sync + 'static,
) -> tracing::Dispatch {
    // Keep shared library callsites independent of which test thread first
    // registers them, including threads with no scoped subscriber.
    static CACHE_ANCHOR: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    CACHE_ANCHOR
        .get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
    tracing::Dispatch::new(subscriber)
}

#[cfg(test)]
mod tests {
    use std::{
        fmt,
        io::{self, Write},
        sync::{Arc, Mutex},
    };

    use proxy_pool_core::observability::{LogBuffer, LogLevel};
    use tracing_subscriber::{EnvFilter, filter::LevelFilter, prelude::*};

    use super::BufferLayer;

    #[test]
    fn sensitive_field_names_and_registered_values_are_masked() {
        let buffer = Arc::new(LogBuffer::new());
        let secret = format!("{:032x}", rand::random::<u128>());
        buffer.register_secret(&secret);
        let subscriber = tracing_subscriber::registry().with(BufferLayer::new(Arc::clone(&buffer)));
        tracing::dispatcher::with_default(&super::test_dispatch(subscriber), || {
            tracing::info!(token = "abc123", note = %format_args!("{secret} visible"), "relay ready");
        });
        let entries = buffer.snapshot(None, 1);
        assert_eq!(entries.len(), 1);
        let message = &entries[0].message;
        assert!(
            message.contains("token=[redacted]"),
            "sensitive fields are masked"
        );
        assert!(!message.contains(&secret), "registered values are masked");
        assert!(message.contains("relay ready"));
        assert!(message.contains("visible"));
        assert!(
            !buffer.render_text(None).contains(&secret),
            "downloads are masked"
        );
    }

    struct Unformattable;

    impl fmt::Debug for Unformattable {
        fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
            panic!("sensitive Debug must not be evaluated")
        }
    }

    impl fmt::Display for Unformattable {
        fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
            panic!("sensitive Display must not be evaluated")
        }
    }

    impl std::error::Error for Unformattable {}

    #[test]
    fn sensitive_case_and_compound_fields_are_masked_without_formatting() {
        let buffer = Arc::new(LogBuffer::new());
        let subscriber = tracing_subscriber::registry().with(BufferLayer::new(Arc::clone(&buffer)));
        tracing::dispatcher::with_default(&super::test_dispatch(subscriber), || {
            tracing::info!(
                token = ?Unformattable,
                password = %Unformattable,
                pass = ?Unformattable,
                secret = %Unformattable,
                authorization = ?Unformattable,
                cookie = &Unformattable as &dyn std::error::Error,
                jwt = ?Unformattable,
                TOKEN = %Unformattable,
                PaSsWoRd = ?Unformattable,
                relay.token = ?Unformattable,
                endpoint.pass = %Unformattable,
                client_secret = ?Unformattable,
                accessToken = %Unformattable,
                ProxyAuthorization = ?Unformattable,
                sessionCookie = %Unformattable,
                authJWT = ?Unformattable,
                jwtSecret = %Unformattable,
                "safe event"
            );
        });
        let entries = buffer.snapshot(None, 1);
        assert_eq!(entries.len(), 1);
        for name in [
            "token",
            "password",
            "pass",
            "secret",
            "authorization",
            "cookie",
            "jwt",
            "TOKEN",
            "PaSsWoRd",
            "relay.token",
            "endpoint.pass",
            "client_secret",
            "accessToken",
            "ProxyAuthorization",
            "sessionCookie",
            "authJWT",
            "jwtSecret",
        ] {
            assert!(
                entries[0].message.contains(&format!("{name}=[redacted]")),
                "sensitive field names must mask before formatting"
            );
        }
        assert!(entries[0].message.contains("safe event"));
    }

    #[test]
    fn sensitive_typed_values_are_masked_and_ordinary_fields_are_preserved() {
        let buffer = Arc::new(LogBuffer::new());
        let subscriber = tracing_subscriber::registry().with(BufferLayer::new(Arc::clone(&buffer)));
        tracing::dispatcher::with_default(&super::test_dispatch(subscriber), || {
            tracing::info!(
                token = 1_u64,
                pass = -2_i64,
                jwt = 3_u128,
                secret = 4_i128,
                cookie = true,
                authorization = 1.5_f64,
                password = "x",
                attempts = 2_u64,
                ready = true,
                note = "ordinary text",
                route = ?Some("direct"),
                "ready"
            );
        });
        let entries = buffer.snapshot(None, 1);
        assert_eq!(entries.len(), 1);
        for name in [
            "token",
            "pass",
            "jwt",
            "secret",
            "cookie",
            "authorization",
            "password",
        ] {
            assert!(
                entries[0].message.contains(&format!("{name}=[redacted]")),
                "typed sensitive fields are masked"
            );
        }
        for expected in [
            "attempts=2",
            "ready=true",
            "note=ordinary text",
            "route=Some(\"direct\")",
            "ready",
        ] {
            assert!(
                entries[0].message.contains(expected),
                "ordinary fields remain useful"
            );
        }
    }

    #[test]
    fn registered_overlaps_are_masked_in_targets_and_messages_before_storage() {
        let buffer = Arc::new(LogBuffer::new());
        let prefix = "overlap-prefix-";
        let shared = "overlap-shared-";
        let suffix = "overlap-suffix";
        buffer.register_secret(&format!("{prefix}{shared}"));
        buffer.register_secret(&format!("{shared}{suffix}"));
        let subscriber = tracing_subscriber::registry().with(BufferLayer::new(Arc::clone(&buffer)));
        tracing::dispatcher::with_default(&super::test_dispatch(subscriber), || {
            tracing::warn!(target: "relay::overlap-prefix-overlap-shared-overlap-suffix",
                note = "overlap-prefix-overlap-shared-overlap-suffix", "kept");
            let first = buffer.snapshot(None, 1);
            assert!(
                first[0].target == "relay::[redacted]",
                "target overlaps are masked at ingestion"
            );
            assert!(
                first[0].message.contains("note=[redacted]"),
                "message overlaps are masked at ingestion"
            );
        });
        let text = buffer.render_text(None);
        assert!(
            !text.contains(prefix) && !text.contains(shared) && !text.contains(suffix),
            "no overlapping fragment reaches downloads"
        );
    }

    #[test]
    fn buffer_layer_preserves_event_levels_targets_and_messages() {
        let buffer = Arc::new(LogBuffer::new());
        let subscriber = tracing_subscriber::registry().with(BufferLayer::new(Arc::clone(&buffer)));
        tracing::dispatcher::with_default(&super::test_dispatch(subscriber), || {
            tracing::trace!(target: "test::levels", "trace event");
            tracing::debug!(target: "test::levels", "debug event");
            tracing::info!(target: "test::levels", "info event");
            tracing::warn!(target: "test::levels", "warn event");
            tracing::error!(target: "test::levels", "error event");
        });
        let entries = buffer.snapshot(None, 10);
        assert_eq!(entries.len(), 5);
        for (entry, level) in entries.iter().zip([
            LogLevel::Error,
            LogLevel::Warn,
            LogLevel::Info,
            LogLevel::Debug,
            LogLevel::Trace,
        ]) {
            assert_eq!(entry.level, level);
            assert_eq!(entry.target, "test::levels");
            assert!(entry.message.contains(&format!("{} event", level.as_str())));
        }
    }

    struct LogWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn buffer_debug_filter_is_independent_of_the_stderr_env_filter() {
        for (directive, expected_stderr) in [
            ("off", vec![]),
            ("error", vec!["error event"]),
            (
                "trace",
                vec![
                    "trace event",
                    "debug event",
                    "info event",
                    "warn event",
                    "error event",
                ],
            ),
        ] {
            let buffer = Arc::new(LogBuffer::new());
            let bytes = Arc::new(Mutex::new(Vec::new()));
            let capture = Arc::clone(&bytes);
            let subscriber = tracing_subscriber::registry()
                .with(
                    tracing_subscriber::fmt::layer()
                        .without_time()
                        .with_ansi(false)
                        .with_writer(move || LogWriter(Arc::clone(&capture)))
                        .with_filter(EnvFilter::new(directive)),
                )
                .with(BufferLayer::new(Arc::clone(&buffer)).with_filter(LevelFilter::DEBUG));
            tracing::dispatcher::with_default(&super::test_dispatch(subscriber), || {
                tracing::trace!("trace event");
                tracing::debug!("debug event");
                tracing::info!("info event");
                tracing::warn!("warn event");
                tracing::error!("error event");
            });
            let entries = buffer.snapshot(None, 10);
            let levels: Vec<_> = entries.iter().map(|entry| entry.level).collect();
            assert_eq!(
                levels,
                [
                    LogLevel::Error,
                    LogLevel::Warn,
                    LogLevel::Info,
                    LogLevel::Debug
                ]
            );
            let stderr = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
            assert_eq!(stderr.lines().count(), expected_stderr.len());
            for expected in expected_stderr {
                assert!(stderr.contains(expected));
            }
        }
    }
}
