use std::fs::{self, FileTimes};
use std::future::Future;
use std::io::Cursor;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use image::codecs::webp::WebPEncoder;
use image::imageops::FilterType;
use image::{ExtendedColorType, ImageFormat, ImageReader};
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use reqwest::{Client, StatusCode};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use url::Url;

use crate::error::{AppError, AppResult, ErrorCode};

/// The disk cap and lifetime mirror `docs/PLAN.md` section 3.7.
pub const CACHE_LIMIT_BYTES: u64 = 512 * 1024 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const SOURCE_LIMIT_BYTES: usize = 10 * 1024 * 1024;
const MAX_PIXELS: u64 = 50_000_000;
const MIN_WIDTH: u32 = 16;
const MAX_WIDTH: u32 = 1920;
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const FETCH_CONCURRENCY: usize = 6;
const SOURCE_HOST: &str = "image.tmdb.org";
const SOURCE_PATH_PREFIX: &str = "/t/p/";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// A disk cache for TMDB artwork.
///
/// Filenames are the SHA-256 of the source URL plus a width suffix, so one
/// source URL can keep more than one rendered size. The file modification time
/// is the last-used time: a cache hit touches it and pruning removes entries
/// that have not been used for 30 days. Keeping the index in the filesystem
/// avoids a schema migration for data that is already derivable from the files.
#[derive(Clone)]
pub struct ImageCache {
    inner: Arc<CacheInner>,
}

struct CacheInner {
    dir: PathBuf,
    limit_bytes: u64,
    ttl: Duration,
    fetcher: Arc<dyn ImageFetcher>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedImage {
    pub path: String,
    pub bytes: u64,
    pub cached: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageCacheStats {
    pub entry_count: u64,
    pub bytes_used: u64,
    pub byte_limit: u64,
    pub oldest_entry_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct FetchedImage {
    pub bytes: Vec<u8>,
    pub content_type: String,
}

pub type FetchFuture<'a> = Pin<Box<dyn Future<Output = AppResult<FetchedImage>> + Send + 'a>>;

/// The network edge is injectable so cache and encoding tests never touch the
/// live TMDB CDN. `HttpFetcher` is the only production implementation.
pub trait ImageFetcher: Send + Sync {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a>;
}

impl ImageCache {
    pub fn new(dir: PathBuf, version: &'static str) -> AppResult<Self> {
        fs::create_dir_all(&dir)?;
        let cache = Self {
            inner: Arc::new(CacheInner {
                dir,
                limit_bytes: CACHE_LIMIT_BYTES,
                ttl: CACHE_TTL,
                fetcher: Arc::new(HttpFetcher::new(version)?),
            }),
        };
        if let Err(error) = cache.prune() {
            tracing::warn!(
                code = error.code.as_str(),
                "image cache startup prune failed"
            );
        }
        Ok(cache)
    }

    pub async fn resolve(&self, source: &str, width: Option<u32>) -> AppResult<ResolvedImage> {
        let url = validate_source(source)?;
        let width = validate_width(width)?;
        let key = cache_key(url.as_str(), width);

        if let Some(hit) = self.lookup(&key) {
            return Ok(hit);
        }

        let fetched = self.inner.fetcher.fetch(url.as_str()).await?;
        if !is_supported_content_type(&fetched.content_type) {
            return Err(rejected_content_type());
        }

        let cache = self.clone();
        tokio::task::spawn_blocking(move || cache.store(&key, &fetched.bytes, width))
            .await
            .map_err(|_| AppError::internal("The image cache worker stopped unexpectedly."))?
    }

    pub fn stats(&self) -> AppResult<ImageCacheStats> {
        let entries = self.scan()?;
        let bytes_used = entries.iter().map(|entry| entry.bytes).sum();
        let oldest_entry_at = entries
            .iter()
            .min_by_key(|entry| entry.modified)
            .and_then(|entry| unix_seconds(entry.modified));

        Ok(ImageCacheStats {
            entry_count: entries.len() as u64,
            bytes_used,
            byte_limit: self.inner.limit_bytes,
            oldest_entry_at,
        })
    }

    fn lookup(&self, key: &str) -> Option<ResolvedImage> {
        let path = self.path_for(key);
        let metadata = fs::metadata(&path).ok()?;
        if !metadata.is_file() {
            return None;
        }
        if metadata.len() == 0 {
            let _ = fs::remove_file(&path);
            return None;
        }
        touch(&path);
        Some(ResolvedImage {
            path: path.to_string_lossy().into_owned(),
            bytes: metadata.len(),
            cached: true,
        })
    }

    fn store(&self, key: &str, source: &[u8], width: Option<u32>) -> AppResult<ResolvedImage> {
        let encoded = encode_webp(source, width)?;
        if encoded.len() as u64 > self.inner.limit_bytes {
            return Err(AppError::validation(
                "That image is larger than the whole image cache.",
            ));
        }

        let path = self.path_for(key);
        let temp = self.inner.dir.join(format!(
            ".tmp-{key}-{}-{}.part",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));

        if let Err(error) = fs::write(&temp, &encoded).and_then(|_| fs::rename(&temp, &path)) {
            let _ = fs::remove_file(&temp);
            return Err(error.into());
        }
        touch(&path);

        if let Err(error) = self.prune() {
            tracing::warn!(code = error.code.as_str(), "image cache prune failed");
        }

        Ok(ResolvedImage {
            path: path.to_string_lossy().into_owned(),
            bytes: encoded.len() as u64,
            cached: false,
        })
    }

    fn path_for(&self, key: &str) -> PathBuf {
        self.inner.dir.join(format!("{key}.webp"))
    }

    /// Remove entries unused for the TTL, then the oldest files until the
    /// remaining bytes fit under the cap. A file that another process still
    /// holds open is skipped rather than treated as a hard failure.
    pub fn prune(&self) -> AppResult<()> {
        let now = SystemTime::now();
        let mut entries = self.scan()?;

        entries.retain(|entry| {
            let expired = now
                .duration_since(entry.modified)
                .map(|age| age > self.inner.ttl)
                .unwrap_or(false);
            if !expired {
                return true;
            }
            match fs::remove_file(&entry.path) {
                Ok(()) => false,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => true,
            }
        });

        let mut total: u64 = entries.iter().map(|entry| entry.bytes).sum();
        if total <= self.inner.limit_bytes {
            return Ok(());
        }

        entries.sort_by_key(|entry| entry.modified);
        for entry in entries {
            if total <= self.inner.limit_bytes {
                break;
            }
            match fs::remove_file(&entry.path) {
                Ok(()) => total = total.saturating_sub(entry.bytes),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    total = total.saturating_sub(entry.bytes);
                }
                Err(_) => {}
            }
        }
        Ok(())
    }

    fn scan(&self) -> AppResult<Vec<CacheEntry>> {
        let reader = match fs::read_dir(&self.inner.dir) {
            Ok(reader) => reader,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };

        let mut entries = Vec::new();
        for item in reader.flatten() {
            let name = item.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || !name.ends_with(".webp") {
                continue;
            }
            let Ok(metadata) = item.metadata() else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            entries.push(CacheEntry {
                path: item.path(),
                bytes: metadata.len(),
                modified: metadata.modified().unwrap_or(UNIX_EPOCH),
            });
        }
        Ok(entries)
    }
}

struct CacheEntry {
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
}

struct HttpFetcher {
    client: Client,
    permits: Arc<Semaphore>,
}

impl HttpFetcher {
    fn new(version: &str) -> AppResult<Self> {
        let client = crate::outbound::public()
            .user_agent(format!(
                "Marquee/{version} (+https://github.com/graynb25/marquee)"
            ))
            .timeout(FETCH_TIMEOUT)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| AppError::internal("The image network client could not start."))?;

        Ok(Self {
            client,
            permits: Arc::new(Semaphore::new(FETCH_CONCURRENCY)),
        })
    }

    async fn fetch_image(&self, url: &str) -> AppResult<FetchedImage> {
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|_| AppError::internal("The image request slot is unavailable."))?;

        let response = self
            .client
            .get(url)
            .header(ACCEPT, "image/webp,image/jpeg,image/png")
            .send()
            .await
            .map_err(network_error)?;

        if !response.status().is_success() {
            return Err(status_error(response.status()));
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        if !is_supported_content_type(&content_type) {
            return Err(rejected_content_type());
        }

        if let Some(length) = response.content_length() {
            if length > SOURCE_LIMIT_BYTES as u64 {
                return Err(source_too_large());
            }
        }

        let mut response = response;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(network_error)? {
            if bytes.len() + chunk.len() > SOURCE_LIMIT_BYTES {
                return Err(source_too_large());
            }
            bytes.extend_from_slice(&chunk);
        }

        if bytes.is_empty() {
            return Err(rejected_content_type());
        }

        Ok(FetchedImage {
            bytes,
            content_type,
        })
    }
}

impl ImageFetcher for HttpFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move { self.fetch_image(url).await })
    }
}

fn validate_source(source: &str) -> AppResult<Url> {
    if source.len() > 2048 {
        return Err(rejected_source());
    }
    let url = Url::parse(source).map_err(|_| rejected_source())?;

    if url.scheme() != "https"
        || url.host_str() != Some(SOURCE_HOST)
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(rejected_source());
    }

    let path = url.path();
    if !path.starts_with(SOURCE_PATH_PREFIX) {
        return Err(rejected_source());
    }
    let rest = &path[SOURCE_PATH_PREFIX.len()..];
    let lower = rest.to_ascii_lowercase();
    if rest.is_empty()
        || rest.contains("..")
        || rest.contains("//")
        || lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
    {
        return Err(rejected_source());
    }

    Ok(url)
}

fn validate_width(width: Option<u32>) -> AppResult<Option<u32>> {
    match width {
        Some(value) if !(MIN_WIDTH..=MAX_WIDTH).contains(&value) => Err(AppError::validation(
            "Image width must be between 16 and 1920 pixels.",
        )),
        other => Ok(other),
    }
}

fn cache_key(source: &str, width: Option<u32>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(source.as_bytes());
    format!("{}_w{}", hex::encode(hasher.finalize()), width.unwrap_or(0))
}

fn encode_webp(source: &[u8], width: Option<u32>) -> AppResult<Vec<u8>> {
    if source.is_empty() {
        return Err(invalid_image());
    }

    let format = ImageReader::new(Cursor::new(source))
        .with_guessed_format()
        .map_err(|_| invalid_image())?
        .format()
        .ok_or_else(invalid_image)?;
    if !matches!(
        format,
        ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP
    ) {
        return Err(invalid_image());
    }

    let (source_width, source_height) = ImageReader::with_format(Cursor::new(source), format)
        .into_dimensions()
        .map_err(|_| invalid_image())?;
    if source_width == 0
        || source_height == 0
        || u64::from(source_width) * u64::from(source_height) > MAX_PIXELS
    {
        return Err(invalid_image());
    }

    let decoded =
        image::load_from_memory_with_format(source, format).map_err(|_| invalid_image())?;
    let decoded = match width {
        Some(target) if decoded.width() > target => {
            let height = ((u64::from(decoded.height()) * u64::from(target))
                / u64::from(decoded.width()))
            .max(1) as u32;
            decoded.resize_exact(target, height, FilterType::Lanczos3)
        }
        _ => decoded,
    };

    let rgba = decoded.to_rgba8();
    let mut encoded = Vec::new();
    WebPEncoder::new_lossless(&mut encoded)
        .encode(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(|_| invalid_image())?;
    Ok(encoded)
}

fn is_supported_content_type(value: &str) -> bool {
    matches!(
        value
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "image/jpeg" | "image/jpg" | "image/png" | "image/webp"
    )
}

fn unix_seconds(time: SystemTime) -> Option<i64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .map(|value| value.as_secs() as i64)
}

/// Mark a cache file as used. Modification time drives both the 30 day TTL and
/// the oldest-first eviction order, so no separate access log is needed.
fn touch(path: &std::path::Path) {
    let times = FileTimes::new().set_modified(SystemTime::now());
    let _ = fs::set_times(path, times);
}

fn rejected_source() -> AppError {
    AppError::validation("Only HTTPS images from image.tmdb.org are cached.")
}

fn rejected_content_type() -> AppError {
    AppError::validation("That address did not return a supported image.")
}

fn source_too_large() -> AppError {
    AppError::validation("That image is larger than 10 MB.")
}

fn invalid_image() -> AppError {
    AppError::validation("That image could not be decoded.")
}

fn status_error(status: StatusCode) -> AppError {
    if status == StatusCode::NOT_FOUND {
        AppError::new(ErrorCode::NotFound, "That image is not on the server.")
    } else {
        AppError::new(ErrorCode::NetworkError, "The image request failed.")
    }
}

fn network_error(error: reqwest::Error) -> AppError {
    if error.is_timeout() {
        AppError::new(
            ErrorCode::NetworkTimeout,
            "The image server did not answer in time.",
        )
    } else if error.is_connect() {
        AppError::new(
            ErrorCode::NetworkOffline,
            "Marquee cannot reach the image server. Check the connection.",
        )
    } else {
        AppError::new(ErrorCode::NetworkError, "The image request failed.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    struct StubFetcher {
        calls: AtomicUsize,
        response: Mutex<StubResponse>,
    }

    enum StubResponse {
        Bytes(Vec<u8>, &'static str),
        Error,
    }

    impl StubFetcher {
        fn bytes(bytes: Vec<u8>, content_type: &'static str) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                response: Mutex::new(StubResponse::Bytes(bytes, content_type)),
            }
        }

        fn error() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                response: Mutex::new(StubResponse::Error),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl ImageFetcher for StubFetcher {
        fn fetch<'a>(&'a self, _url: &'a str) -> FetchFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let result = match &*self.response.lock().expect("stub response lock") {
                StubResponse::Bytes(bytes, content_type) => Ok(FetchedImage {
                    bytes: bytes.clone(),
                    content_type: (*content_type).to_string(),
                }),
                StubResponse::Error => Err(AppError::new(
                    ErrorCode::NetworkError,
                    "The test image fetch failed.",
                )),
            };
            Box::pin(async move { result })
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "marquee-image-cache-{}-{}-{}",
            std::process::id(),
            label,
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("test cache dir");
        dir
    }

    fn test_cache(
        label: &str,
        fetcher: Arc<dyn ImageFetcher>,
        limit_bytes: u64,
    ) -> (ImageCache, PathBuf) {
        let dir = temp_dir(label);
        let cache = ImageCache {
            inner: Arc::new(CacheInner {
                dir: dir.clone(),
                limit_bytes,
                ttl: CACHE_TTL,
                fetcher,
            }),
        };
        (cache, dir)
    }

    fn png_fixture(width: u32, height: u32) -> Vec<u8> {
        let mut image = image::RgbaImage::new(width, height);
        for (x, _y, pixel) in image.enumerate_pixels_mut() {
            let alpha = if x < width / 2 { 0 } else { 255 };
            *pixel = image::Rgba([90, 40, 20, alpha]);
        }
        let mut output = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut output, ImageFormat::Png)
            .expect("encode png fixture");
        output.into_inner()
    }

    fn file_count(dir: &Path) -> usize {
        fs::read_dir(dir)
            .expect("read test dir")
            .flatten()
            .filter(|item| item.path().is_file())
            .count()
    }

    fn set_mtime(path: &Path, time: SystemTime) -> std::io::Result<()> {
        fs::set_times(path, FileTimes::new().set_modified(time))
    }

    #[tokio::test]
    async fn misses_then_hits_without_a_second_fetch() {
        let fetcher = Arc::new(StubFetcher::bytes(png_fixture(40, 20), "image/png"));
        let (cache, dir) = test_cache("hit", fetcher.clone(), CACHE_LIMIT_BYTES);
        let source = "https://image.tmdb.org/t/p/w500/poster.png";

        let first = cache
            .resolve(source, Some(20))
            .await
            .expect("first resolve");
        assert!(!first.cached);
        assert_eq!(fetcher.calls(), 1);
        let path = PathBuf::from(&first.path);
        assert!(path.starts_with(&dir));
        assert!(path.exists());

        let old = SystemTime::now() - Duration::from_secs(3600);
        set_mtime(&path, old).expect("age cache file");
        let aged = fs::metadata(&path)
            .expect("aged metadata")
            .modified()
            .unwrap();
        assert!(SystemTime::now().duration_since(aged).unwrap() > Duration::from_secs(3000));

        let second = cache
            .resolve(source, Some(20))
            .await
            .expect("second resolve");
        assert!(second.cached);
        assert_eq!(fetcher.calls(), 1);
        assert_eq!(first.path, second.path);
        let touched = fs::metadata(&path)
            .expect("touched metadata")
            .modified()
            .unwrap();
        assert!(SystemTime::now().duration_since(touched).unwrap() < Duration::from_secs(60));
    }

    #[tokio::test]
    async fn rejects_other_hosts_schemes_ports_and_userinfo() {
        let fetcher = Arc::new(StubFetcher::bytes(png_fixture(8, 8), "image/png"));
        let (cache, _dir) = test_cache("reject", fetcher.clone(), CACHE_LIMIT_BYTES);

        let sources = [
            "http://image.tmdb.org/t/p/w500/poster.jpg",
            "https://evil.example/t/p/w500/poster.jpg",
            "https://image.tmdb.org.evil.example/t/p/w500/poster.jpg",
            "https://user:pass@image.tmdb.org/t/p/w500/poster.jpg",
            "https://image.tmdb.org:8443/t/p/w500/poster.jpg",
            "https://image.tmdb.org/poster.jpg",
            "https://image.tmdb.org/t/p/w500/poster.jpg?token=1",
        ];

        for source in sources {
            let error = cache.resolve(source, None).await.expect_err(source);
            assert_eq!(error.code, ErrorCode::Validation, "{source}");
        }
        assert_eq!(fetcher.calls(), 0);
    }

    #[tokio::test]
    async fn resizes_to_webp_and_keeps_alpha() {
        let fetcher = Arc::new(StubFetcher::bytes(png_fixture(400, 200), "image/png"));
        let (cache, _dir) = test_cache("resize", fetcher, CACHE_LIMIT_BYTES);
        let source = "https://image.tmdb.org/t/p/w500/poster.png";

        let resized = cache.resolve(source, Some(100)).await.expect("resize");
        let bytes = fs::read(&resized.path).expect("read webp");
        assert_eq!(image::guess_format(&bytes).unwrap(), ImageFormat::WebP);
        let decoded = image::load_from_memory(&bytes).expect("decode webp");
        assert_eq!((decoded.width(), decoded.height()), (100, 50));
        assert_eq!(decoded.to_rgba8().get_pixel(0, 0)[3], 0);

        let original = cache.resolve(source, Some(800)).await.expect("no upscale");
        let bytes = fs::read(&original.path).expect("read original webp");
        let decoded = image::load_from_memory(&bytes).expect("decode original webp");
        assert_eq!((decoded.width(), decoded.height()), (400, 200));

        let error = cache
            .resolve(source, Some(4))
            .await
            .expect_err("width below the floor");
        assert_eq!(error.code, ErrorCode::Validation);
    }

    #[test]
    fn prunes_expired_entries_and_the_oldest_over_the_cap() {
        let (cache, dir) = test_cache("prune", Arc::new(StubFetcher::error()), 100);
        let now = SystemTime::now();

        for (name, age, bytes) in [
            ("old.webp", 31 * 24 * 60 * 60, 60usize),
            ("a.webp", 300, 60),
            ("b.webp", 200, 60),
            ("c.webp", 100, 60),
        ] {
            let path = dir.join(name);
            fs::write(&path, vec![7u8; bytes]).expect("write cache fixture");
            set_mtime(&path, now - Duration::from_secs(age)).expect("set fixture mtime");
        }

        cache.prune().expect("prune");
        assert!(!dir.join("old.webp").exists(), "expired entry removed");
        assert!(!dir.join("a.webp").exists(), "oldest entry removed");
        assert!(!dir.join("b.webp").exists(), "second oldest removed");
        assert!(dir.join("c.webp").exists(), "newest entry kept");

        let stats = cache.stats().expect("stats");
        assert!(stats.bytes_used <= 100);
        assert_eq!(stats.entry_count, 1);
    }

    #[test]
    fn stats_report_count_bytes_limit_and_oldest() {
        let (cache, dir) = test_cache("stats", Arc::new(StubFetcher::error()), CACHE_LIMIT_BYTES);
        let now = SystemTime::now();
        let oldest = now - Duration::from_secs(500);

        fs::write(dir.join("a.webp"), vec![1u8; 40]).expect("write a");
        fs::write(dir.join("b.webp"), vec![2u8; 60]).expect("write b");
        set_mtime(&dir.join("a.webp"), oldest).expect("mtime a");
        set_mtime(&dir.join("b.webp"), now).expect("mtime b");

        let stats = cache.stats().expect("stats");
        assert_eq!(stats.entry_count, 2);
        assert_eq!(stats.bytes_used, 100);
        assert_eq!(stats.byte_limit, CACHE_LIMIT_BYTES);
        assert_eq!(stats.oldest_entry_at, unix_seconds(oldest));
    }

    #[tokio::test]
    async fn a_failed_fetch_or_bad_bytes_leaves_no_partial_file() {
        let failing = Arc::new(StubFetcher::error());
        let (cache, dir) = test_cache("failed-fetch", failing, CACHE_LIMIT_BYTES);
        let source = "https://image.tmdb.org/t/p/w500/poster.jpg";

        let error = cache.resolve(source, None).await.expect_err("fetch error");
        assert_eq!(error.code, ErrorCode::NetworkError);
        assert_eq!(file_count(&dir), 0);

        let corrupt = Arc::new(StubFetcher::bytes(b"not an image".to_vec(), "image/jpeg"));
        let (cache, dir) = test_cache("bad-bytes", corrupt, CACHE_LIMIT_BYTES);
        let error = cache.resolve(source, None).await.expect_err("decode error");
        assert_eq!(error.code, ErrorCode::Validation);
        assert_eq!(file_count(&dir), 0);

        let wrong_type = Arc::new(StubFetcher::bytes(png_fixture(8, 8), "text/html"));
        let (cache, dir) = test_cache("bad-type", wrong_type, CACHE_LIMIT_BYTES);
        let error = cache.resolve(source, None).await.expect_err("content type");
        assert_eq!(error.code, ErrorCode::Validation);
        assert_eq!(file_count(&dir), 0);
    }

    #[test]
    fn content_type_check_ignores_parameters_and_case() {
        assert!(is_supported_content_type("image/webp; charset=binary"));
        assert!(is_supported_content_type("IMAGE/JPEG"));
        assert!(!is_supported_content_type("text/html"));
        assert!(!is_supported_content_type("image/svg+xml"));
    }
}
