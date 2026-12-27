#![cfg_attr(test, allow(clippy::disallowed_methods))]

pub mod anilist;
pub mod availability;
pub mod browse;
pub mod calendar;
pub mod db;
pub mod domain;
// `error` and `ext` stay public so offline checks can drive the real parser,
// sandbox and row validation, as in the desktop crate.
pub mod error;
pub mod ext;
pub mod image_cache;
pub mod jellyfin;
pub mod media_server_url;
pub mod outbound;
pub mod player;
pub mod plex;
pub mod profiling;
pub mod proxy;
pub mod security;
pub mod server;
pub mod state;
pub mod storage_crypto;
pub mod stremio;
pub mod tmdb;
