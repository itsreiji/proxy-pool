//! Shared application state and the atomic config store.

use std::{
    path::PathBuf,
    sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard},
    time::Instant,
};

use proxy_pool_core::{config::Config, error::Error};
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

// `SharedRuntime` holds two `Arc`s and `AuthState` shares its rate limiter;
// cloning the state shares them rather than rebuilding them.
impl Clone for AppState {
    fn clone(&self) -> Self {
        Self {
            auth: self.auth.clone(),
            config: Arc::clone(&self.config),
            config_path: self.config_path.clone(),
            shared: SharedRuntime {
                health: Arc::clone(&self.shared.health),
                stats: Arc::clone(&self.shared.stats),
            },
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
        let store = ConfigStore {
            config: Arc::new(RwLock::new(config)),
            path: path.clone(),
        };
        let auth = AuthState::from_store(&store)
            .map_err(|error| Error::Invalid(format!("web auth: {error}")))?;
        Ok(Self {
            auth,
            config: store.config,
            config_path: path,
            shared: SharedRuntime {
                health: Arc::clone(&shared.health),
                stats: Arc::clone(&shared.stats),
            },
            started: Instant::now(),
            version: env!("CARGO_PKG_VERSION"),
        })
    }

    /// A handle to the same config cell, for mutations and snapshots.
    pub fn store(&self) -> ConfigStore {
        ConfigStore {
            config: Arc::clone(&self.config),
            path: self.config_path.clone(),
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
        candidate.validate().map_err(ApiError::from)?;
        candidate.save(&self.path).map_err(|error| {
            tracing::error!(%error, "failed to save the config");
            ApiError::Internal("failed to save the config".into())
        })?;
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
    use std::{fs, path::PathBuf, sync::Arc, time::Instant};

    use proxy_pool_core::{
        config::{Capability, Config, EndpointAuth, EndpointConfig},
        health::HealthStatus,
    };
    use proxy_pool_proxy::pool::SharedRuntime;
    use tempfile::TempDir;

    use super::ConfigStore;
    use crate::{ApiError, AppState};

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
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("a temp dir");
        let state = test_state(&dir);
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
