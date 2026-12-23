use std::sync::Arc;

use crate::db::Db;
use crate::error::AppResult;
use crate::ext::pstream_proxy::PstreamProxy;
use crate::ext::service::ExtensionService;
use crate::image_cache::ImageCache;
use crate::jellyfin::service::JellyfinService;
use crate::plex::service::PlexService;
use crate::proxy::ProxyManager;
use crate::security::keyring::{read_tmdb_key, read_tmdb_key_for_subject, Credential, KeyKind};
use crate::server::native_player::NativePlayback;
use crate::stremio::service::StremioService;
use crate::tmdb::service::TmdbService;

pub struct AppState {
    pub db: Db,
    pub tmdb: TmdbService,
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
        let credential = match read_tmdb_key() {
            Ok(Some(raw)) => match Credential::from_key(&raw) {
                Ok(credential) => Some(credential),
                Err(error) => {
                    tracing::warn!(
                        code = error.code.as_str(),
                        "stored TMDB key is not usable; starting in demo mode"
                    );
                    None
                }
            },
            Ok(None) => None,
            Err(error) => {
                tracing::warn!(
                    code = error.code.as_str(),
                    "Secret store is unavailable; starting in demo mode"
                );
                None
            }
        };

        db.with_conn(|conn| crate::ext::builtin::install(conn))?;
        // Packages the owner added before instance-wide sharing existed reach
        // every tenant here, disabled for anyone who did not have them yet.
        db.with_conn(|conn| crate::db::scoped::share_owner_packs(conn, None))?;
        let tmdb = TmdbService::new(db.clone(), version, credential)?;
        Ok(Self {
            db: db.clone(),
            tmdb,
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

    pub fn demo_mode(&self) -> bool {
        !self.tmdb.has_key()
    }

    pub fn key_kind(&self) -> KeyKind {
        self.tmdb.key_kind()
    }

    /// The caller's TMDB view: the caller's own stored key when one exists,
    /// otherwise the deployment default this app started with. A key stored
    /// for one subject is never read for another, so no request can borrow
    /// another caller's credential.
    pub fn tmdb_for(&self, subject: &str) -> AppResult<TmdbService> {
        let credential = match read_tmdb_key_for_subject(subject)? {
            Some(raw) => match Credential::from_key(&raw) {
                Ok(credential) => Some(credential),
                Err(error) => {
                    tracing::warn!(
                        code = error.code.as_str(),
                        "stored TMDB key for this subject is not usable"
                    );
                    None
                }
            },
            None => self.tmdb.credential(),
        };
        Ok(self.tmdb.with_credential(credential))
    }

    pub fn tmdb_key_present(&self, subject: &str) -> bool {
        self.tmdb_for(subject)
            .map(|tmdb| tmdb.has_key())
            .unwrap_or(false)
    }

    pub fn tmdb_key_kind(&self, subject: &str) -> KeyKind {
        self.tmdb_for(subject)
            .map(|tmdb| tmdb.key_kind())
            .unwrap_or(KeyKind::None)
    }
}
