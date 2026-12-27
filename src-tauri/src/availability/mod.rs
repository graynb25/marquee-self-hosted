use url::Url;

use crate::error::{AppError, AppResult};

/// The only two link kinds Marquee is allowed to hand to a browser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferLinkKind {
    Search,
    WatchPage,
}

impl OfferLinkKind {
    pub fn parse(value: Option<&str>) -> AppResult<Option<Self>> {
        match value.map(str::trim).filter(|value| !value.is_empty()) {
            None => Ok(None),
            Some("search") => Ok(Some(Self::Search)),
            Some("watch-page") => Ok(Some(Self::WatchPage)),
            Some(_) => Err(AppError::validation(
                "Offer links are either search or watch-page.",
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::WatchPage => "watch-page",
        }
    }
}

struct SearchPattern {
    base: &'static str,
    path_prefix: &'static str,
    query_key: &'static str,
}

pub struct ProviderLink {
    pub slug: &'static str,
    pub name: &'static str,
    domains: &'static [&'static str],
    search: Option<SearchPattern>,
}

pub const PROVIDER_LINKS: &[ProviderLink] = &[
    ProviderLink {
        slug: "netflix",
        name: "Netflix",
        domains: &["netflix.com"],
        search: Some(SearchPattern {
            base: "https://www.netflix.com/search",
            path_prefix: "/search",
            query_key: "q",
        }),
    },
    ProviderLink {
        slug: "prime-video",
        name: "Prime Video",
        domains: &["primevideo.com"],
        search: Some(SearchPattern {
            base: "https://www.primevideo.com/search",
            path_prefix: "/search",
            query_key: "phrase",
        }),
    },
    ProviderLink {
        slug: "disney-plus",
        name: "Disney+",
        domains: &["disneyplus.com"],
        // No verified public search URL. Disney+ uses the stored TMDB/JustWatch
        // watch page until an exact or provider search link is verified.
        search: None,
    },
    ProviderLink {
        slug: "max",
        name: "Max",
        domains: &["max.com"],
        search: Some(SearchPattern {
            base: "https://play.max.com/search",
            path_prefix: "/search",
            query_key: "q",
        }),
    },
    ProviderLink {
        slug: "hulu",
        name: "Hulu",
        domains: &["hulu.com"],
        search: Some(SearchPattern {
            base: "https://www.hulu.com/search",
            path_prefix: "/search",
            query_key: "q",
        }),
    },
    ProviderLink {
        slug: "paramount-plus",
        name: "Paramount+",
        domains: &["paramountplus.com"],
        search: Some(SearchPattern {
            base: "https://www.paramountplus.com/search/",
            path_prefix: "/search/",
            query_key: "q",
        }),
    },
    ProviderLink {
        slug: "apple-tv-plus",
        name: "Apple TV+",
        domains: &["tv.apple.com"],
        search: Some(SearchPattern {
            base: "https://tv.apple.com/search",
            path_prefix: "/search",
            query_key: "term",
        }),
    },
    ProviderLink {
        slug: "peacock",
        name: "Peacock",
        domains: &["peacocktv.com"],
        search: Some(SearchPattern {
            base: "https://www.peacocktv.com/search",
            path_prefix: "/search",
            query_key: "q",
        }),
    },
    ProviderLink {
        slug: "crunchyroll",
        name: "Crunchyroll",
        domains: &["crunchyroll.com"],
        search: Some(SearchPattern {
            base: "https://www.crunchyroll.com/search",
            path_prefix: "/search",
            query_key: "q",
        }),
    },
];

const FALLBACK_DOMAINS: &[&str] = &["justwatch.com", "themoviedb.org"];

pub fn provider_link(slug: &str) -> Option<&'static ProviderLink> {
    PROVIDER_LINKS.iter().find(|provider| provider.slug == slug)
}

fn provider_search_url(provider: &ProviderLink, title: &str) -> AppResult<String> {
    let pattern = provider.search.as_ref().ok_or_else(|| {
        AppError::offer_unavailable("No verified search page is available for this provider.")
    })?;
    append_query(pattern.base, pattern.query_key, title)
}

fn append_query(base: &str, key: &str, value: &str) -> AppResult<String> {
    let mut url =
        Url::parse(base).map_err(|_| AppError::internal("A provider link pattern is invalid."))?;
    url.query_pairs_mut().append_pair(key, value);
    Ok(url.to_string())
}

pub fn justwatch_search_url(region: &str, title: &str) -> AppResult<String> {
    let region = normalize_region(region);
    append_query(
        &format!("https://www.justwatch.com/{region}/search"),
        "q",
        title,
    )
}

pub fn tmdb_watch_url(region: &str, tmdb_kind: &str, tmdb_id: i64) -> AppResult<String> {
    if tmdb_id <= 0 {
        return Err(AppError::validation("That title has no TMDB id."));
    }
    let media = if tmdb_kind == "movie" { "movie" } else { "tv" };
    let region = normalize_region(region).to_ascii_uppercase();
    append_query(
        &format!("https://www.themoviedb.org/{media}/{tmdb_id}/watch"),
        "locale",
        &region,
    )
}

fn normalize_region(region: &str) -> String {
    let region = region.trim();
    if region.len() == 2
        && region
            .chars()
            .all(|character| character.is_ascii_alphabetic())
    {
        region.to_ascii_lowercase()
    } else {
        "us".to_string()
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedOfferLink {
    pub url: String,
    pub display_host: String,
    pub kind: OfferLinkKind,
    pub provider_name: &'static str,
}

/// Choose the most honest link we can offer:
/// 1. A caller-provided URL, validated for its kind.
/// 2. A verified provider search URL.
/// 3. The stored TMDB/JustWatch watch page.
/// 4. A JustWatch search URL for the current region.
pub fn choose_offer_link(
    provider: &ProviderLink,
    title: &str,
    region: &str,
    provided_link: Option<&str>,
    stored_link: Option<&str>,
    tmdb_watch_link: Option<&str>,
    requested: Option<OfferLinkKind>,
) -> AppResult<ResolvedOfferLink> {
    if let Some(link) = provided_link {
        let effective = match requested {
            Some(OfferLinkKind::Search) if provider.search.is_none() => OfferLinkKind::WatchPage,
            Some(kind) => kind,
            None if provider.search.is_some() => OfferLinkKind::Search,
            None => OfferLinkKind::WatchPage,
        };
        let url = validate_offer_url(link, effective, provider)?;
        return Ok(resolved_from(url, effective, provider));
    }

    if provider.search.is_some() && requested != Some(OfferLinkKind::WatchPage) {
        let url = validate_offer_url(
            &provider_search_url(provider, title)?,
            OfferLinkKind::Search,
            provider,
        )?;
        return Ok(resolved_from(url, OfferLinkKind::Search, provider));
    }

    if let Some(link) = stored_link {
        match validate_offer_url(link, OfferLinkKind::WatchPage, provider) {
            Ok(url) => return Ok(resolved_from(url, OfferLinkKind::WatchPage, provider)),
            Err(_) => {
                tracing::warn!(
                    provider = provider.slug,
                    "stored offer link failed validation; using a watch page"
                );
            }
        }
    }

    if let Some(link) = tmdb_watch_link {
        if let Ok(url) = validate_offer_url(link, OfferLinkKind::WatchPage, provider) {
            return Ok(resolved_from(url, OfferLinkKind::WatchPage, provider));
        }
    }

    let url = validate_offer_url(
        &justwatch_search_url(region, title)?,
        OfferLinkKind::WatchPage,
        provider,
    )?;
    Ok(resolved_from(url, OfferLinkKind::WatchPage, provider))
}

fn resolved_from(url: Url, kind: OfferLinkKind, provider: &ProviderLink) -> ResolvedOfferLink {
    ResolvedOfferLink {
        url: url.to_string(),
        display_host: url.host_str().unwrap_or_default().to_string(),
        kind,
        provider_name: provider.name,
    }
}

pub fn validate_offer_url(
    raw: &str,
    kind: OfferLinkKind,
    provider: &ProviderLink,
) -> AppResult<Url> {
    let url = Url::parse(raw)
        .map_err(|_| AppError::offer_url_rejected("That link is not a valid web address."))?;

    if url.scheme() != "https" {
        return Err(AppError::offer_url_rejected(
            "Marquee only opens https links.",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::offer_url_rejected(
            "Links with embedded sign-in details are not allowed.",
        ));
    }
    if let Some(port) = url.port() {
        if port != 443 {
            return Err(AppError::offer_url_rejected(
                "Only the standard https port is allowed.",
            ));
        }
    }

    let host = url
        .host_str()
        .ok_or_else(|| AppError::offer_url_rejected("That link has no web host."))?;

    if crate::outbound::is_private_host(host) {
        return Err(AppError::offer_url_rejected(
            "Local and private network addresses are not allowed.",
        ));
    }

    let provider_host = provider
        .domains
        .iter()
        .any(|domain| host_matches_domain(host, domain));
    let fallback_host = FALLBACK_DOMAINS
        .iter()
        .any(|domain| host_matches_domain(host, domain));

    if !provider_host && !fallback_host {
        return Err(AppError::offer_url_rejected(
            "That host is not on the streaming link allowlist.",
        ));
    }

    if kind == OfferLinkKind::Search {
        let pattern = provider.search.as_ref().ok_or_else(|| {
            AppError::offer_unavailable("No verified search page is available for this provider.")
        })?;
        if !provider_host {
            return Err(AppError::offer_url_rejected(
                "That provider search link points to another host.",
            ));
        }
        if !path_matches(url.path(), pattern.path_prefix) {
            return Err(AppError::offer_url_rejected(
                "That provider search link points to another page.",
            ));
        }
    }

    Ok(url)
}

fn host_matches_domain(host: &str, domain: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let domain = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    host == domain || host.ends_with(&format!(".{domain}"))
}

fn path_matches(path: &str, prefix: &str) -> bool {
    if path == prefix {
        return true;
    }
    if prefix.ends_with('/') {
        return path.starts_with(prefix);
    }
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(slug: &str) -> &'static ProviderLink {
        provider_link(slug).expect("provider")
    }

    #[test]
    fn offer_link_kind_accepts_only_documented_values() {
        assert_eq!(
            OfferLinkKind::parse(Some("search")).expect("search"),
            Some(OfferLinkKind::Search)
        );
        assert_eq!(
            OfferLinkKind::parse(Some("watch-page")).expect("watch-page"),
            Some(OfferLinkKind::WatchPage)
        );
        assert_eq!(OfferLinkKind::parse(None).expect("none"), None);
        assert!(OfferLinkKind::parse(Some("watchpage")).is_err());
    }

    #[test]
    fn registry_covers_the_curated_services() {
        for slug in [
            "netflix",
            "prime-video",
            "disney-plus",
            "max",
            "hulu",
            "paramount-plus",
            "apple-tv-plus",
            "peacock",
            "crunchyroll",
        ] {
            assert!(provider_link(slug).is_some(), "missing {slug}");
        }
        assert_eq!(PROVIDER_LINKS.len(), 9);
    }

    #[test]
    fn provider_search_urls_are_https_and_encoded() {
        let netflix = choose_offer_link(
            provider("netflix"),
            "Fight Club",
            "US",
            None,
            None,
            None,
            Some(OfferLinkKind::Search),
        )
        .expect("netflix search");
        assert_eq!(netflix.kind, OfferLinkKind::Search);
        assert_eq!(netflix.display_host, "www.netflix.com");
        assert!(netflix.url.starts_with("https://www.netflix.com/search?q="));
        assert!(netflix.url.contains("Fight"));

        let max = choose_offer_link(
            provider("max"),
            "Dune: Part Two",
            "US",
            None,
            None,
            None,
            None,
        )
        .expect("max search");
        assert_eq!(max.kind, OfferLinkKind::Search);
        assert!(max.url.starts_with("https://play.max.com/search?q="));
    }

    #[test]
    fn disney_uses_the_stored_watch_page_not_an_invented_search() {
        let disney = provider("disney-plus");
        assert!(disney.search.is_none());
        let stored = "https://www.themoviedb.org/movie/550-fight-club/watch?locale=US";
        let resolved = choose_offer_link(
            disney,
            "Fight Club",
            "US",
            None,
            Some(stored),
            None,
            Some(OfferLinkKind::Search),
        )
        .expect("disney fallback");
        assert_eq!(resolved.kind, OfferLinkKind::WatchPage);
        assert_eq!(resolved.display_host, "www.themoviedb.org");
    }

    #[test]
    fn tmdb_watch_url_uses_media_kind_and_region() {
        assert_eq!(
            tmdb_watch_url("gb", "movie", 550).expect("movie watch url"),
            "https://www.themoviedb.org/movie/550/watch?locale=GB"
        );
        assert_eq!(
            tmdb_watch_url("us", "tv", 1396).expect("tv watch url"),
            "https://www.themoviedb.org/tv/1396/watch?locale=US"
        );
        assert!(tmdb_watch_url("US", "movie", 0).is_err());
    }

    #[test]
    fn disney_uses_the_tmdb_watch_url_when_no_stored_link_exists() {
        let disney = provider("disney-plus");
        let watch = tmdb_watch_url("GB", "movie", 550).expect("watch url");
        let resolved = choose_offer_link(
            disney,
            "Fight Club",
            "GB",
            None,
            None,
            Some(&watch),
            Some(OfferLinkKind::Search),
        )
        .expect("tmdb fallback");
        assert_eq!(resolved.kind, OfferLinkKind::WatchPage);
        assert_eq!(resolved.display_host, "www.themoviedb.org");
        assert!(resolved.url.contains("/movie/550/watch?locale=GB"));
    }

    #[test]
    fn justwatch_fallback_uses_the_region() {
        let url = justwatch_search_url("gb", "The Bear").expect("justwatch");
        assert!(url.starts_with("https://www.justwatch.com/gb/search?q="));
        assert_eq!(
            justwatch_search_url("not-a-region", "The Bear").expect("default region"),
            "https://www.justwatch.com/us/search?q=The+Bear"
        );
    }

    #[test]
    fn allowlist_accepts_provider_and_fallback_hosts() {
        let netflix = provider("netflix");
        assert!(validate_offer_url(
            "https://www.netflix.com/search?q=Fight+Club",
            OfferLinkKind::Search,
            netflix
        )
        .is_ok());
        assert!(validate_offer_url(
            "https://www.justwatch.com/us/search?q=Fight+Club",
            OfferLinkKind::WatchPage,
            netflix
        )
        .is_ok());
        assert!(validate_offer_url(
            "https://www.themoviedb.org/movie/550/watch",
            OfferLinkKind::WatchPage,
            netflix
        )
        .is_ok());
    }

    #[test]
    fn rejects_non_https_and_userinfo() {
        let netflix = provider("netflix");
        assert!(validate_offer_url(
            "http://www.netflix.com/search?q=Fight+Club",
            OfferLinkKind::Search,
            netflix
        )
        .is_err());
        assert!(validate_offer_url(
            "https://user:secret@www.netflix.com/search?q=Fight+Club",
            OfferLinkKind::Search,
            netflix
        )
        .is_err());
    }

    #[test]
    fn rejects_localhost_and_private_addresses() {
        let netflix = provider("netflix");
        for url in [
            "https://localhost/search?q=Fight+Club",
            "https://127.0.0.1/search?q=Fight+Club",
            "https://10.50.0.1/search?q=Fight+Club",
            "https://192.168.50.5/search?q=Fight+Club",
            "https://169.254.1.1/search?q=Fight+Club",
            "https://172.18.0.1/search?q=Fight+Club",
            "https://[::1]/search?q=Fight+Club",
        ] {
            assert!(
                validate_offer_url(url, OfferLinkKind::Search, netflix).is_err(),
                "{url} should be rejected"
            );
        }
    }

    #[test]
    fn private_ip_rules_cover_shared_and_ipv6_ranges() {
        for host in [
            "localhost",
            "app.localhost",
            "printer.local",
            "100.64.0.1",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(
                crate::outbound::is_private_host(host),
                "{host} should be private"
            );
        }
        assert!(!crate::outbound::is_private_host("www.netflix.com"));
    }

    #[test]
    fn rejects_non_default_ports_and_unlisted_hosts() {
        let netflix = provider("netflix");
        assert!(validate_offer_url(
            "https://www.netflix.com:443/search?q=Fight+Club",
            OfferLinkKind::Search,
            netflix
        )
        .is_ok());
        assert!(validate_offer_url(
            "https://www.netflix.com:8443/search?q=Fight+Club",
            OfferLinkKind::Search,
            netflix
        )
        .is_err());
        assert!(validate_offer_url(
            "https://www.netflix.com.evil.example/search?q=Fight+Club",
            OfferLinkKind::Search,
            netflix
        )
        .is_err());
        assert!(validate_offer_url(
            "https://example.com/watch",
            OfferLinkKind::WatchPage,
            netflix
        )
        .is_err());
    }

    #[test]
    fn search_kind_requires_the_provider_host_and_path() {
        let netflix = provider("netflix");
        assert!(validate_offer_url(
            "https://www.justwatch.com/us/search?q=Fight+Club",
            OfferLinkKind::Search,
            netflix
        )
        .is_err());
        assert!(validate_offer_url(
            "https://www.hulu.com/search?q=Fight+Club",
            OfferLinkKind::Search,
            netflix
        )
        .is_err());
        assert!(validate_offer_url(
            "https://www.netflix.com/title/550",
            OfferLinkKind::Search,
            netflix
        )
        .is_err());
    }

    #[test]
    fn provided_search_link_is_kept_and_stored_link_is_a_watch_page() {
        let netflix = provider("netflix");
        let provided = choose_offer_link(
            netflix,
            "Fight Club",
            "US",
            Some("https://www.netflix.com/search?q=Fight+Club"),
            Some("https://www.themoviedb.org/movie/550/watch"),
            None,
            Some(OfferLinkKind::Search),
        )
        .expect("provided search");
        assert_eq!(provided.kind, OfferLinkKind::Search);
        assert_eq!(provided.display_host, "www.netflix.com");

        let stored = choose_offer_link(
            netflix,
            "Fight Club",
            "US",
            None,
            Some("https://www.themoviedb.org/movie/550/watch"),
            None,
            Some(OfferLinkKind::WatchPage),
        )
        .expect("stored watch page");
        assert_eq!(stored.kind, OfferLinkKind::WatchPage);
        assert_eq!(stored.display_host, "www.themoviedb.org");
    }

    #[test]
    fn invalid_stored_link_falls_back_to_justwatch() {
        let netflix = provider("netflix");
        let resolved = choose_offer_link(
            netflix,
            "Fight Club",
            "US",
            None,
            Some("http://www.netflix.com/watch/1"),
            None,
            Some(OfferLinkKind::WatchPage),
        )
        .expect("justwatch fallback");
        assert_eq!(resolved.kind, OfferLinkKind::WatchPage);
        assert_eq!(resolved.display_host, "www.justwatch.com");
        assert!(resolved
            .url
            .starts_with("https://www.justwatch.com/us/search?q="));
    }
}
