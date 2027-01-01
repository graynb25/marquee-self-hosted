use std::net::SocketAddr;
use std::path::PathBuf;

use super::front_proxy::FrontProxyConfig;
use crate::security::keyring::{Credential, HOST_TMDB_KEY_ENV};
use crate::storage_crypto::APP_SECRET_KEY_ENV;

pub const BIND_ADDR_ENV: &str = "MARQUEE_BIND_ADDR";
pub const DATA_DIR_ENV: &str = "MARQUEE_DATA_DIR";
pub const DIST_DIR_ENV: &str = "MARQUEE_DIST_DIR";
pub const DEFAULT_BIND_ADDR: &str = "127.0.0.1:8787";

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub bind_addr: SocketAddr,
    pub data_dir: PathBuf,
    pub database_path: PathBuf,
    pub dist_dir: PathBuf,
    pub secret_store_path: PathBuf,
    pub front_proxy: FrontProxyConfig,
    pub app_secret_key_present: bool,
    pub host_tmdb_key: Option<Credential>,
}

impl ServerConfig {
    pub fn from_env() -> Result<Self, String> {
        let bind_raw = env_or_default(BIND_ADDR_ENV, DEFAULT_BIND_ADDR);
        let bind_addr: SocketAddr = bind_raw
            .trim()
            .parse()
            .map_err(|_| format!("{BIND_ADDR_ENV} is not a valid socket address"))?;

        let data_dir = data_dir_from_env();
        let dist_dir = resolve_dist_dir()?;
        let app_secret_key_present = std::env::var(APP_SECRET_KEY_ENV)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);

        Ok(Self {
            bind_addr,
            database_path: data_dir.join("marquee.db"),
            secret_store_path: data_dir.join("marquee-secret-store.json"),
            data_dir,
            dist_dir,
            front_proxy: FrontProxyConfig::from_env(),
            app_secret_key_present,
            host_tmdb_key: parse_host_tmdb_key(&env_or_default(HOST_TMDB_KEY_ENV, ""))?,
        })
    }
}

/// The deployment data directory. The server and the local console share it.
pub fn data_dir_from_env() -> PathBuf {
    PathBuf::from(env_or_default(DATA_DIR_ENV, "data"))
}

fn parse_host_tmdb_key(key: &str) -> Result<Option<Credential>, String> {
    if key.is_empty() {
        return Ok(None);
    }
    Credential::from_key(key)
        .map(Some)
        .map_err(|_| format!("{HOST_TMDB_KEY_ENV} is not a valid TMDB key"))
}

fn env_or_default(name: &str, default: &str) -> String {
    match std::env::var(name) {
        Ok(value) if !value.trim().is_empty() => value,
        _ => default.to_string(),
    }
}

fn resolve_dist_dir() -> Result<PathBuf, String> {
    if let Ok(value) = std::env::var(DIST_DIR_ENV) {
        if !value.trim().is_empty() {
            let path = PathBuf::from(value);
            if path.join("index.html").is_file() {
                let _ = path;
                return Ok(path);
            }
            return Err(format!(
                "{DIST_DIR_ENV} does not point at a folder containing index.html"
            ));
        }
    }
    let mut candidates = vec![PathBuf::from("dist")];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("dist"));
            if let Some(parent) = dir.parent() {
                candidates.push(parent.join("dist"));
            }
        }
    }
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("dist"),
    );
    for candidate in &candidates {
        if candidate.join("index.html").is_file() {
            return Ok(candidate.clone());
        }
    }
    Err("dist folder containing index.html was not found; set MARQUEE_DIST_DIR".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_malformed_host_tmdb_key_stops_startup() {
        assert!(parse_host_tmdb_key("").expect("unset").is_none());
        assert!(parse_host_tmdb_key("0123456789abcdef")
            .expect("key")
            .is_some());
        assert!(parse_host_tmdb_key("short").is_err());
    }
}
