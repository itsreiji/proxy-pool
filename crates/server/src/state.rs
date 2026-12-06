//! Shared application state and the atomic config store.

use std::{
    path::PathBuf,
    sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard},
    time::Instant,
};

use proxy_pool_core::{config::Config, error::Error, observability::LogBuffer};
use proxy_pool_proxy::pool::SharedRuntime;

use crate::{auth::AuthState, error::ApiError};

/// Everything a request handler needs: the loaded config, where it is saved,
/// the shared health/stats runtime, the web auth state and the process
/// identity.
pub struct AppState {
    pub auth: AuthState,
    pub config: Arc<RwLock<Config>>,
    pub config_path: PathBuf,
    pub shared: SharedRuntime,
    pub started: Instant,
    pub version: &'static str,
}

// Clones share the whole runtime and the auth rate limiter.
impl Clone for AppState {
    fn clone(&self) -> Self {
        Self {
            auth: self.auth.clone(),
            config: Arc::clone(&self.config),
            config_path: self.config_path.clone(),
            shared: self.shared.clone(),
            started: self.started,
            version: self.version,
        }
    }
}

impl AppState {
    /// Loads and validates the config at `path`.
    ///
    /// The web JWT secret is generated and persisted here on first start; a
    /// failed save is an error so the server never runs with an ephemeral
    /// secret.
    pub fn load(path: PathBuf) -> Result<Self, Error> {
        let config = Config::load(&path)?;
        Self::from_config(config, path)
    }

    /// Builds the state over an already-loaded config with a fresh shared
    /// runtime.
    pub fn from_config(config: Config, path: PathBuf) -> Result<Self, Error> {
        let shared = SharedRuntime::from_config(&config);
        Self::from_config_with_runtime(config, path, &shared)
    }

    /// Builds the state over an already-loaded config and an existing shared
    /// runtime, so the proxy, the health monitor and the console all observe
    /// one health and stats state.
    pub fn from_config_with_runtime(
        config: Config,
        path: PathBuf,
        shared: &SharedRuntime,
    ) -> Result<Self, Error> {
        shared.logs.register_config_secrets(&config);
        let store = ConfigStore {
            config: Arc::new(RwLock::new(config)),
            path: path.clone(),
            logs: Some(Arc::clone(&shared.logs)),
            #[cfg(test)]
            after_register: None,
        };
        let auth = AuthState::from_store(&store)
            .map_err(|error| Error::Invalid(format!("web auth: {error}")))?;
        Ok(Self {
            auth,
            config: store.config,
            config_path: path,
            shared: shared.clone(),
            started: Instant::now(),
            version: env!("CARGO_PKG_VERSION"),
        })
    }

    /// A handle to the same config cell, for mutations and snapshots.
    pub fn store(&self) -> ConfigStore {
        ConfigStore {
            config: Arc::clone(&self.config),
            path: self.config_path.clone(),
            logs: Some(Arc::clone(&self.shared.logs)),
            #[cfg(test)]
            after_register: None,
        }
    }
}

/// The single writer of the running config.
///
/// Every mutation is applied to a clone, validated, saved atomically and only
/// then swapped into memory, so a failed save can never leave memory and disk
/// diverged.
///
/// The lock is not reentrant: a closure passed to [`ConfigStore::mutate`] must
/// not call [`ConfigStore::snapshot`] or [`ConfigStore::mutate`] on the same
/// store, or it deadlocks.
#[derive(Clone)]
pub struct ConfigStore {
    config: Arc<RwLock<Config>>,
    path: PathBuf,
    logs: Option<Arc<LogBuffer>>,
    /// Test-only observation point inside the mutation window, after the
    /// candidate secrets are registered and before validation/save/publish.
    #[cfg(test)]
    after_register: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl ConfigStore {
    /// A consistent copy of the running config under a read lock.
    ///
    /// A poisoned lock (a closure panicked while mutating) is recovered: the
    /// config is only swapped after a successful save, so the contents are
    /// still consistent.
    pub fn snapshot(&self) -> Config {
        self.read().clone()
    }

    /// Clones, mutates, validates, saves atomically, then swaps.
    ///
    /// On any error memory is unchanged: a save failure leaves the running
    /// config exactly as it was. This does blocking file I/O, so async callers
    /// use [`ConfigStore::mutate_async`] instead.
    pub fn mutate<T>(
        &self,
        mutate: impl FnOnce(&mut Config) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        let mut guard = self.write();
        let mut candidate = guard.clone();
        let value = mutate(&mut candidate)?;
        // Register before diagnostics or publication; failed candidates may
        // leave harmless extra redactions, but never a window for a raw value.
        if let Some(logs) = &self.logs {
            logs.register_config_secrets(&candidate);
        }
        #[cfg(test)]
        if let Some(after_register) = &self.after_register {
            after_register();
        }
        if let Err(error) = candidate.validate().map_err(ApiError::from) {
            // The rejected candidate never becomes active, so pin the running
            // config again: its values can still appear in log lines.
            if let Some(logs) = &self.logs {
                logs.register_config_secrets(&guard);
            }
            return Err(error);
        }
        if let Err(error) = candidate.save(&self.path) {
            tracing::error!(%error, "failed to save the config");
            // The rejected candidate never becomes active, so pin the running
            // config again: its values can still appear in log lines.
            if let Some(logs) = &self.logs {
                logs.register_config_secrets(&guard);
            }
            return Err(ApiError::Internal("failed to save the config".into()));
        }
        *guard = candidate;
        Ok(value)
    }

    /// [`ConfigStore::mutate`] on a blocking thread, so a handler never blocks
    /// the async runtime on the config file write.
    pub async fn mutate_async<T>(
        &self,
        mutate: impl FnOnce(&mut Config) -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError>
    where
        T: Send + 'static,
    {
        let store = self.clone();
        match tokio::task::spawn_blocking(move || store.mutate(mutate)).await {
            Ok(result) => result,
            // The closure panicked; its message is not forwarded because it
            // may quote config contents.
            Err(_) => Err(ApiError::Internal("config task failed".into())),
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, Config> {
        self.config.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, Config> {
        self.config.write().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fmt, fs,
        path::PathBuf,
        sync::{Arc, Barrier},
        time::Instant,
    };

    use proxy_pool_core::{
        config::{Capability, Config, EndpointAuth, EndpointConfig},
        health::HealthStatus,
        observability::{LogBuffer, LogLevel, MAX_REGISTERED_SECRETS},
    };
    use proxy_pool_proxy::pool::SharedRuntime;
    use tempfile::TempDir;
    use tracing_subscriber::prelude::*;

    use super::ConfigStore;
    use crate::{ApiError, AppState};

    struct BufferLayer {
        logs: Arc<LogBuffer>,
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for BufferLayer {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut message = String::new();
            event.record(&mut MessageVisitor(&mut message));
            let level = match *event.metadata().level() {
                tracing::Level::TRACE => LogLevel::Trace,
                tracing::Level::DEBUG => LogLevel::Debug,
                tracing::Level::INFO => LogLevel::Info,
                tracing::Level::WARN => LogLevel::Warn,
                tracing::Level::ERROR => LogLevel::Error,
            };
            self.logs.push(level, event.metadata().target(), &message);
        }
    }

    struct MessageVisitor<'a>(&'a mut String);

    impl MessageVisitor<'_> {
        fn append(&mut self, field: &tracing::field::Field, value: &str) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            self.0.push_str(field.name());
            self.0.push('=');
            self.0.push_str(value);
        }
    }

    impl tracing::field::Visit for MessageVisitor<'_> {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            self.append(field, value);
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
            self.append(field, &format!("{value:?}"));
        }
    }

    fn test_config() -> Config {
        let mut config = Config::default();
        config.web.bind = "127.0.0.1:0".parse().expect("a loopback address");
        config
    }

    fn test_state(dir: &TempDir) -> AppState {
        let path = dir.path().join("config.toml");
        test_config().save(&path).expect("the config saves");
        AppState::load(path).expect("the state loads")
    }

    fn read_only_state() -> (TempDir, AppState) {
        read_only_state_with(test_config())
    }

    fn read_only_state_with(config: Config) -> (TempDir, AppState) {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("config.toml");
        config.save(&path).expect("the config saves");
        let state = AppState::load(path).expect("the state loads");
        // The config directory becomes unwritable, so the temp file for the
        // atomic save cannot be created. A directory at the temp path keeps
        // the failure deterministic even when the test runs as root, which
        // can write into a read-only directory.
        let mut tmp = state.config_path.as_os_str().to_owned();
        tmp.push(".tmp");
        fs::create_dir(PathBuf::from(tmp)).expect("the temp path is a directory");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500))
            .expect("the directory becomes read-only");
        (dir, state)
    }

    fn manual_endpoint() -> EndpointConfig {
        EndpointConfig {
            id: "ep_0123456789abcdef".into(),
            name: "primary".into(),
            endpoint: "https://relay.example".into(),
            capabilities: vec![Capability::Tunnel],
            auth: EndpointAuth::Token {
                token: "dummy-token".into(),
            },
            ..EndpointConfig::default()
        }
    }

    fn config_with_secrets() -> Config {
        let mut config = test_config();
        config.relay.token = format!("{:032x}", rand::random::<u128>());
        config.relay.username = "operator".into();
        config.relay.password = format!("{:032x}", rand::random::<u128>());
        config.web.jwt_secret = Some(format!("{:064x}", rand::random::<u128>()));
        let mut token_endpoint = manual_endpoint();
        token_endpoint.auth = EndpointAuth::Token {
            token: format!("{:032x}", rand::random::<u128>()),
        };
        let basic_endpoint = EndpointConfig {
            id: "ep_fedcba9876543210".into(),
            name: "secondary".into(),
            auth: EndpointAuth::Basic {
                user: "operator".into(),
                pass: format!("{:032x}", rand::random::<u128>()),
            },
            ..manual_endpoint()
        };
        config.endpoints = vec![token_endpoint, basic_endpoint];
        config
    }

    fn assert_config_values_masked(logs: &LogBuffer, config: &Config) {
        let mut secrets = vec![config.relay.token.as_str(), config.relay.password.as_str()];
        if let Some(secret) = &config.web.jwt_secret {
            secrets.push(secret);
        }
        for endpoint in &config.endpoints {
            secrets.push(match &endpoint.auth {
                EndpointAuth::Token { token } => token,
                EndpointAuth::Basic { pass, .. } => pass,
            });
        }
        for secret in secrets.into_iter().filter(|secret| !secret.is_empty()) {
            logs.push(LogLevel::Info, secret, secret);
            let entries = logs.snapshot(None, 1);
            assert!(
                entries[0].target == "[redacted]" && entries[0].message == "[redacted]",
                "configured values must be masked immediately in the shared buffer"
            );
            assert!(
                !logs.render_text(None).contains(secret),
                "downloads must not retain configured values"
            );
        }
    }

    #[test]
    fn app_state_registers_supplied_config_secrets_with_an_existing_runtime() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let config = config_with_secrets();
        let logs = Arc::new(LogBuffer::new());
        let shared = SharedRuntime::with_logs(&test_config(), Arc::clone(&logs));
        let state =
            AppState::from_config_with_runtime(config, dir.path().join("config.toml"), &shared)
                .expect("state with existing runtime");
        assert!(Arc::ptr_eq(&state.shared.logs, &logs));
        assert_config_values_masked(&logs, &state.store().snapshot());
    }

    #[test]
    fn app_state_registers_generated_jwt_before_returning_and_preserves_restart_auth() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);
        let config = state.store().snapshot();
        assert!(
            config
                .web
                .jwt_secret
                .as_ref()
                .is_some_and(|secret| secret.len() == 64)
        );
        assert_config_values_masked(&state.shared.logs, &config);
        let token = state
            .auth
            .issue(std::time::SystemTime::now())
            .expect("a local session")
            .0;
        let restarted = AppState::load(state.config_path.clone()).expect("state restarts");
        assert!(
            restarted.auth.verify(&token).is_some(),
            "restart retains the persisted session key"
        );
        assert_config_values_masked(&restarted.shared.logs, &restarted.store().snapshot());
    }

    #[test]
    fn config_store_registers_saved_and_retired_secrets_without_hot_reloading_auth() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let before = config_with_secrets();
        let state = AppState::from_config(before.clone(), dir.path().join("config.toml"))
            .expect("state starts");
        let token = state
            .auth
            .issue(std::time::SystemTime::now())
            .expect("a local session")
            .0;
        let candidate = config_with_secrets();
        state
            .clone()
            .store()
            .mutate(|config| {
                *config = candidate.clone();
                Ok(())
            })
            .expect("config saves");
        assert_config_values_masked(&state.shared.logs, &candidate);
        assert_config_values_masked(&state.shared.logs, &before);
        let persisted = Config::load(&state.config_path).expect("persisted config");
        assert!(
            persisted == candidate,
            "disk holds the candidate without printing its values"
        );
        assert!(
            state.store().snapshot() == candidate,
            "memory holds the persisted candidate"
        );
        assert!(
            state.auth.verify(&token).is_some(),
            "running auth is fixed until restart"
        );
        let restarted = AppState::load(state.config_path.clone()).expect("state restarts");
        assert!(
            restarted.auth.verify(&token).is_none(),
            "restart applies the saved session key"
        );
    }

    #[test]
    fn config_store_failed_save_keeps_disk_memory_and_auth_unchanged() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, state) = read_only_state();
        let before = state.store().snapshot();
        let token = state
            .auth
            .issue(std::time::SystemTime::now())
            .expect("a local session")
            .0;
        let candidate = config_with_secrets();
        let result = state.store().mutate(|config| {
            *config = candidate.clone();
            Ok(())
        });
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
            .expect("the directory is writable again");
        assert!(result.is_err(), "the blocked atomic save fails");
        assert!(
            state.store().snapshot() == before,
            "failed save does not publish a candidate"
        );
        assert!(
            Config::load(&state.config_path).expect("original file") == before,
            "failed save preserves disk"
        );
        assert!(
            state.auth.verify(&token).is_some(),
            "failed save preserves running auth"
        );
        assert_config_values_masked(&state.shared.logs, &candidate);
    }

    #[test]
    fn config_store_published_secrets_survive_registry_pressure() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);
        let candidate = config_with_secrets();
        state
            .store()
            .mutate(|config| {
                *config = candidate.clone();
                Ok(())
            })
            .expect("config saves");
        for _ in 0..(MAX_REGISTERED_SECRETS * 2) {
            state
                .shared
                .logs
                .register_secret(&format!("{:032x}", rand::random::<u128>()));
        }
        assert_config_values_masked(&state.shared.logs, &candidate);
    }

    #[test]
    fn config_store_rejected_candidate_keeps_the_running_secrets_active() {
        use std::os::unix::fs::PermissionsExt;

        let running = config_with_secrets();
        let (dir, state) = read_only_state_with(running.clone());
        let result = state.store().mutate(|config| {
            *config = config_with_secrets();
            Ok(())
        });
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
            .expect("the directory is writable again");
        assert!(result.is_err(), "the blocked atomic save fails");
        for _ in 0..(MAX_REGISTERED_SECRETS * 2) {
            state
                .shared
                .logs
                .register_secret(&format!("{:032x}", rand::random::<u128>()));
        }
        assert_config_values_masked(&state.shared.logs, &running);
    }

    #[test]
    fn config_store_published_values_are_registered_for_concurrent_readers() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);
        let store = state.store();
        let (published, ready) = std::sync::mpsc::sync_channel(0);
        std::thread::scope(|scope| {
            let store = &store;
            let logs = &state.shared.logs;
            let reader = scope.spawn(move || {
                for _ in 0..16 {
                    ready.recv().expect("a candidate was published");
                    assert_config_values_masked(logs, &store.snapshot());
                }
            });
            for _ in 0..16 {
                store
                    .mutate(|config| {
                        *config = config_with_secrets();
                        Ok(())
                    })
                    .expect("candidate saves");
                published.send(()).expect("reader receives the publication");
            }
            reader.join().expect("reader checks all published values");
        });
    }

    #[test]
    fn config_store_publishes_only_after_candidate_secrets_are_registered() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);
        let candidate = config_with_secrets();
        let published_secret = candidate.relay.token.clone();
        let logs = Arc::clone(&state.shared.logs);
        let inside = Arc::new(Barrier::new(2));
        let logged = Arc::new(Barrier::new(2));
        let store = ConfigStore {
            after_register: Some(Arc::new({
                let inside = Arc::clone(&inside);
                let logged = Arc::clone(&logged);
                move || {
                    inside.wait();
                    logged.wait();
                }
            })),
            ..state.store()
        };
        let subscriber = tracing_subscriber::registry().with(BufferLayer {
            logs: Arc::clone(&logs),
        });
        let dispatch = tracing::Dispatch::new(subscriber);
        let still_unpublished = std::thread::scope(|scope| {
            let logger = scope.spawn(|| {
                inside.wait();
                tracing::dispatcher::with_default(&dispatch, || {
                    tracing::info!(
                        target: "state::test",
                        note = %published_secret,
                        "candidate in flight"
                    );
                });
                let still_unpublished = state.config.try_read().is_err();
                logged.wait();
                still_unpublished
            });
            store
                .mutate(|config| {
                    *config = candidate.clone();
                    Ok(())
                })
                .expect("candidate saves");
            logger.join().expect("logger joins")
        });
        assert!(
            still_unpublished,
            "the publication write lock is held while the in-window log is attempted"
        );
        let text = logs.render_text(None);
        assert!(
            !text.contains(&published_secret),
            "a value logged inside the mutation window must already be registered"
        );
        assert!(
            text.contains("note=[redacted]"),
            "the in-window event is retained and masked"
        );
        assert!(
            state.store().snapshot() == candidate,
            "publication still completes after the in-window log"
        );
    }

    struct LoggingDebug;

    impl fmt::Debug for LoggingDebug {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            tracing::info!(
                target: "state::test",
                route = ?Some("direct"),
                attempts = 2_u64,
                "ordinary debug while the config lock is held"
            );
            formatter.write_str("logged")
        }
    }

    #[test]
    fn config_store_nonsensitive_debug_reentry_while_locked_does_not_deadlock() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);
        let logs = Arc::clone(&state.shared.logs);
        let store = ConfigStore {
            after_register: Some(Arc::new(move || {
                let subscriber = tracing_subscriber::registry().with(BufferLayer {
                    logs: Arc::clone(&logs),
                });
                tracing::dispatcher::with_default(&tracing::Dispatch::new(subscriber), || {
                    assert_eq!(format!("{LoggingDebug:?}"), "logged");
                });
            })),
            ..state.store()
        };
        store
            .mutate(|config| {
                config.web.username = "reentered".into();
                Ok(())
            })
            .expect("a nonsensitive log while locked does not deadlock");
        assert_eq!(store.snapshot().web.username, "reentered");
        let text = state.shared.logs.render_text(None);
        assert!(text.contains("ordinary debug while the config lock is held"));
        assert!(text.contains("attempts=2"));
    }

    #[test]
    fn config_store_can_persist_without_an_attached_log_buffer() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);
        let store = ConfigStore {
            logs: None,
            ..state.store()
        };
        store
            .mutate(|config| {
                config.web.username = "without-logs".into();
                Ok(())
            })
            .expect("config saves without optional logging");
        assert_eq!(store.snapshot().web.username, "without-logs");
        assert_eq!(
            Config::load(&state.config_path)
                .expect("saved config")
                .web
                .username,
            "without-logs"
        );
    }

    #[test]
    fn load_reads_the_config_and_keeps_the_path() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("config.toml");
        let mut config = test_config();
        config.web.username = "operator".into();
        config.save(&path).expect("the config saves");

        let state = AppState::load(path.clone()).expect("the state loads");
        assert_eq!(state.config_path, path);
        assert_eq!(
            state.config.read().expect("the lock").web.username,
            "operator",
            "the loaded config is the file's"
        );
        assert_eq!(state.version, env!("CARGO_PKG_VERSION"));
        assert!(
            state.started.elapsed().as_secs() < 60,
            "started is the load instant"
        );
    }

    #[test]
    fn load_rejects_an_invalid_config() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("config.toml");
        let mut config = test_config();
        config.web.username.clear();
        config.save(&path).expect("the config saves unvalidated");
        assert!(AppState::load(path).is_err());
    }

    #[test]
    fn app_state_keeps_the_shared_runtime() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);
        assert_eq!(
            state.shared.health.status("ep_missing"),
            HealthStatus::Unknown,
            "health is shared and usable"
        );
        assert!(
            state.shared.stats.iter().is_empty(),
            "no endpoints are configured"
        );
    }

    #[test]
    fn app_state_construction_and_cloning_share_the_whole_runtime() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let mut config = test_config();
        config.web.jwt_secret = Some("ab".repeat(32));
        let shared = SharedRuntime::from_config(&config);
        let state =
            AppState::from_config_with_runtime(config, dir.path().join("config.toml"), &shared)
                .expect("state with shared runtime");
        let cloned = state.clone();
        for runtime in [&state.shared, &cloned.shared] {
            assert!(Arc::ptr_eq(&shared.health, &runtime.health));
            assert!(Arc::ptr_eq(&shared.stats, &runtime.stats));
            assert!(Arc::ptr_eq(&shared.connections, &runtime.connections));
            assert!(Arc::ptr_eq(&shared.logs, &runtime.logs));
            assert!(Arc::ptr_eq(&shared.overall, &runtime.overall));
            assert!(Arc::ptr_eq(&shared.direct, &runtime.direct));
        }
        let attempt = cloned.shared.attempt(None, Some("pool_new"));
        attempt.begin();
        attempt.failure();
        attempt.end();
        assert_eq!(shared.pool_counters("pool_new").snapshot().failures, 1);
        assert_eq!(
            state.shared.pool_counters("pool_new").snapshot().failures,
            1
        );
        assert_eq!(shared.overall.snapshot().failures, 1);
    }

    #[test]
    fn config_store_mutate_persists_then_swaps() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);

        let returned = state
            .store()
            .mutate(|config| {
                config.endpoints.push(manual_endpoint());
                Ok(config.endpoints.len())
            })
            .expect("the mutation succeeds");
        assert_eq!(returned, 1, "the closure result is returned");
        assert_eq!(
            state.config.read().expect("the lock").endpoints.len(),
            1,
            "memory sees the change"
        );

        let on_disk = Config::load(&state.config_path).expect("the file is valid");
        assert_eq!(
            on_disk.endpoints.len(),
            1,
            "the change is saved atomically to disk"
        );
    }

    #[test]
    fn config_store_failed_save_leaves_memory_unchanged() {
        use std::os::unix::fs::PermissionsExt;

        let (dir, state) = read_only_state();
        let before = state.config.read().expect("the lock").clone();

        let error = state
            .store()
            .mutate(|config| {
                config.endpoints.push(manual_endpoint());
                Ok(())
            })
            .expect_err("the save fails");

        assert_eq!(error.status(), 500, "a failed save is a server error");
        assert_eq!(
            *state.config.read().expect("the lock"),
            before,
            "memory is unchanged after a failed save"
        );
        assert_eq!(
            Config::load(&state.config_path).expect("the file is valid"),
            before,
            "disk is unchanged after a failed save"
        );

        // Let the temp dir clean itself up.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
            .expect("the directory is writable again");
    }

    #[test]
    fn config_store_invalid_mutation_is_rejected_without_saving() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);
        let before = state.config.read().expect("the lock").clone();

        let error = state
            .store()
            .mutate(|config| {
                config.web.username.clear();
                Ok(())
            })
            .expect_err("an invalid config is rejected");

        assert_eq!(error.status(), 400);
        assert_eq!(*state.config.read().expect("the lock"), before);
        let on_disk = Config::load(&state.config_path).expect("the file is untouched");
        assert_eq!(on_disk, before);
    }

    #[test]
    fn config_store_error_from_the_closure_changes_nothing() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);
        let before = state.config.read().expect("the lock").clone();

        let error = state
            .store()
            .mutate(|config| {
                config.endpoints.push(manual_endpoint());
                Err::<(), _>(ApiError::conflict("the endpoint is in use"))
            })
            .expect_err("the closure error is returned");

        assert_eq!(error.status(), 409);
        assert_eq!(*state.config.read().expect("the lock"), before);
    }

    #[test]
    fn config_store_serializes_concurrent_mutations() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);
        let store = state.store();

        std::thread::scope(|scope| {
            let first = scope.spawn(|| {
                store.mutate(|config| {
                    config.web.username = "first".into();
                    Ok(())
                })
            });
            let second = scope.spawn(|| {
                store.mutate(|config| {
                    config.web.username = "second".into();
                    Ok(())
                })
            });
            first
                .join()
                .expect("the first thread joins")
                .expect("first");
            second
                .join()
                .expect("the second thread joins")
                .expect("second");
        });

        let on_disk = Config::load(&state.config_path).expect("the file is valid");
        assert_eq!(
            on_disk.web.username,
            state.config.read().expect("the lock").web.username,
            "disk and memory agree after concurrent mutations"
        );
    }

    #[test]
    fn config_store_shares_the_state_config() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);
        let config: Arc<_> = Arc::clone(&state.config);
        let store = state.store();
        assert!(
            Arc::ptr_eq(&config, &store.config),
            "the store reads and writes the state's config"
        );
        let _: Instant = state.started;
        let _: PathBuf = state.config_path.clone();
        let _: &ConfigStore = &store;
        let _: SharedRuntime = state.shared;
    }

    #[test]
    fn a_panicking_closure_does_not_brick_the_store() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);
        let store = state.store();

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.mutate(|config| -> Result<(), ApiError> {
                config.web.username = "panicked".into();
                panic!("a closure panics while holding the write lock")
            })
        }));
        assert!(panicked.is_err(), "the closure panicked");

        assert_eq!(
            store.snapshot().web.username,
            "admin",
            "the candidate was never swapped into memory"
        );
        store
            .mutate(|config| {
                config.web.username = "recovered".into();
                Ok(())
            })
            .expect("the poisoned lock is recovered");
        assert_eq!(store.snapshot().web.username, "recovered");
        assert_eq!(
            Config::load(&state.config_path)
                .expect("the file is valid")
                .web
                .username,
            "recovered"
        );
    }

    #[tokio::test]
    async fn mutate_async_runs_off_the_runtime_and_persists() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);

        let returned = state
            .store()
            .mutate_async(|config| {
                config.web.username = "async".into();
                Ok(7)
            })
            .await
            .expect("the async mutation succeeds");

        assert_eq!(returned, 7, "the closure result is returned");
        assert_eq!(state.store().snapshot().web.username, "async");
        assert_eq!(
            Config::load(&state.config_path)
                .expect("the file is valid")
                .web
                .username,
            "async"
        );
    }
}
