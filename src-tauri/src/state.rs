use std::sync::Arc;

use crate::db::Db;
use crate::domain::TmdbKeyStatus;
use crate::error::AppResult;
use crate::ext::pstream_proxy::PstreamProxy;
use crate::ext::service::ExtensionService;
use crate::image_cache::ImageCache;
use crate::jellyfin::service::JellyfinService;
use crate::plex::service::PlexService;
use crate::proxy::ProxyManager;
use crate::security::keyring::{resolve_tmdb_keys, Credential, TmdbKeys};
use crate::server::native_player::NativePlayback;
use crate::stremio::service::StremioService;
use crate::tmdb::service::TmdbService;

pub struct AppState {
    pub db: Db,
    pub tmdb: TmdbService,
    host_tmdb_key: Option<Credential>,
    pub jellyfin: JellyfinService,
    pub plex: PlexService,
    pub extensions: ExtensionService,
    pub stremio: StremioService,
    pub proxy: ProxyManager,
    pub pstream_proxy: Arc<PstreamProxy>,
    pub browser_check: Arc<crate::server::browser_check::BrowserCheckFlow>,
    pub images: ImageCache,
    pub native: NativePlayback,
    pub version: &'static str,
}

impl AppState {
    pub fn new(db: Db, images: ImageCache, version: &'static str) -> AppResult<Self> {
        db.with_conn(|conn| crate::ext::builtin::install(conn))?;
        // Packages the owner added before instance-wide sharing existed reach
        // every tenant here, disabled for anyone who did not have them yet.
        db.with_conn(|conn| crate::db::scoped::share_owner_packs(conn, None))?;
        let tmdb = TmdbService::new(db.clone(), version, None)?;
        Ok(Self {
            db: db.clone(),
            tmdb,
            host_tmdb_key: None,
            jellyfin: JellyfinService::new(),
            plex: PlexService::new(),
            extensions: ExtensionService::new(db.clone()),
            stremio: StremioService::new(db.clone(), version),
            // The sibling server binds no loopback proxy listeners. Media
            // sessions live in the same-origin registry behind the main
            // authenticated routes, and the extension stream proxy fails
            // closed until a same-origin route replaces it.
            proxy: ProxyManager::same_origin(),
            pstream_proxy: Arc::new(PstreamProxy::without_loopback_listener()),
            browser_check: Arc::new(crate::server::browser_check::BrowserCheckFlow::new()),
            images,
            native: NativePlayback::from_env(),
            version,
        })
    }

    pub fn with_host_tmdb_key(mut self, key: Option<Credential>) -> Self {
        self.extensions.host_tmdb_key = key.clone();
        self.host_tmdb_key = key;
        self
    }

    fn tmdb_keys(&self, subject: &str) -> AppResult<TmdbKeys> {
        resolve_tmdb_keys(Some(subject), self.host_tmdb_key.clone())
    }

    pub fn tmdb_for(&self, subject: &str) -> AppResult<TmdbService> {
        let credential = self.tmdb_keys(subject)?.credential();
        Ok(self.tmdb.with_credential(credential))
    }

    pub fn tmdb_key_status(&self, subject: &str) -> TmdbKeyStatus {
        self.tmdb_keys(subject)
            .inspect_err(|error| {
                tracing::warn!(
                    code = error.code.as_str(),
                    "the saved TMDB keys could not be read"
                )
            })
            .map(TmdbKeyStatus::from)
            .unwrap_or_default()
    }
}
