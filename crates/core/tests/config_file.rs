use std::path::{Path, PathBuf};

use proxy_pool_core::config::{Config, config_path_from};
use proxy_pool_core::error::Error;

#[test]
fn save_then_load_roundtrips() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let cfg = Config::default();
    cfg.save(&path).unwrap();
    assert_eq!(Config::load(&path).unwrap(), cfg);
}

#[cfg(unix)]
#[test]
fn saved_config_is_0600() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    Config::default().save(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[test]
fn invalid_toml_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "schema = [").unwrap();
    assert!(matches!(Config::load(&path), Err(Error::Toml(_))));
}

#[test]
fn missing_file_is_io_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(matches!(
        Config::load(&dir.path().join("nope.toml")),
        Err(Error::Io(_))
    ));
}

#[test]
fn xdg_wins_over_home() {
    let p = config_path_from(Some(Path::new("/xdg")), Some(Path::new("/home/u"))).unwrap();
    assert_eq!(p, PathBuf::from("/xdg/proxy-pool/config.toml"));
    let p = config_path_from(None, Some(Path::new("/home/u"))).unwrap();
    assert_eq!(p, PathBuf::from("/home/u/.config/proxy-pool/config.toml"));
    assert!(config_path_from(None, None).is_none());
}
