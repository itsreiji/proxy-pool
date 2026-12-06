use std::{
    cmp::Reverse,
    collections::VecDeque,
    fmt::Write,
    sync::{Mutex, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

use crate::config::{Config, EndpointAuth};

pub const LOG_CAPACITY: usize = 1000;
pub const LOG_MESSAGE_LIMIT: usize = 4096;

/// Absolute cap on the number of registered secrets.
///
/// A typical config registers a few dozen values (relay credentials, one per
/// endpoint, the web session key), so this leaves room for many full rotations
/// while bounding retained cleartext and the per-entry redaction scan.
pub const MAX_REGISTERED_SECRETS: usize = 512;

/// Absolute cap on the total bytes of registered secrets.
///
/// Secrets are normally short tokens; 256 KiB still holds hundreds of longer
/// values while bounding the cleartext kept in memory for redaction.
pub const MAX_REGISTERED_SECRET_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trace => "trace",
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "trace" => Some(Self::Trace),
            "debug" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "warn" => Some(Self::Warn),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub timestamp_ms: u64,
    pub level: LogLevel,
    pub target: String,
    pub message: String,
}

#[derive(Default)]
pub struct LogBuffer {
    entries: Mutex<VecDeque<LogEntry>>,
    secrets: Mutex<SecretRegistry>,
}

/// One registered value and whether the active config still uses it.
struct RegisteredSecret {
    value: String,
    pinned: bool,
}

/// The bounded set of values masked out of every log entry.
///
/// Order is least recently registered first, so re-registering a value
/// refreshes it and the oldest unpinned value is retired first when a cap is
/// reached.
#[derive(Default)]
struct SecretRegistry {
    order: VecDeque<RegisteredSecret>,
    bytes: usize,
}

impl SecretRegistry {
    fn touch(&mut self, secret: &str) -> bool {
        let Some(index) = self.order.iter().position(|known| known.value == secret) else {
            return false;
        };
        if let Some(known) = self.order.remove(index) {
            self.order.push_back(known);
        }
        true
    }

    fn needs_eviction(&self, incoming: usize) -> bool {
        !self.order.is_empty()
            && (self.order.len() + 1 > MAX_REGISTERED_SECRETS
                || self.bytes + incoming > MAX_REGISTERED_SECRET_BYTES)
    }

    /// The oldest value that may be retired, preferring unpinned values.
    ///
    /// The oldest pinned value is still retired when every entry is pinned, so
    /// the hard caps always hold.
    fn eviction_index(&self) -> Option<usize> {
        self.order
            .iter()
            .position(|known| !known.pinned)
            .or_else(|| (!self.order.is_empty()).then_some(0))
    }

    fn value_at(&self, index: usize) -> Option<&str> {
        self.order.get(index).map(|known| known.value.as_str())
    }

    fn remove(&mut self, index: usize) {
        if let Some(evicted) = self.order.remove(index) {
            self.bytes -= evicted.value.len();
        }
    }

    fn insert(&mut self, secret: &str) {
        self.bytes += secret.len();
        self.order.push_back(RegisteredSecret {
            value: secret.to_owned(),
            pinned: false,
        });
    }

    fn pin(&mut self, secret: &str) {
        if let Some(known) = self.order.iter_mut().find(|known| known.value == secret) {
            known.pinned = true;
        }
    }

    fn unpin_all(&mut self) {
        for known in &mut self.order {
            known.pinned = false;
        }
    }
}

/// Registers `secret`, re-redacting the ring for every value it retires.
fn register_locked(secrets: &mut SecretRegistry, entries: &mut VecDeque<LogEntry>, secret: &str) {
    while secrets.needs_eviction(secret.len()) {
        let Some(index) = secrets.eviction_index() else {
            break;
        };
        let Some(evicted) = secrets.value_at(index).map(str::to_owned) else {
            break;
        };
        // Re-redact before retiring so no retained entry keeps cleartext.
        redact_entries(entries, &[&evicted]);
        secrets.remove(index);
    }
    secrets.insert(secret);
    redact_entries(entries, &[secret]);
}

fn redact(secrets: &[&str], input: &str) -> String {
    let mut redacted = String::new();
    let mut masked_until = 0;
    // Search original boundaries even inside a match to catch overlaps.
    for (start, _) in input.char_indices() {
        if let Some(secret) = secrets
            .iter()
            .find(|secret| input[start..].starts_with(**secret))
        {
            if start >= masked_until {
                redacted.push_str(&input[masked_until..start]);
                redacted.push_str("[redacted]");
            }
            masked_until = masked_until.max(start + secret.len());
        }
    }
    redacted.push_str(&input[masked_until..]);
    redacted
}

fn truncate_message(message: &str) -> String {
    // Mask first so a secret straddling the limit cannot leave a raw prefix.
    let mut limit = message.len().min(LOG_MESSAGE_LIMIT);
    while !message.is_char_boundary(limit) {
        limit -= 1;
    }
    message[..limit].to_owned()
}

fn redact_entries(entries: &mut VecDeque<LogEntry>, secrets: &[&str]) {
    for entry in entries.iter_mut() {
        entry.target = redact(secrets, &entry.target);
        entry.message = truncate_message(&redact(secrets, &entry.message));
    }
}

impl LogBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `secret` for redaction in every log entry, past and future.
    ///
    /// Values shorter than eight bytes are left to the tracing layer's
    /// sensitive-field masking. Registration is bounded by
    /// [`MAX_REGISTERED_SECRETS`] and [`MAX_REGISTERED_SECRET_BYTES`]: the
    /// least recently registered unpinned values are retired first, each after
    /// the retained ring is re-redacted for it, and the new value is applied to
    /// entries already retained. A value larger than the whole byte budget is
    /// not registered.
    ///
    /// Values registered by [`LogBuffer::register_config_secrets`] are pinned
    /// and are only retired when every entry is pinned; a value registered
    /// here is outside the active set and may be retired.
    pub fn register_secret(&self, secret: &str) {
        if secret.len() < 8 || secret.len() > MAX_REGISTERED_SECRET_BYTES {
            return;
        }
        let mut secrets = self.secrets.lock().unwrap_or_else(PoisonError::into_inner);
        if secrets.touch(secret) {
            return;
        }
        // Lock order is secrets then entries everywhere. push holds both in
        // the same order, so no entry can slip in after its value is retired.
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        register_locked(&mut secrets, &mut entries, secret);
    }

    /// Registers every secret of `config` and marks exactly those values as
    /// the active set: they are pinned against eviction until the next config
    /// registration replaces them.
    pub fn register_config_secrets(&self, config: &Config) {
        let mut values = vec![config.relay.token.as_str(), config.relay.password.as_str()];
        for endpoint in &config.endpoints {
            match &endpoint.auth {
                EndpointAuth::Token { token } => values.push(token),
                EndpointAuth::Basic { pass, .. } => values.push(pass),
            }
        }
        if let Some(secret) = &config.web.jwt_secret {
            values.push(secret);
        }
        values.retain(|value| value.len() >= 8 && value.len() <= MAX_REGISTERED_SECRET_BYTES);
        let mut secrets = self.secrets.lock().unwrap_or_else(PoisonError::into_inner);
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        // The previous active set stays pinned while the new values are
        // registered, and each new value is pinned as it arrives, so a later
        // value in this call cannot retire an earlier one while there is any
        // unpinned entry left to evict. Only once the whole config is
        // registered does its set replace the previous one, so a retired
        // rotation becomes evictable again.
        for &value in &values {
            if !secrets.touch(value) {
                register_locked(&mut secrets, &mut entries, value);
            }
            secrets.pin(value);
        }
        secrets.unpin_all();
        for value in values {
            secrets.pin(value);
        }
    }

    pub fn push(&self, level: LogLevel, target: &str, message: &str) {
        let secrets = self.secrets.lock().unwrap_or_else(PoisonError::into_inner);
        let mut sorted: Vec<_> = secrets
            .order
            .iter()
            .map(|known| known.value.as_str())
            .collect();
        sorted.sort_unstable_by_key(|secret| Reverse(secret.len()));
        let target = redact(&sorted, target);
        let message = truncate_message(&redact(&sorted, message));

        // Keep the secrets lock while appending: registration re-redacts the
        // ring under the same lock, so an entry cannot slip in after its value
        // is retired.
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let timestamp_ms = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        entries.push_back(LogEntry {
            timestamp_ms,
            level,
            target,
            message,
        });
        if entries.len() > LOG_CAPACITY {
            entries.pop_front();
        }
    }

    pub fn snapshot(&self, min_level: Option<LogLevel>, limit: usize) -> Vec<LogEntry> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .rev()
            .filter(|entry| min_level.is_none_or(|minimum| entry.level >= minimum))
            .take(limit.min(LOG_CAPACITY))
            .cloned()
            .collect()
    }

    pub fn render_text(&self, min_level: Option<LogLevel>) -> String {
        let mut text = String::new();
        for entry in self.snapshot(min_level, LOG_CAPACITY).into_iter().rev() {
            writeln!(
                text,
                "{} {} {} {}",
                entry.timestamp_ms,
                entry.level.as_str(),
                entry.target.replace('\r', "\\r").replace('\n', "\\n"),
                entry.message.replace('\r', "\\r").replace('\n', "\\n"),
            )
            .expect("writing to a String cannot fail");
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use std::{
        panic::catch_unwind,
        sync::PoisonError,
        thread,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::{
        LOG_CAPACITY, LOG_MESSAGE_LIMIT, LogBuffer, LogEntry, LogLevel,
        MAX_REGISTERED_SECRET_BYTES, MAX_REGISTERED_SECRETS,
    };
    use crate::config::{Config, EndpointAuth, EndpointConfig};

    fn test_secret() -> String {
        format!("{:032x}", rand::random::<u128>())
    }

    #[test]
    fn log_buffer_level_names_parse_and_order_by_severity() {
        let levels = [
            (LogLevel::Trace, "trace"),
            (LogLevel::Debug, "debug"),
            (LogLevel::Info, "info"),
            (LogLevel::Warn, "warn"),
            (LogLevel::Error, "error"),
        ];
        for (level, name) in levels {
            assert_eq!(level.as_str(), name);
            assert_eq!(LogLevel::parse(name), Some(level));
            assert_eq!(LogLevel::parse(&name.to_ascii_uppercase()), Some(level));
        }
        assert!(levels.windows(2).all(|pair| pair[0].0 < pair[1].0));
        for invalid in ["", "warning", "verbose", " info", "info "] {
            assert_eq!(LogLevel::parse(invalid), None);
        }
    }

    #[test]
    fn log_buffer_the_ring_keeps_the_newest_entries() {
        let buffer = LogBuffer::new();
        for i in 0..(LOG_CAPACITY + 5) {
            buffer.push(LogLevel::Info, "test", &format!("line {i}"));
        }
        let entries = buffer.snapshot(None, usize::MAX);
        assert_eq!(entries.len(), LOG_CAPACITY);
        assert_eq!(entries[0].message, format!("line {}", LOG_CAPACITY + 4));
        assert_eq!(entries[LOG_CAPACITY - 1].message, "line 5");
        assert!(entries.iter().all(|entry| entry.message != "line 0"));
    }

    #[test]
    fn log_buffer_snapshot_filters_by_level_and_limit_newest_first() {
        let buffer = LogBuffer::new();
        buffer.push(LogLevel::Debug, "test", "debug");
        buffer.push(LogLevel::Warn, "test", "warn");
        buffer.push(LogLevel::Error, "test", "error");
        buffer.push(LogLevel::Info, "test", "info");
        let entries = buffer.snapshot(Some(LogLevel::Warn), 1);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].message, "error");
        let entries = buffer.snapshot(Some(LogLevel::Warn), 10);
        let messages: Vec<_> = entries.iter().map(|entry| entry.message.as_str()).collect();
        assert_eq!(messages, ["error", "warn"]);
        assert!(buffer.snapshot(None, 0).is_empty());
    }

    #[test]
    fn log_buffer_empty_reads_and_unmatched_filters_return_no_entries() {
        let buffer = LogBuffer::default();
        assert!(buffer.snapshot(None, LOG_CAPACITY).is_empty());
        assert!(buffer.render_text(None).is_empty());
        buffer.push(LogLevel::Trace, "test", "trace");
        assert!(buffer.snapshot(Some(LogLevel::Debug), 1).is_empty());
        assert!(buffer.render_text(Some(LogLevel::Debug)).is_empty());
    }

    #[test]
    fn log_buffer_registered_secrets_are_redacted_everywhere() {
        let buffer = LogBuffer::new();
        let secret = test_secret();
        buffer.register_secret(&secret);
        buffer.register_secret(&secret);
        buffer.register_secret("short");
        buffer.push(
            LogLevel::Info,
            &format!("relay::{secret}"),
            &format!("auth {secret} ok"),
        );
        buffer.push(LogLevel::Info, "test", "short stays");
        let entries = buffer.snapshot(None, 10);
        assert!(
            entries[1].target == "relay::[redacted]",
            "target must be masked"
        );
        assert!(
            entries[1].message == "auth [redacted] ok",
            "message must be masked"
        );
        assert!(
            entries[0].message == "short stays",
            "short values are not registered"
        );
        let text = buffer.render_text(None);
        assert!(
            !text.contains(&secret),
            "download must not contain a registered value"
        );
        assert!(text.contains("info relay::[redacted] auth [redacted] ok\n"));
    }

    #[test]
    fn log_buffer_masks_containing_secrets_longest_first() {
        let shorter = test_secret();
        let longer = format!("prefix-{shorter}-suffix");
        for secrets in [[&shorter, &longer], [&longer, &shorter]] {
            let buffer = LogBuffer::new();
            for secret in secrets {
                buffer.register_secret(secret);
            }
            buffer.push(
                LogLevel::Info,
                &longer,
                &format!("{longer} {shorter} {longer}"),
            );
            let entries = buffer.snapshot(None, 1);
            assert!(
                entries[0].target == "[redacted]",
                "containing target must be fully masked"
            );
            assert!(
                entries[0].message == "[redacted] [redacted] [redacted]",
                "containing and repeated values must be fully masked"
            );
            assert!(
                !buffer.render_text(None).contains("suffix"),
                "download must mask the whole value"
            );
        }
    }

    #[test]
    fn log_buffer_masks_overlapping_distinct_secrets_in_every_output() {
        let longer_part = format!("{}{}", test_secret(), test_secret());
        let shared = test_secret();
        let shorter_part = test_secret();
        for (prefix, suffix) in [(&longer_part, &shorter_part), (&shorter_part, &longer_part)] {
            let first = format!("{prefix}{shared}");
            let second = format!("{shared}{suffix}");
            for secrets in [[&first, &second], [&second, &first]] {
                let buffer = LogBuffer::new();
                for secret in secrets {
                    buffer.register_secret(secret);
                }
                let input = format!("{prefix}{shared}{suffix}");
                buffer.push(
                    LogLevel::Info,
                    &format!("relay::{input}"),
                    &format!("auth {input} ok"),
                );
                let entries = buffer.snapshot(None, 1);
                let text = buffer.render_text(None);
                let target_masked = entries[0].target == "relay::[redacted]";
                let message_masked = entries[0].message == "auth [redacted] ok";
                let download_masked = text
                    == format!(
                        "{} info relay::[redacted] auth [redacted] ok\n",
                        entries[0].timestamp_ms
                    );
                assert!(
                    target_masked && message_masked && download_masked,
                    "distinct overlapping values must be fully masked in every output"
                );
            }
        }
    }

    #[test]
    fn log_buffer_masks_overlapping_occurrences_of_the_same_secret_in_every_output() {
        for unit in [test_secret(), format!("\u{e9}{}\u{1f980}", test_secret())] {
            for repetitions in [3, 5] {
                let buffer = LogBuffer::new();
                buffer.register_secret(&unit.repeat(2));
                let input = unit.repeat(repetitions);
                buffer.push(
                    LogLevel::Info,
                    &format!("relay::{input}"),
                    &format!("auth {input} ok"),
                );
                let entries = buffer.snapshot(None, 1);
                let text = buffer.render_text(None);
                let target_masked = entries[0].target == "relay::[redacted]";
                let message_masked = entries[0].message == "auth [redacted] ok";
                let download_masked = text
                    == format!(
                        "{} info relay::[redacted] auth [redacted] ok\n",
                        entries[0].timestamp_ms
                    );
                assert!(
                    target_masked && message_masked && download_masked,
                    "self-overlapping values must be fully masked in every output"
                );
            }
        }
    }

    #[test]
    fn log_buffer_masks_overlapping_chains_without_hiding_unmatched_text() {
        let parts = [test_secret(), test_secret(), test_secret(), test_secret()];
        let buffer = LogBuffer::new();
        for pair in parts.windows(2) {
            buffer.register_secret(&pair.concat());
        }
        let input = format!(
            "before {} gap {}{} after",
            parts.concat(),
            parts[1],
            parts[2]
        );
        buffer.push(LogLevel::Warn, &input, &input);
        let entries = buffer.snapshot(None, 1);
        let text = buffer.render_text(None);
        let target_masked = entries[0].target == "before [redacted] gap [redacted] after";
        let message_masked = entries[0].message == "before [redacted] gap [redacted] after";
        let download_masked = text
            == format!(
                "{} warn before [redacted] gap [redacted] after before [redacted] gap [redacted] after\n",
                entries[0].timestamp_ms
            );
        assert!(
            target_masked && message_masked && download_masked,
            "overlapping chains must be masked while unmatched text stays intact"
        );
    }

    #[test]
    fn log_buffer_secret_threshold_is_eight_bytes_not_characters() {
        let buffer = LogBuffer::new();
        let seven = "s".repeat(7);
        let eight = "t".repeat(8);
        let multibyte = "\u{e9}".repeat(4);
        for secret in ["", &seven, &eight, &multibyte] {
            buffer.register_secret(secret);
        }
        let text = format!("{seven}:{eight}:{multibyte}");
        buffer.push(LogLevel::Info, &text, &text);
        let entries = buffer.snapshot(None, 1);
        assert!(
            entries[0].target == "sssssss:[redacted]:[redacted]",
            "target threshold must use bytes"
        );
        assert!(
            entries[0].message == "sssssss:[redacted]:[redacted]",
            "message threshold must use bytes"
        );
    }

    #[test]
    fn log_buffer_registers_all_config_secret_variants() {
        let buffer = LogBuffer::new();
        buffer.register_config_secrets(&Config::default());
        let secrets: Vec<_> = (0..7).map(|_| test_secret()).collect();
        let mut config = Config::default();
        config.relay.token = secrets[0].clone();
        config.relay.password = secrets[1].clone();
        config.web.jwt_secret = Some(secrets[2].clone());
        config.endpoints = vec![
            EndpointConfig {
                auth: EndpointAuth::Token {
                    token: secrets[3].clone(),
                },
                ..EndpointConfig::default()
            },
            EndpointConfig {
                auth: EndpointAuth::Basic {
                    user: "operator".into(),
                    pass: secrets[4].clone(),
                },
                ..EndpointConfig::default()
            },
            EndpointConfig {
                auth: EndpointAuth::Token {
                    token: secrets[5].clone(),
                },
                ..EndpointConfig::default()
            },
            EndpointConfig {
                auth: EndpointAuth::Basic {
                    user: "operator".into(),
                    pass: secrets[6].clone(),
                },
                ..EndpointConfig::default()
            },
        ];
        buffer.register_config_secrets(&config);
        let values = secrets.join(" ");
        buffer.push(LogLevel::Info, &values, &values);
        let entries = buffer.snapshot(None, 1);
        let expected = ["[redacted]"; 7].join(" ");
        assert!(
            entries[0].target == expected,
            "every configured target value must be masked"
        );
        assert!(
            entries[0].message == expected,
            "every configured message value must be masked"
        );
        let text = buffer.render_text(None);
        assert!(
            secrets.iter().all(|secret| !text.contains(secret)),
            "configured values must not appear in downloads"
        );
    }

    #[test]
    fn log_buffer_secret_registry_stays_within_the_count_cap() {
        let buffer = LogBuffer::new();
        for _ in 0..(MAX_REGISTERED_SECRETS * 4) {
            buffer.register_secret(&test_secret());
        }
        let secrets = buffer
            .secrets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(secrets.order.len() <= MAX_REGISTERED_SECRETS);
        assert!(secrets.bytes <= MAX_REGISTERED_SECRET_BYTES);
        assert_eq!(
            secrets.bytes,
            secrets
                .order
                .iter()
                .map(|known| known.value.len())
                .sum::<usize>(),
            "byte accounting must match the retained values"
        );
    }

    #[test]
    fn log_buffer_secret_registry_stays_within_the_byte_cap() {
        let buffer = LogBuffer::new();
        let padding = "x".repeat(1024);
        for i in 0..MAX_REGISTERED_SECRETS {
            buffer.register_secret(&format!("{i:08}{padding}"));
        }
        let secrets = buffer
            .secrets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(secrets.order.len() <= MAX_REGISTERED_SECRETS);
        assert!(secrets.bytes <= MAX_REGISTERED_SECRET_BYTES);
        assert_eq!(
            secrets.bytes,
            secrets
                .order
                .iter()
                .map(|known| known.value.len())
                .sum::<usize>(),
            "byte accounting must match the retained values"
        );
        assert!(
            secrets.order.len() < MAX_REGISTERED_SECRETS,
            "the byte cap binds before the count cap for large values"
        );
    }

    #[test]
    fn log_buffer_retiring_a_secret_re_redacts_retained_entries_first() {
        let buffer = LogBuffer::new();
        let oldest = test_secret();
        buffer.register_secret(&oldest);
        buffer
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(LogEntry {
                timestamp_ms: 0,
                level: LogLevel::Info,
                target: "test".into(),
                message: format!("retained {oldest} value"),
            });
        for _ in 0..MAX_REGISTERED_SECRETS {
            buffer.register_secret(&test_secret());
        }
        let text = buffer.render_text(None);
        assert!(text.contains("retained"), "the entry is still retained");
        assert!(
            !text.contains(&oldest),
            "a retired value must be re-redacted out of retained entries"
        );
        let secrets = buffer
            .secrets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(
            !secrets.order.iter().any(|known| known.value == oldest),
            "the oldest value is retired at the count cap"
        );
    }

    #[test]
    fn log_buffer_registering_a_secret_masks_entries_already_retained() {
        let buffer = LogBuffer::new();
        let secret = test_secret();
        buffer.push(
            LogLevel::Info,
            &format!("relay::{secret}"),
            &format!("auth {secret} ok"),
        );
        assert!(
            buffer.render_text(None).contains(&secret),
            "an unregistered value is retained verbatim"
        );
        buffer.register_secret(&secret);
        let entries = buffer.snapshot(None, 1);
        assert!(entries[0].target == "relay::[redacted]");
        assert!(entries[0].message == "auth [redacted] ok");
        assert!(
            !buffer.render_text(None).contains(&secret),
            "the registration reaches entries already in the ring"
        );
    }

    #[test]
    fn log_buffer_reregistering_a_secret_refreshes_its_retirement_order() {
        let buffer = LogBuffer::new();
        let refreshed = test_secret();
        buffer.register_secret(&refreshed);
        for _ in 0..(MAX_REGISTERED_SECRETS - 1) {
            buffer.register_secret(&test_secret());
        }
        buffer.register_secret(&refreshed);
        buffer.register_secret(&test_secret());
        let secrets = buffer
            .secrets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(secrets.order.len(), MAX_REGISTERED_SECRETS);
        assert!(
            secrets.order.iter().any(|known| known.value == refreshed),
            "a re-registered value is refreshed instead of retired first"
        );
    }

    #[test]
    fn log_buffer_active_config_secrets_survive_the_registry_caps() {
        let buffer = LogBuffer::new();
        for _ in 0..MAX_REGISTERED_SECRETS {
            buffer.register_secret(&test_secret());
        }
        let long_lived = test_secret();
        let mut config = Config::default();
        config.relay.token = long_lived.clone();
        buffer.register_config_secrets(&config);
        for _ in 0..(MAX_REGISTERED_SECRETS * 2) {
            buffer.register_secret(&test_secret());
        }
        let secrets = buffer
            .secrets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(secrets.order.len() <= MAX_REGISTERED_SECRETS);
        assert!(secrets.bytes <= MAX_REGISTERED_SECRET_BYTES);
        assert_eq!(
            secrets.bytes,
            secrets
                .order
                .iter()
                .map(|known| known.value.len())
                .sum::<usize>(),
            "byte accounting must match the retained values"
        );
        assert!(
            secrets
                .order
                .iter()
                .any(|known| known.value == long_lived && known.pinned),
            "the active config value stays registered and pinned at the cap"
        );
        drop(secrets);
        buffer.push(LogLevel::Info, "relay", &format!("auth {long_lived} ok"));
        let entries = buffer.snapshot(None, 1);
        assert!(
            entries[0].message == "auth [redacted] ok",
            "an active value must still mask new log lines at the cap"
        );
        assert!(
            !buffer.render_text(None).contains(&long_lived),
            "downloads must never expose an active value"
        );
    }

    #[test]
    fn log_buffer_registering_a_config_replaces_the_active_set() {
        let buffer = LogBuffer::new();
        let retired = test_secret();
        let active = test_secret();
        let mut first = Config::default();
        first.relay.token = retired.clone();
        buffer.register_config_secrets(&first);
        let mut second = Config::default();
        second.relay.token = active.clone();
        buffer.register_config_secrets(&second);
        for _ in 0..MAX_REGISTERED_SECRETS {
            buffer.register_secret(&test_secret());
        }
        let secrets = buffer
            .secrets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(
            !secrets.order.iter().any(|known| known.value == retired),
            "a rotation replaced by the next config must not stay pinned"
        );
        assert!(
            secrets
                .order
                .iter()
                .any(|known| known.value == active && known.pinned),
            "only the latest config value stays active"
        );
    }

    #[test]
    fn log_buffer_caps_hold_when_every_registered_value_is_active() {
        let buffer = LogBuffer::new();
        let tokens: Vec<_> = (0..(MAX_REGISTERED_SECRETS + 8))
            .map(|_| test_secret())
            .collect();
        let config = Config {
            endpoints: tokens
                .iter()
                .map(|token| EndpointConfig {
                    auth: EndpointAuth::Token {
                        token: token.clone(),
                    },
                    ..EndpointConfig::default()
                })
                .collect(),
            ..Config::default()
        };
        buffer.register_config_secrets(&config);
        let secrets = buffer
            .secrets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert_eq!(
            secrets.order.len(),
            MAX_REGISTERED_SECRETS,
            "the count cap holds even when every value is active"
        );
        assert!(secrets.bytes <= MAX_REGISTERED_SECRET_BYTES);
        assert!(
            secrets.order.iter().all(|known| known.pinned),
            "retained values are the active config's"
        );
        assert!(
            secrets
                .order
                .iter()
                .any(|known| known.value == tokens[tokens.len() - 1]),
            "the newest active value is retained"
        );
    }

    #[test]
    fn log_buffer_does_not_register_a_secret_larger_than_the_byte_budget() {
        let buffer = LogBuffer::new();
        buffer.register_secret(&"x".repeat(MAX_REGISTERED_SECRET_BYTES + 1));
        let secrets = buffer
            .secrets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(secrets.order.is_empty());
        assert_eq!(secrets.bytes, 0);
    }

    #[test]
    fn log_buffer_long_messages_are_truncated_to_the_limit() {
        let buffer = LogBuffer::new();
        buffer.push(LogLevel::Info, "test", &"x".repeat(LOG_MESSAGE_LIMIT + 100));
        assert_eq!(buffer.snapshot(None, 1)[0].message.len(), LOG_MESSAGE_LIMIT);
    }

    #[test]
    fn log_buffer_does_not_retain_oversized_message_allocations() {
        let buffer = LogBuffer::new();
        buffer.push(LogLevel::Info, "test", &"x".repeat(LOG_MESSAGE_LIMIT * 32));
        let entries = buffer
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(
            entries[0].message.capacity() <= LOG_MESSAGE_LIMIT,
            "truncation must not retain the oversized input allocation"
        );
    }

    #[test]
    fn log_buffer_truncates_on_a_utf8_character_boundary() {
        let buffer = LogBuffer::new();
        let message = format!("x{}", "\u{1f980}".repeat(LOG_MESSAGE_LIMIT / 4 + 1));
        buffer.push(LogLevel::Info, "test", &message);
        let entries = buffer.snapshot(None, 1);
        assert_eq!(entries[0].message.len(), LOG_MESSAGE_LIMIT - 3);
        assert_eq!(entries[0].message.chars().count(), LOG_MESSAGE_LIMIT / 4);
        assert!(entries[0].message.starts_with('x'));
    }

    #[test]
    fn log_buffer_masks_secrets_before_truncating_messages() {
        let buffer = LogBuffer::new();
        let secret = test_secret();
        buffer.register_secret(&secret);
        let prefix = "x".repeat(LOG_MESSAGE_LIMIT - 10);
        buffer.push(LogLevel::Info, &secret, &format!("{prefix}{secret} tail"));
        let entries = buffer.snapshot(None, 1);
        assert!(entries[0].target == "[redacted]", "target must be masked");
        assert!(
            entries[0].message == format!("{prefix}[redacted]"),
            "a value crossing the limit must be masked before truncation"
        );
        assert!(
            !buffer.render_text(None).contains(&secret[..8]),
            "download must not expose a truncated secret prefix"
        );
    }

    #[test]
    fn log_buffer_render_text_is_oldest_first_with_a_minimum_level() {
        let buffer = LogBuffer::new();
        buffer.push(LogLevel::Debug, "first", "debug");
        buffer.push(LogLevel::Warn, "second", "warn");
        buffer.push(LogLevel::Error, "third", "error");
        let entries = buffer.snapshot(None, 3);
        assert_eq!(
            buffer.render_text(Some(LogLevel::Warn)),
            format!(
                "{} warn second warn\n{} error third error\n",
                entries[1].timestamp_ms, entries[0].timestamp_ms
            )
        );
        assert_eq!(buffer.render_text(None).lines().count(), 3);
    }

    #[test]
    fn log_buffer_render_text_keeps_multiline_fields_on_one_line() {
        let buffer = LogBuffer::new();
        let secret = format!("{}\n{}", test_secret(), test_secret());
        buffer.register_secret(&secret);
        buffer.push(
            LogLevel::Info,
            &format!("worker\r\n{secret}"),
            &format!("first\nsecond\r{secret}"),
        );
        let entries = buffer.snapshot(None, 1);
        let expected = format!(
            "{} info worker\\r\\n[redacted] first\\nsecond\\r[redacted]\n",
            entries[0].timestamp_ms
        );
        let text = buffer.render_text(None);
        assert!(
            text == expected,
            "download must escape line breaks after masking values"
        );
        assert_eq!(text.lines().count(), 1);
    }

    #[test]
    fn log_buffer_stamps_unix_milliseconds_and_returns_independent_snapshots() {
        let buffer = LogBuffer::new();
        let before = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        buffer.push(LogLevel::Info, "test", "original");
        let after = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis();
        let mut entries = buffer.snapshot(None, 1);
        assert!((before..=after).contains(&u128::from(entries[0].timestamp_ms)));
        assert!(entries[0] == entries[0].clone());
        entries[0].target.clear();
        entries[0].message.clear();
        let fresh = buffer.snapshot(None, 1);
        assert_eq!(fresh[0].target, "test");
        assert_eq!(fresh[0].message, "original");
    }

    #[test]
    fn log_buffer_recovers_poisoned_entry_and_secret_locks() {
        let buffer = LogBuffer::new();
        assert!(
            catch_unwind(|| {
                let _entries = buffer
                    .entries
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                panic!("poison entries for recovery test");
            })
            .is_err()
        );
        assert!(
            catch_unwind(|| {
                let _secrets = buffer
                    .secrets
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                panic!("poison secrets for recovery test");
            })
            .is_err()
        );
        let secret = test_secret();
        buffer.register_secret(&secret);
        let mut config = Config::default();
        config.relay.password = test_secret();
        buffer.register_config_secrets(&config);
        buffer.push(LogLevel::Error, &secret, &config.relay.password);
        let entries = buffer.snapshot(None, 1);
        assert!(
            entries[0].target == "[redacted]",
            "poison recovery must preserve target masking"
        );
        assert!(
            entries[0].message == "[redacted]",
            "poison recovery must preserve message masking"
        );
        assert!(
            buffer
                .render_text(None)
                .contains("error [redacted] [redacted]\n")
        );
    }

    #[test]
    fn log_buffer_concurrent_writers_preserve_capacity_and_redaction() {
        let buffer = LogBuffer::new();
        let secret = test_secret();
        buffer.register_secret(&secret);
        thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..LOG_CAPACITY {
                        buffer.register_secret(&secret);
                        buffer.push(LogLevel::Info, &secret, &secret);
                        assert!(buffer.snapshot(None, 1).len() <= 1);
                    }
                });
            }
        });
        let entries = buffer.snapshot(None, usize::MAX);
        assert_eq!(entries.len(), LOG_CAPACITY);
        assert!(
            entries
                .iter()
                .all(|entry| entry.target == "[redacted]" && entry.message == "[redacted]"),
            "concurrent entries must remain masked"
        );
    }
}
