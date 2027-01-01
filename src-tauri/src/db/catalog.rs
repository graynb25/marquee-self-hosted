use std::collections::{HashMap, HashSet};

use rusqlite::types::Value;
use rusqlite::{params_from_iter, Connection, OptionalExtension};

use crate::db::{now_secs, settings::AppSettings};
use crate::domain::{
    media_kind_for_api, percent, title_boundary_id, AvailabilityDto, EpisodeDto, ExternalIdDto,
    LibraryEntryDto, NextUpDto, OfferDto, ProgressSummary, ProviderDto, RecommendationRef,
    SeasonDetailDto, SeasonSummaryDto, TitleDetail, TitleMetadata, TitleSummary,
};
use crate::error::{AppError, AppResult};
use crate::tmdb::normalize::{
    NormalizedDetail, NormalizedEpisode, NormalizedOffer, NormalizedSeasonDetail, NormalizedTitle,
};

type OfferSummaryMap = HashMap<i64, (Vec<String>, Vec<AvailabilityDto>)>;

struct TitleRecord {
    id: i64,
    kind: String,
    title: String,
    year: Option<i64>,
    end_year: Option<i64>,
    overview: Option<String>,
    runtime_min: Option<i64>,
    status: Option<String>,
    content_rating: Option<String>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    logo_path: Option<String>,
    vote_average: Option<f64>,
    vote_count: Option<i64>,
    metadata_json: Option<String>,
    tmdb_id: Option<String>,
}

pub fn upsert_title(conn: &Connection, title: &NormalizedTitle) -> AppResult<i64> {
    let existing_id: Option<i64> = conn
        .query_row(
            "SELECT title_id FROM external_ids WHERE source = 'tmdb' AND external_id = ?1 AND kind = ?2",
            [title.tmdb_id.to_string(), title.tmdb_kind.clone()],
            |row| row.get(0),
        )
        .optional()?;

    let now = now_secs();
    let title_id = match existing_id {
        Some(id) => {
            let existing_metadata: Option<String> = conn
                .query_row(
                    "SELECT metadata_json FROM titles WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            let metadata = merge_metadata(
                parse_metadata(existing_metadata.as_deref()),
                &title.metadata,
            );
            let metadata_json = serde_json::to_string(&metadata)?;

            conn.execute(
                "UPDATE titles SET
                   kind = ?1,
                   title = ?2,
                   original_title = COALESCE(?3, original_title),
                   sort_title = ?4,
                   year = COALESCE(?5, year),
                   end_year = COALESCE(?6, end_year),
                   overview = COALESCE(?7, overview),
                   tagline = COALESCE(?8, tagline),
                   runtime_min = COALESCE(?9, runtime_min),
                   status = COALESCE(?10, status),
                   original_language = COALESCE(?11, original_language),
                   content_rating = COALESCE(?12, content_rating),
                   poster_path = COALESCE(?13, poster_path),
                   backdrop_path = COALESCE(?14, backdrop_path),
                   logo_path = COALESCE(?15, logo_path),
                   vote_average = CASE WHEN ?16 > 0 THEN ?16 ELSE vote_average END,
                   vote_count = CASE WHEN ?17 > 0 THEN ?17 ELSE vote_count END,
                   popularity = CASE WHEN ?18 > 0 THEN ?18 ELSE popularity END,
                   adult = ?19,
                   metadata_json = ?20,
                   fetched_at = CASE WHEN ?22 THEN MAX(fetched_at, ?21) ELSE fetched_at END,
                   updated_at = ?23
                 WHERE id = ?24",
                rusqlite::params![
                    title.db_kind,
                    title.title,
                    title.original_title,
                    sort_title(&title.title),
                    title.year,
                    title.end_year,
                    title.overview,
                    title.tagline,
                    title.runtime_min,
                    title.status,
                    title.original_language,
                    title.content_rating,
                    title.poster_path,
                    title.backdrop_path,
                    title.logo_path,
                    title.vote_average,
                    title.vote_count,
                    title.popularity,
                    i64::from(title.adult),
                    metadata_json,
                    title.fetched_at,
                    title.is_detail,
                    now,
                    id
                ],
            )?;
            id
        }
        None => {
            let metadata_json = serde_json::to_string(&title.metadata)?;
            conn.execute(
                "INSERT INTO titles
                   (kind, title, original_title, sort_title, year, end_year, overview, tagline,
                    runtime_min, status, original_language, content_rating, poster_path,
                    backdrop_path, logo_path, blurhash, dominant_color, vote_average, vote_count,
                    popularity, adult, metadata_json, fetched_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                         NULL, NULL, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
                rusqlite::params![
                    title.db_kind,
                    title.title,
                    title.original_title,
                    sort_title(&title.title),
                    title.year,
                    title.end_year,
                    title.overview,
                    title.tagline,
                    title.runtime_min,
                    title.status,
                    title.original_language,
                    title.content_rating,
                    title.poster_path,
                    title.backdrop_path,
                    title.logo_path,
                    title.vote_average,
                    title.vote_count,
                    title.popularity,
                    i64::from(title.adult),
                    metadata_json,
                    title.fetched_at,
                    now
                ],
            )?;
            conn.last_insert_rowid()
        }
    };

    upsert_external_id(
        conn,
        title_id,
        "tmdb",
        &title.tmdb_id.to_string(),
        &title.tmdb_kind,
        true,
    )?;

    Ok(title_id)
}

pub fn upsert_detail(conn: &mut Connection, detail: &NormalizedDetail) -> AppResult<i64> {
    let transaction = conn.transaction()?;
    let title_id = upsert_title(&transaction, &detail.title)?;

    for external in &detail.external_ids {
        upsert_external_id(
            &transaction,
            title_id,
            &external.source,
            &external.external_id,
            &external.kind,
            external.primary,
        )?;
    }

    if !detail.seasons.is_empty() {
        for season in &detail.seasons {
            transaction.execute(
                "INSERT INTO seasons
                   (title_id, season_number, name, overview, poster_path, air_date, episode_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(title_id, season_number) DO UPDATE SET
                   name = excluded.name,
                   overview = excluded.overview,
                   poster_path = COALESCE(excluded.poster_path, seasons.poster_path),
                   air_date = COALESCE(excluded.air_date, seasons.air_date),
                   episode_count = excluded.episode_count",
                rusqlite::params![
                    title_id,
                    season.season_number,
                    season.name,
                    season.overview,
                    season.poster_path,
                    season.air_date,
                    season.episode_count
                ],
            )?;
        }

        let keep = detail
            .seasons
            .iter()
            .map(|season| season.season_number)
            .collect::<Vec<_>>();
        let placeholders = placeholders(keep.len());
        let mut values = vec![Value::Integer(title_id)];
        values.extend(keep.into_iter().map(Value::Integer));
        transaction.execute(
            &format!(
                "DELETE FROM seasons WHERE title_id = ?1 AND season_number NOT IN ({placeholders})"
            ),
            params_from_iter(values.iter()),
        )?;
    }

    replace_offers(&transaction, title_id, &detail.offers, &detail.region)?;

    for recommendation in &detail.recommendations {
        upsert_title(&transaction, recommendation)?;
    }

    transaction.commit()?;
    Ok(title_id)
}

pub fn upsert_season_detail(
    conn: &mut Connection,
    title_id: i64,
    season: &NormalizedSeasonDetail,
) -> AppResult<()> {
    let transaction = conn.transaction()?;
    transaction.execute(
        "INSERT INTO seasons
           (title_id, season_number, name, overview, poster_path, air_date, episode_count)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(title_id, season_number) DO UPDATE SET
           name = excluded.name,
           overview = excluded.overview,
           poster_path = COALESCE(excluded.poster_path, seasons.poster_path),
           air_date = COALESCE(excluded.air_date, seasons.air_date),
           episode_count = excluded.episode_count",
        rusqlite::params![
            title_id,
            season.season_number,
            season.name,
            season.overview,
            season.poster_path,
            season.air_date,
            season.episodes.len() as i64
        ],
    )?;

    for episode in &season.episodes {
        upsert_episode(&transaction, title_id, episode)?;
    }

    if !season.episodes.is_empty() {
        let keep = season
            .episodes
            .iter()
            .map(|episode| episode.episode_number)
            .collect::<Vec<_>>();
        let placeholders = placeholders(keep.len());
        let mut values = vec![
            Value::Integer(title_id),
            Value::Integer(season.season_number),
        ];
        values.extend(keep.into_iter().map(Value::Integer));
        transaction.execute(
            &format!(
                "DELETE FROM episodes
                 WHERE title_id = ?1 AND season_number = ?2 AND episode_number NOT IN ({placeholders})"
            ),
            params_from_iter(values.iter()),
        )?;
    }

    transaction.commit()?;
    Ok(())
}

fn upsert_episode(conn: &Connection, title_id: i64, episode: &NormalizedEpisode) -> AppResult<()> {
    let now = now_secs();
    conn.execute(
        "INSERT INTO episodes
           (title_id, season_number, episode_number, name, overview, still_path, air_date,
            runtime_min, absolute_number, special, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, ?9, ?10)
         ON CONFLICT(title_id, season_number, episode_number) DO UPDATE SET
           name = excluded.name,
           overview = excluded.overview,
           still_path = COALESCE(excluded.still_path, episodes.still_path),
           air_date = COALESCE(excluded.air_date, episodes.air_date),
           runtime_min = COALESCE(excluded.runtime_min, episodes.runtime_min),
           special = excluded.special,
           updated_at = excluded.updated_at",
        rusqlite::params![
            title_id,
            episode.season_number,
            episode.episode_number,
            episode.name,
            episode.overview,
            episode.still_path,
            episode.air_date,
            episode.runtime_min,
            i64::from(episode.special),
            now
        ],
    )?;
    Ok(())
}

fn upsert_external_id(
    conn: &Connection,
    title_id: i64,
    source: &str,
    external_id: &str,
    kind: &str,
    primary: bool,
) -> AppResult<()> {
    conn.execute(
        "INSERT INTO external_ids
           (title_id, source, external_id, kind, is_primary, confidence, season_offset,
            episode_offset, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 1.0, 0, 0, ?6)
         ON CONFLICT(source, external_id, kind) DO UPDATE SET
           title_id = excluded.title_id,
           is_primary = excluded.is_primary,
           confidence = excluded.confidence,
           updated_at = excluded.updated_at",
        rusqlite::params![
            title_id,
            source,
            external_id,
            kind,
            i64::from(primary),
            now_secs()
        ],
    )?;
    Ok(())
}

fn replace_offers(
    conn: &Connection,
    title_id: i64,
    offers: &[NormalizedOffer],
    region: &str,
) -> AppResult<()> {
    let now = now_secs();

    conn.execute(
        "DELETE FROM offers WHERE title_id = ?1 AND region = ?2 AND source = 'tmdb'",
        rusqlite::params![title_id, region],
    )?;

    for offer in offers {
        let provider_id = upsert_provider(conn, offer)?;
        let fingerprint = format!(
            "tmdb:{title_id}:{region}:{provider_id}:{}:0",
            offer.monetization
        );
        conn.execute(
            "INSERT INTO offers
               (title_id, episode_id, region, provider_id, monetization, quality, price_cents,
                currency, deep_link, source, confidence, observed_at, expires_at, fingerprint)
             VALUES (?1, NULL, ?2, ?3, ?4, NULL, -1, NULL, ?5, 'tmdb', 1.0, ?6, NULL, ?7)
             ON CONFLICT(fingerprint) DO UPDATE SET
               region = excluded.region,
               provider_id = excluded.provider_id,
               monetization = excluded.monetization,
               deep_link = excluded.deep_link,
               observed_at = excluded.observed_at",
            rusqlite::params![
                title_id,
                region,
                provider_id,
                offer.monetization,
                offer.deep_link,
                now,
                fingerprint
            ],
        )?;
    }

    Ok(())
}

fn upsert_provider(conn: &Connection, offer: &NormalizedOffer) -> AppResult<i64> {
    let existing: Option<(i64, String)> = conn
        .query_row(
            "SELECT id, slug FROM providers WHERE tmdb_provider_id = ?1",
            [offer.provider_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    if let Some((id, _)) = existing {
        conn.execute(
            "UPDATE providers SET
               name = ?2,
               logo_path = COALESCE(?3, logo_path),
               display_priority = ?4,
               updated_at = ?5
             WHERE id = ?1",
            rusqlite::params![
                id,
                offer.provider_name,
                offer.logo_path,
                offer.display_priority,
                now_secs()
            ],
        )?;
        return Ok(id);
    }

    let slug_owner: Option<i64> = conn
        .query_row(
            "SELECT id FROM providers WHERE slug = ?1",
            [&offer.provider_slug],
            |row| row.get(0),
        )
        .optional()?;
    let slug = if slug_owner.is_some() {
        format!("{}-{}", offer.provider_slug, offer.provider_id)
    } else {
        offer.provider_slug.clone()
    };

    conn.execute(
        "INSERT INTO providers
           (id, slug, name, tmdb_provider_id, kind, logo_path, homepage, deep_link_template,
            deep_link_kind, display_priority, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, NULL, ?7, ?8)
         ON CONFLICT(id) DO UPDATE SET
           name = excluded.name,
           logo_path = COALESCE(excluded.logo_path, providers.logo_path),
           display_priority = excluded.display_priority,
           updated_at = excluded.updated_at",
        rusqlite::params![
            offer.provider_id,
            slug,
            offer.provider_name,
            offer.provider_id,
            offer.provider_kind,
            offer.logo_path,
            offer.display_priority,
            now_secs()
        ],
    )?;
    Ok(offer.provider_id)
}

pub fn find_title_id(conn: &Connection, boundary_id: &str) -> AppResult<Option<i64>> {
    if let Some((tmdb_kind, external_id)) = crate::domain::parse_title_boundary_id(boundary_id) {
        return conn
            .query_row(
                "SELECT title_id FROM external_ids
                 WHERE source = 'tmdb' AND external_id = ?1 AND kind = ?2",
                [external_id, tmdb_kind],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into);
    }

    if let Some(internal) = boundary_id.strip_prefix("title:") {
        return Ok(internal.parse::<i64>().ok().filter(|id| *id > 0));
    }

    if boundary_id
        .chars()
        .all(|character| character.is_ascii_digit())
    {
        return conn
            .query_row(
                "SELECT title_id FROM external_ids
                 WHERE source = 'tmdb' AND external_id = ?1
                 ORDER BY is_primary DESC, id ASC LIMIT 1",
                [boundary_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into);
    }

    Ok(None)
}

pub fn resolve_title_id(conn: &Connection, boundary_id: &str) -> AppResult<i64> {
    find_title_id(conn, boundary_id)?
        .ok_or_else(|| AppError::not_found("That title is not in the local catalogue yet."))
}

pub fn title_display_name(conn: &Connection, title_id: i64) -> AppResult<String> {
    conn.query_row(
        "SELECT title FROM titles WHERE id = ?1",
        [title_id],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(|| AppError::not_found("That title is not in the local catalogue yet."))
}

pub fn stored_offer_link(
    conn: &Connection,
    title_id: i64,
    provider_slug: &str,
    region: &str,
) -> AppResult<Option<String>> {
    let region = region.to_ascii_uppercase();
    conn.query_row(
        "SELECT o.deep_link
         FROM offers o JOIN providers p ON p.id = o.provider_id
         WHERE o.title_id = ?1 AND p.slug = ?2 AND o.region = ?3
           AND o.deep_link IS NOT NULL AND o.deep_link <> ''
         ORDER BY CASE o.monetization
                    WHEN 'flatrate' THEN 0
                    WHEN 'free' THEN 1
                    WHEN 'ads' THEN 2
                    WHEN 'rent' THEN 3
                    WHEN 'buy' THEN 4
                    ELSE 5
                  END,
                  p.display_priority ASC
         LIMIT 1",
        rusqlite::params![title_id, provider_slug, region],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

pub fn tmdb_ref_for_title(conn: &Connection, title_id: i64) -> AppResult<Option<(String, i64)>> {
    conn.query_row(
        "SELECT kind, external_id FROM external_ids
         WHERE title_id = ?1 AND source = 'tmdb' AND is_primary = 1 LIMIT 1",
        [title_id],
        |row| {
            let kind: String = row.get(0)?;
            let id: String = row.get(1)?;
            Ok((kind, id))
        },
    )
    .optional()?
    .map(|(kind, id)| {
        id.parse::<i64>()
            .map(|id| (kind, id))
            .map_err(|_| AppError::internal("A TMDB id in the local database is invalid."))
    })
    .transpose()
}

pub fn load_summaries(
    conn: &Connection,
    ids: &[i64],
    region: &str,
) -> AppResult<Vec<TitleSummary>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let library = load_library_flags(conn, ids)?;
    let progress = load_progress_map(conn, ids)?;
    load_summaries_with_user_state(conn, ids, region, &library, &progress)
}

/// Load title summaries with the caller's own library and progress state.
///
/// The web surface passes state read through `db::scoped`, so one tenant's rows
/// never stand in for another's. The desktop maintenance path passes the rows
/// `load_summaries` reads.
pub(crate) fn load_summaries_with_user_state(
    conn: &Connection,
    ids: &[i64],
    region: &str,
    library: &HashSet<i64>,
    progress: &HashMap<i64, ProgressSummary>,
) -> AppResult<Vec<TitleSummary>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }

    let placeholders = placeholders(ids.len());
    let sql = format!(
        "SELECT t.id, t.kind, t.title, t.year, t.end_year, t.overview,
                t.runtime_min, t.status, t.content_rating,
                t.poster_path, t.backdrop_path, t.logo_path, t.vote_average, t.vote_count,
                t.metadata_json, e.external_id
         FROM titles t
         LEFT JOIN external_ids e
           ON e.title_id = t.id AND e.source = 'tmdb' AND e.is_primary = 1
         WHERE t.id IN ({placeholders})"
    );
    let mut statement = conn.prepare(&sql)?;
    let records = statement
        .query_map(params_from_iter(ids.iter()), title_record_from_row)?
        .collect::<Result<Vec<_>, _>>()?;

    let offers = load_offer_summaries(conn, ids, region)?;

    let mut by_id = HashMap::new();
    for record in records {
        let (providers, availability) = offers.get(&record.id).cloned().unwrap_or_default();
        let is_in_library = library.contains(&record.id);
        let latest_progress = progress.get(&record.id).cloned();
        by_id.insert(
            record.id,
            summary_from_record(
                record,
                providers,
                availability,
                is_in_library,
                latest_progress,
            ),
        );
    }

    Ok(ids.iter().filter_map(|id| by_id.remove(id)).collect())
}

/// Compare title text the way a person types it: case folded, punctuation and
/// spacing removed, and the multiplication sign read as an x. "HUNTER×HUNTER"
/// and "Hunter x Hunter" become the same key.
pub fn normalize_search_title(value: &str) -> String {
    let mut normalized = String::with_capacity(value.len());
    for character in value.chars() {
        let character = match character {
            '×' | '✕' | '✖' => 'x',
            other => other,
        };
        if character.is_alphanumeric() {
            normalized.extend(character.to_lowercase());
        }
    }
    normalized
}

/// Rank search results so a remake cannot bury the version it remade.
///
/// Exact title matches come first, then titles that start with the query, then
/// titles that only contain it. Results with the same normalized title stay
/// together and keep their incoming order, so TMDB relevance still decides
/// which year leads. A typed year, such as "Hunter x Hunter 1999", is removed
/// from the title key and puts that year first.
pub fn rank_search_results(items: &mut [TitleSummary], query: &str) {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return;
    }

    let last_word = trimmed.split_whitespace().last();
    let typed_year = last_word
        .and_then(|word| {
            word.trim_matches(|character: char| !character.is_ascii_digit())
                .parse::<i64>()
                .ok()
        })
        .filter(|year| (1870..=2100).contains(year));
    let title_query = match (typed_year, last_word) {
        (Some(_), Some(word)) => trimmed.strip_suffix(word).unwrap_or(trimmed).trim(),
        _ => trimmed,
    };
    let wanted = normalize_search_title(title_query);
    if wanted.is_empty() {
        return;
    }

    let mut first_for_title: HashMap<String, usize> = HashMap::new();
    let mut keys = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let title = normalize_search_title(&item.title);
        let rank = if title == wanted {
            0
        } else if title.starts_with(&wanted) {
            1
        } else if title.contains(&wanted) {
            2
        } else {
            3
        };
        let group = *first_for_title.entry(title).or_insert(index);
        let year_order = match typed_year {
            Some(year) if item.year != year => 1,
            _ => 0,
        };
        keys.push((rank, group, year_order, index));
    }

    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by(|left, right| keys[*left].cmp(&keys[*right]));
    if order
        .iter()
        .enumerate()
        .all(|(position, index)| position == *index)
    {
        return;
    }

    let mut ranked: Vec<TitleSummary> = Vec::with_capacity(items.len());
    for index in order {
        ranked.push(items[index].clone());
    }
    for (slot, item) in items.iter_mut().zip(ranked) {
        *slot = item;
    }
}

pub fn search_local(
    conn: &Connection,
    query: &str,
    region: &str,
    limit: usize,
) -> AppResult<Vec<TitleSummary>> {
    let ids = search_local_ids(conn, query, limit)?;
    load_summaries(conn, &ids, region)
}

/// The shared local title matches for a search query, newest popularity first.
pub(crate) fn search_local_ids(
    conn: &Connection,
    query: &str,
    limit: usize,
) -> AppResult<Vec<i64>> {
    let query = query.trim();
    if query.is_empty() {
        return Ok(Vec::new());
    }

    let pattern = format!("%{}%", escape_like(&query.to_lowercase()));
    let mut statement = conn.prepare(
        "SELECT id FROM titles
         WHERE sort_title LIKE ?1 ESCAPE '\\' OR lower(title) LIKE ?1 ESCAPE '\\'
         ORDER BY popularity DESC, year DESC
         LIMIT ?2",
    )?;
    let ids = statement
        .query_map(rusqlite::params![pattern, limit as i64], |row| row.get(0))?
        .collect::<Result<Vec<i64>, _>>()?;
    Ok(ids)
}

pub fn load_detail(
    conn: &Connection,
    title_id: i64,
    settings: &AppSettings,
) -> AppResult<Option<TitleDetail>> {
    let Some(mut detail) = load_detail_metadata(conn, title_id, settings)? else {
        return Ok(None);
    };
    detail.library = load_library_entry(conn, title_id)?.map(|mut entry| {
        entry.title_id = detail.title.id.clone();
        entry
    });
    detail.next_up = load_next_up(conn, title_id)?;
    Ok(Some(detail))
}

/// The shared metadata half of a title detail.
///
/// Library, progress and next-up state are user owned, so the web surface
/// fills them from `db::scoped` instead of using the desktop rows.
pub(crate) fn load_detail_metadata(
    conn: &Connection,
    title_id: i64,
    settings: &AppSettings,
) -> AppResult<Option<TitleDetail>> {
    let mut summaries = load_summaries_with_user_state(
        conn,
        &[title_id],
        &settings.region,
        &HashSet::new(),
        &HashMap::new(),
    )?;
    let Some(summary) = summaries.pop() else {
        return Ok(None);
    };

    let (original_title, tagline, metadata_json, fetched_at) = conn.query_row(
        "SELECT original_title, tagline, metadata_json, fetched_at FROM titles WHERE id = ?1",
        [title_id],
        |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
            ))
        },
    )?;
    let metadata = parse_metadata(metadata_json.as_deref());

    let seasons = load_seasons(conn, title_id)?;
    let external_ids = load_external_ids(conn, title_id)?;
    let offers = load_offer_details(
        conn,
        title_id,
        &settings.region,
        &settings.subscribed_providers,
    )?;
    let recommendations =
        load_recommendations_metadata(conn, &metadata.recommendations, &settings.region)?;

    Ok(Some(TitleDetail {
        title: summary,
        original_title,
        tagline,
        seasons,
        credits: metadata.credits,
        videos: metadata.videos,
        external_ids,
        offers,
        recommendations,
        library: None,
        next_up: None,
        stale: false,
        last_checked_at: Some(fetched_at),
        demo: false,
    }))
}

pub fn library_series_refs(conn: &Connection, limit: usize) -> AppResult<Vec<(i64, i64)>> {
    library_series_refs_for_tenant(conn, None, limit)
}

/// The same reference list narrowed to one tenant when one is given. The
/// desktop call keeps its all-rows behaviour with `None`; the web server passes
/// the resolved tenant so another user's library is never read.
pub fn library_series_refs_for_tenant(
    conn: &Connection,
    tenant_id: Option<i64>,
    limit: usize,
) -> AppResult<Vec<(i64, i64)>> {
    let mut statement = conn.prepare(
        "SELECT DISTINCT l.title_id, e.external_id
         FROM library l
         JOIN titles t ON t.id = l.title_id
         JOIN external_ids e
           ON e.title_id = l.title_id AND e.source = 'tmdb' AND e.kind = 'tv' AND e.is_primary = 1
         WHERE t.kind IN ('series', 'anime') AND (?2 IS NULL OR l.tenant_id = ?2)
         ORDER BY COALESCE(l.last_activity_at, l.updated_at) DESC, l.title_id ASC
         LIMIT ?1",
    )?;
    let rows = statement
        .query_map(
            rusqlite::params![limit.clamp(1, 100) as i64, tenant_id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(rows
        .into_iter()
        .filter_map(|(title_id, external_id)| {
            external_id
                .parse::<i64>()
                .ok()
                .map(|tmdb_id| (title_id, tmdb_id))
        })
        .collect())
}

pub fn providers_list(conn: &Connection, subscribed: &[String]) -> AppResult<Vec<ProviderDto>> {
    let mut statement = conn.prepare(
        "SELECT id, slug, name, tmdb_provider_id, logo_path, display_priority, kind
         FROM providers ORDER BY display_priority ASC, name ASC",
    )?;
    let providers = statement
        .query_map([], |row| {
            let slug: String = row.get(1)?;
            let kind: String = row.get(6)?;
            Ok(ProviderDto {
                id: slug.clone(),
                tmdb_provider_id: row.get(3)?,
                name: row.get(2)?,
                slug: slug.clone(),
                logo_path: row.get(4)?,
                display_priority: row.get(5)?,
                local: kind == "personal" || kind == "library",
                kind,
                enabled: subscribed.iter().any(|item| item == &slug),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(providers)
}

struct SeasonHeader {
    title_boundary: String,
    name: String,
    overview: String,
    poster_path: Option<String>,
    air_date: Option<String>,
}

fn season_header(
    conn: &Connection,
    title_id: i64,
    season_number: i64,
) -> AppResult<Option<SeasonHeader>> {
    let season: Option<(String, String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT name, overview, poster_path, air_date FROM seasons
             WHERE title_id = ?1 AND season_number = ?2",
            rusqlite::params![title_id, season_number],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((name, overview, poster_path, air_date)) = season else {
        return Ok(None);
    };

    let title_boundary: Option<String> = conn
        .query_row(
            "SELECT external_id FROM external_ids
             WHERE title_id = ?1 AND source = 'tmdb' AND is_primary = 1 LIMIT 1",
            [title_id],
            |row| row.get(0),
        )
        .optional()?;
    let title_boundary = title_boundary
        .map(|id| title_boundary_id("tv", id.parse::<i64>().unwrap_or_default()))
        .unwrap_or_else(|| format!("title:{title_id}"));

    Ok(Some(SeasonHeader {
        title_boundary,
        name,
        overview,
        poster_path,
        air_date,
    }))
}

pub fn season_detail(
    conn: &Connection,
    title_id: i64,
    season_number: i64,
    settings: &AppSettings,
) -> AppResult<Option<SeasonDetailDto>> {
    let _ = settings;
    let Some(header) = season_header(conn, title_id, season_number)? else {
        return Ok(None);
    };
    let episodes = load_episodes(conn, title_id, &header.title_boundary, season_number)?;
    Ok(Some(SeasonDetailDto {
        title_id: header.title_boundary,
        season_number,
        name: header.name,
        overview: header.overview,
        poster_path: header.poster_path,
        air_date: header.air_date,
        episodes,
        stale: false,
    }))
}

/// The shared metadata half of a season detail, without episode playback state.
///
/// Episode watched and progress flags are user owned, so the web surface fills
/// them from `db::scoped`.
pub(crate) fn season_detail_metadata(
    conn: &Connection,
    title_id: i64,
    season_number: i64,
) -> AppResult<Option<SeasonDetailDto>> {
    let Some(header) = season_header(conn, title_id, season_number)? else {
        return Ok(None);
    };
    let episodes = load_episodes_metadata(conn, title_id, &header.title_boundary, season_number)?;
    Ok(Some(SeasonDetailDto {
        title_id: header.title_boundary,
        season_number,
        name: header.name,
        overview: header.overview,
        poster_path: header.poster_path,
        air_date: header.air_date,
        episodes,
        stale: false,
    }))
}

fn load_seasons(conn: &Connection, title_id: i64) -> AppResult<Vec<SeasonSummaryDto>> {
    let mut statement = conn.prepare(
        "SELECT season_number, name, overview, poster_path, air_date, episode_count
         FROM seasons WHERE title_id = ?1 ORDER BY season_number ASC",
    )?;
    let seasons = statement
        .query_map([title_id], |row| {
            Ok(SeasonSummaryDto {
                season_number: row.get(0)?,
                name: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                overview: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                poster_path: row.get(3)?,
                air_date: row.get(4)?,
                episode_count: row.get::<_, Option<i64>>(5)?.unwrap_or(0),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(seasons)
}

fn load_episodes_metadata(
    conn: &Connection,
    title_id: i64,
    title_boundary: &str,
    season_number: i64,
) -> AppResult<Vec<EpisodeDto>> {
    let mut statement = conn.prepare(
        "SELECT id, season_number, episode_number, name, overview, still_path,
                air_date, runtime_min, special
         FROM episodes
         WHERE title_id = ?1 AND season_number = ?2
         ORDER BY episode_number ASC",
    )?;
    let episodes = statement
        .query_map(rusqlite::params![title_id, season_number], |row| {
            let id: i64 = row.get(0)?;
            Ok(EpisodeDto {
                id: crate::domain::episode_boundary_id(id),
                title_id: title_boundary.to_string(),
                season: row.get(1)?,
                number: row.get(2)?,
                name: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                overview: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                still_path: row.get(5)?,
                air_date: row.get(6)?,
                runtime_min: row.get(7)?,
                special: row.get::<_, i64>(8)? == 1,
                watched: false,
                progress: None,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(episodes)
}

fn load_episodes(
    conn: &Connection,
    title_id: i64,
    title_boundary: &str,
    season_number: i64,
) -> AppResult<Vec<EpisodeDto>> {
    let mut statement = conn.prepare(
        "SELECT e.id, e.season_number, e.episode_number, e.name, e.overview, e.still_path,
                e.air_date, e.runtime_min, e.special, ps.completed, ps.position_sec,
                ps.duration_sec, ps.updated_at
         FROM episodes e
         LEFT JOIN playback_state ps ON ps.title_id = e.title_id AND ps.episode_id = e.id
         WHERE e.title_id = ?1 AND e.season_number = ?2
         ORDER BY e.episode_number ASC",
    )?;
    let episodes = statement
        .query_map(rusqlite::params![title_id, season_number], |row| {
            let id: i64 = row.get(0)?;
            let completed: i64 = row.get(9).unwrap_or(0);
            let position: i64 = row.get(10).unwrap_or(0);
            let duration: i64 = row.get(11).unwrap_or(0);
            let updated_at: Option<i64> = row.get(12).ok();
            Ok(EpisodeDto {
                id: crate::domain::episode_boundary_id(id),
                title_id: title_boundary.to_string(),
                season: row.get(1)?,
                number: row.get(2)?,
                name: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                overview: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                still_path: row.get(5)?,
                air_date: row.get(6)?,
                runtime_min: row.get(7)?,
                special: row.get::<_, i64>(8)? == 1,
                watched: completed == 1,
                progress: updated_at.map(|updated_at| ProgressSummary {
                    episode_id: Some(crate::domain::episode_boundary_id(id)),
                    season: row.get(1).ok(),
                    episode: row.get(2).ok(),
                    position_sec: position,
                    duration_sec: duration,
                    percent: percent(position, duration),
                    updated_at,
                }),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(episodes)
}

fn load_external_ids(conn: &Connection, title_id: i64) -> AppResult<Vec<ExternalIdDto>> {
    let mut statement = conn.prepare(
        "SELECT source, external_id, is_primary FROM external_ids
         WHERE title_id = ?1 ORDER BY is_primary DESC, source ASC",
    )?;
    let ids = statement
        .query_map([title_id], |row| {
            Ok(ExternalIdDto {
                source: row.get(0)?,
                id: row.get(1)?,
                primary: row.get::<_, i64>(2)? == 1,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

pub(crate) fn load_library_entry(
    conn: &Connection,
    title_id: i64,
) -> AppResult<Option<LibraryEntryDto>> {
    conn.query_row(
        "SELECT status, rating, favorite, notes, added_at, updated_at, last_activity_at
         FROM library WHERE title_id = ?1",
        [title_id],
        |row| {
            Ok(LibraryEntryDto {
                title_id: format!("title:{title_id}"),
                status: row.get(0)?,
                rating: row.get(1)?,
                favorite: row.get::<_, i64>(2)? == 1,
                notes: row.get(3)?,
                added_at: row.get(4)?,
                updated_at: row.get(5)?,
                last_activity_at: row.get(6)?,
                title: None,
                progress: None,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

fn load_next_up(conn: &Connection, title_id: i64) -> AppResult<Option<NextUpDto>> {
    let latest: Option<(i64, i64)> = conn
        .query_row(
            "SELECT e.season_number, e.episode_number
             FROM playback_state ps
             JOIN episodes e ON e.id = ps.episode_id
             WHERE ps.title_id = ?1 AND ps.completed = 1 AND ps.episode_id > 0
             ORDER BY e.season_number DESC, e.episode_number DESC LIMIT 1",
            [title_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    next_episode_after(conn, title_id, latest)
}

/// The next episode after the last completed one, or the first episode.
pub(crate) fn next_episode_after(
    conn: &Connection,
    title_id: i64,
    latest: Option<(i64, i64)>,
) -> AppResult<Option<NextUpDto>> {
    let next = match latest {
        Some((season, episode)) => conn
            .query_row(
                "SELECT id, season_number, episode_number, name, still_path, air_date
                 FROM episodes
                 WHERE title_id = ?1 AND special = 0
                   AND (season_number > ?2 OR (season_number = ?2 AND episode_number > ?3))
                 ORDER BY season_number ASC, episode_number ASC LIMIT 1",
                rusqlite::params![title_id, season, episode],
                |row| Ok(next_up_from_row(row)),
            )
            .optional()?,
        None => conn
            .query_row(
                "SELECT id, season_number, episode_number, name, still_path, air_date
                 FROM episodes
                 WHERE title_id = ?1 AND special = 0
                 ORDER BY season_number ASC, episode_number ASC LIMIT 1",
                [title_id],
                |row| Ok(next_up_from_row(row)),
            )
            .optional()?,
    };

    Ok(next)
}

fn next_up_from_row(row: &rusqlite::Row<'_>) -> NextUpDto {
    let id: i64 = row.get(0).unwrap_or(0);
    NextUpDto {
        episode_id: crate::domain::episode_boundary_id(id),
        season: row.get(1).unwrap_or(0),
        episode: row.get(2).unwrap_or(0),
        name: row
            .get::<_, Option<String>>(3)
            .unwrap_or_default()
            .unwrap_or_default(),
        still_path: row.get(4).unwrap_or_default(),
        air_date: row.get(5).unwrap_or_default(),
    }
}

fn load_offer_summaries(
    conn: &Connection,
    ids: &[i64],
    region: &str,
) -> AppResult<OfferSummaryMap> {
    let placeholders = placeholders(ids.len());
    let sql = format!(
        "SELECT o.title_id, p.slug, o.monetization, p.kind
         FROM offers o JOIN providers p ON p.id = o.provider_id
         WHERE o.region = ?1 AND o.title_id IN ({placeholders})
         ORDER BY p.display_priority ASC, p.name ASC"
    );
    let mut values = vec![Value::Text(region.to_string())];
    values.extend(ids.iter().map(|id| Value::Integer(*id)));
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(values.iter()), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;

    let mut result: OfferSummaryMap = HashMap::new();
    for row in rows {
        let (title_id, slug, monetization, provider_kind) = row?;
        let entry = result.entry(title_id).or_default();
        if !entry.0.contains(&slug) {
            entry.0.push(slug.clone());
        }
        let availability_type = if provider_kind == "personal" {
            "local"
        } else {
            match monetization.as_str() {
                "rent" => "rent",
                "buy" => "buy",
                _ => "stream",
            }
        };
        if !entry
            .1
            .iter()
            .any(|item| item.provider_id == slug && item.availability_type == availability_type)
        {
            entry.1.push(AvailabilityDto {
                provider_id: slug,
                availability_type: availability_type.to_string(),
            });
        }
    }
    Ok(result)
}

fn load_offer_details(
    conn: &Connection,
    title_id: i64,
    region: &str,
    subscribed: &[String],
) -> AppResult<Vec<OfferDto>> {
    let mut statement = conn.prepare(
        "SELECT o.id, o.region, o.monetization, o.quality, o.price_cents, o.currency,
                o.deep_link, o.source, o.confidence, o.observed_at, o.expires_at,
                p.slug, p.name, p.tmdb_provider_id, p.logo_path, p.display_priority, p.kind
         FROM offers o JOIN providers p ON p.id = o.provider_id
         WHERE o.title_id = ?1 AND o.region = ?2
         ORDER BY p.display_priority ASC, o.monetization ASC",
    )?;
    let offers = statement
        .query_map(rusqlite::params![title_id, region], |row| {
            let slug: String = row.get(11)?;
            let provider_kind: String = row.get(16)?;
            let price_cents: i64 = row.get(4)?;
            let currency: Option<String> = row.get(5)?;
            Ok(OfferDto {
                id: format!("offer:{}", row.get::<_, i64>(0)?),
                region: row.get(1)?,
                provider: ProviderDto {
                    id: slug.clone(),
                    tmdb_provider_id: row.get(13)?,
                    name: row.get(12)?,
                    slug: slug.clone(),
                    logo_path: row.get(14)?,
                    display_priority: row.get(15)?,
                    local: provider_kind == "personal",
                    kind: provider_kind,
                    enabled: subscribed.iter().any(|item| item == &slug),
                },
                monetization: row.get(2)?,
                quality: row.get(3)?,
                price: if price_cents >= 0 {
                    currency.map(|currency| crate::domain::PriceDto {
                        amount_cents: price_cents,
                        currency,
                    })
                } else {
                    None
                },
                deep_link: row.get(6)?,
                source: row.get(7)?,
                confidence: row.get(8)?,
                observed_at: row.get(9)?,
                expires_at: row.get(10)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(offers)
}

fn load_recommendation_ids(conn: &Connection, refs: &[RecommendationRef]) -> AppResult<Vec<i64>> {
    let mut ids = Vec::new();
    for reference in refs.iter().take(20) {
        let id = find_title_id(
            conn,
            &title_boundary_id(&reference.tmdb_kind, reference.tmdb_id),
        )?;
        if let Some(id) = id {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn load_recommendations_metadata(
    conn: &Connection,
    refs: &[RecommendationRef],
    region: &str,
) -> AppResult<Vec<TitleSummary>> {
    let ids = load_recommendation_ids(conn, refs)?;
    load_summaries_with_user_state(conn, &ids, region, &HashSet::new(), &HashMap::new())
}

fn load_library_flags(conn: &Connection, ids: &[i64]) -> AppResult<HashSet<i64>> {
    let placeholders = placeholders(ids.len());
    let sql = format!("SELECT title_id FROM library WHERE title_id IN ({placeholders})");
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(ids.iter()), |row| row.get(0))?;
    Ok(rows.collect::<Result<HashSet<_>, _>>()?)
}

pub(crate) fn load_progress_map(
    conn: &Connection,
    ids: &[i64],
) -> AppResult<HashMap<i64, ProgressSummary>> {
    let placeholders = placeholders(ids.len());
    let sql = format!(
        "SELECT title_id, episode_id, season_number, episode_number, position_sec,
                duration_sec, updated_at
         FROM (
           SELECT ps.title_id, ps.episode_id, e.season_number, e.episode_number,
                  ps.position_sec, ps.duration_sec, ps.updated_at,
                  ROW_NUMBER() OVER (PARTITION BY ps.title_id ORDER BY ps.updated_at DESC) AS rn
           FROM playback_state ps
           LEFT JOIN episodes e ON e.id = ps.episode_id
           WHERE ps.title_id IN ({placeholders})
         )
         WHERE rn = 1"
    );
    let mut statement = conn.prepare(&sql)?;
    let rows = statement.query_map(params_from_iter(ids.iter()), |row| {
        let episode_id: i64 = row.get(1)?;
        Ok((
            row.get::<_, i64>(0)?,
            ProgressSummary {
                episode_id: (episode_id > 0)
                    .then(|| crate::domain::episode_boundary_id(episode_id)),
                season: row.get(2)?,
                episode: row.get(3)?,
                position_sec: row.get(4)?,
                duration_sec: row.get(5)?,
                percent: percent(row.get(4)?, row.get(5)?),
                updated_at: row.get(6)?,
            },
        ))
    })?;
    Ok(rows.collect::<Result<HashMap<_, _>, _>>()?)
}

fn title_record_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TitleRecord> {
    Ok(TitleRecord {
        id: row.get(0)?,
        kind: row.get(1)?,
        title: row.get(2)?,
        year: row.get(3)?,
        end_year: row.get(4)?,
        overview: row.get(5)?,
        runtime_min: row.get(6)?,
        status: row.get(7)?,
        content_rating: row.get(8)?,
        poster_path: row.get(9)?,
        backdrop_path: row.get(10)?,
        logo_path: row.get(11)?,
        vote_average: row.get(12)?,
        vote_count: row.get(13)?,
        metadata_json: row.get(14)?,
        tmdb_id: row.get(15)?,
    })
}

fn summary_from_record(
    record: TitleRecord,
    providers: Vec<String>,
    availability: Vec<AvailabilityDto>,
    in_library: bool,
    progress: Option<ProgressSummary>,
) -> TitleSummary {
    let metadata = parse_metadata(record.metadata_json.as_deref());
    let tmdb_id = record
        .tmdb_id
        .as_deref()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or_default();
    let tmdb_kind = if record.kind == "movie" {
        "movie"
    } else {
        "tv"
    };
    let id = if tmdb_id > 0 {
        title_boundary_id(tmdb_kind, tmdb_id)
    } else {
        format!("title:{}", record.id)
    };

    TitleSummary {
        id,
        tmdb_id,
        kind: media_kind_for_api(&record.kind).to_string(),
        title: record.title,
        year: record.year.unwrap_or_default(),
        end_year: record.end_year,
        certification: record.content_rating.unwrap_or_default(),
        runtime_min: record.runtime_min,
        season_count: metadata.season_count,
        episode_count: metadata.episode_count,
        avg_episode_min: metadata.avg_episode_min,
        status: record.status.unwrap_or_default(),
        network: metadata.networks.first().cloned().unwrap_or_default(),
        creators: metadata.creators,
        cast: metadata.cast,
        genres: metadata.genres,
        synopsis: record.overview.unwrap_or_default(),
        score: record.vote_average.unwrap_or(0.0),
        votes: record.vote_count.unwrap_or(0),
        poster_path: record.poster_path.unwrap_or_default(),
        backdrop_path: record.backdrop_path.unwrap_or_default(),
        logo_path: record.logo_path,
        accent: if metadata.accent.is_empty() {
            "#5c3b2e".to_string()
        } else {
            metadata.accent
        },
        providers,
        availability,
        in_library,
        progress,
    }
}

fn parse_metadata(raw: Option<&str>) -> TitleMetadata {
    raw.and_then(|value| serde_json::from_str::<TitleMetadata>(value).ok())
        .unwrap_or_default()
}

fn merge_metadata(existing: TitleMetadata, incoming: &TitleMetadata) -> TitleMetadata {
    TitleMetadata {
        genres: if incoming.genres.is_empty() {
            existing.genres
        } else {
            incoming.genres.clone()
        },
        networks: if incoming.networks.is_empty() {
            existing.networks
        } else {
            incoming.networks.clone()
        },
        creators: if incoming.creators.is_empty() {
            existing.creators
        } else {
            incoming.creators.clone()
        },
        cast: if incoming.cast.is_empty() {
            existing.cast
        } else {
            incoming.cast.clone()
        },
        credits: if incoming.credits.is_empty() {
            existing.credits
        } else {
            incoming.credits.clone()
        },
        videos: if incoming.videos.is_empty() {
            existing.videos
        } else {
            incoming.videos.clone()
        },
        recommendations: if incoming.recommendations.is_empty() {
            existing.recommendations
        } else {
            incoming.recommendations.clone()
        },
        season_count: incoming.season_count.or(existing.season_count),
        episode_count: incoming.episode_count.or(existing.episode_count),
        avg_episode_min: incoming.avg_episode_min.or(existing.avg_episode_min),
        accent: if incoming.accent.is_empty() {
            existing.accent
        } else {
            incoming.accent.clone()
        },
    }
}

pub fn sort_title(title: &str) -> String {
    let lower = title.trim().to_lowercase();
    for prefix in ["the ", "a ", "an "] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return rest.to_string();
        }
    }
    lower
}

fn placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count)
        .collect::<Vec<_>>()
        .join(",")
}

pub(crate) fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn seed_fixture_title(db: &Db) -> i64 {
        use crate::tmdb::models::MovieDetailRaw;
        use crate::tmdb::normalize::normalize_movie_detail;

        let raw: MovieDetailRaw =
            serde_json::from_str(include_str!("../../tests/fixtures/movie_detail.json"))
                .expect("fixture");
        let detail = normalize_movie_detail(&raw, "US", now_secs());
        db.with_conn(|conn| upsert_detail(conn, &detail))
            .expect("upsert")
    }

    #[test]
    fn detail_upsert_is_idempotent_and_loads_offers() {
        let db = Db::open_in_memory().expect("db");
        let first = seed_fixture_title(&db);
        let second = seed_fixture_title(&db);
        assert_eq!(first, second);

        db.with_conn(|conn| {
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM titles", [], |row| row.get(0))?;
            assert_eq!(count, 3);
            let offers: i64 =
                conn.query_row("SELECT COUNT(*) FROM offers", [], |row| row.get(0))?;
            assert_eq!(offers, 7);

            let detail = load_detail(conn, first, &crate::db::settings::AppSettings::default())?
                .expect("detail");
            assert_eq!(detail.title.title, "Fight Club");
            assert_eq!(detail.title.year, 1999);
            assert!(detail
                .title
                .availability
                .iter()
                .any(|item| item.availability_type == "stream"));
            assert!(detail.offers.iter().all(|offer| offer.price.is_none()));
            assert!(detail.offers.iter().all(|offer| offer.quality.is_none()));
            assert_eq!(detail.external_ids.len(), 4);
            assert_eq!(detail.recommendations.len(), 2);

            let gb = crate::db::settings::AppSettings {
                region: "GB".to_string(),
                ..Default::default()
            };
            let gb_detail = load_detail(conn, first, &gb)?.expect("gb detail");
            assert!(gb_detail.offers.is_empty());
            assert!(gb_detail.title.availability.is_empty());
            Ok(())
        })
        .expect("detail test");
    }

    #[test]
    fn local_search_matches_sort_title() {
        let db = Db::open_in_memory().expect("db");
        seed_fixture_title(&db);
        db.with_conn(|conn| {
            let results = search_local(conn, "fight", "US", 10)?;
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].title, "Fight Club");
            let miss = search_local(conn, "zzzz", "US", 10)?;
            assert!(miss.is_empty());
            Ok(())
        })
        .expect("search test");
    }

    #[test]
    fn boundary_ids_resolve() {
        let db = Db::open_in_memory().expect("db");
        let id = seed_fixture_title(&db);
        db.with_conn(|conn| {
            assert_eq!(find_title_id(conn, "tmdb:movie:550")?, Some(id));
            assert_eq!(find_title_id(conn, "550")?, Some(id));
            assert_eq!(find_title_id(conn, "tmdb:tv:550")?, None);
            assert!(resolve_title_id(conn, "tmdb:movie:999999").is_err());
            Ok(())
        })
        .expect("resolve test");
    }

    #[test]
    fn sort_title_strips_leading_articles() {
        assert_eq!(sort_title("The Matrix"), "matrix");
        assert_eq!(sort_title("A Quiet Place"), "quiet place");
        assert_eq!(sort_title("An Education"), "education");
        assert_eq!(sort_title("Breaking Bad"), "breaking bad");
    }

    fn search_summary(tmdb_id: i64, title: &str, year: i64) -> TitleSummary {
        TitleSummary {
            id: crate::domain::title_boundary_id("tv", tmdb_id),
            tmdb_id,
            kind: "series".to_string(),
            title: title.to_string(),
            year,
            genres: vec!["Animation".to_string()],
            ..TitleSummary::default()
        }
    }

    #[test]
    fn search_ranking_keeps_remakes_next_to_the_original() {
        let mut items = vec![
            search_summary(46298, "Hunter x Hunter", 2011),
            search_summary(63210, "Shadowhunters", 2016),
            search_summary(68098, "Monster Hunter Stories: Ride On", 2016),
            search_summary(4571, "Hunter", 1984),
            search_summary(45952, "Hunter x Hunter", 1999),
        ];

        rank_search_results(&mut items, "Hunter");

        assert_eq!(items[0].title, "Hunter");
        assert_eq!(items[1].title, "Hunter x Hunter");
        assert_eq!(items[1].year, 2011);
        assert_eq!(items[2].title, "Hunter x Hunter");
        assert_eq!(items[2].year, 1999);
        assert_eq!(items[3].title, "Shadowhunters");
        assert_eq!(items[4].title, "Monster Hunter Stories: Ride On");
    }

    #[test]
    fn search_ranking_keeps_both_hunter_x_hunter_versions_on_top() {
        let mut items = vec![
            search_summary(46298, "Hunter x Hunter", 2011),
            search_summary(63210, "Shadowhunters", 2016),
            search_summary(211755, "Hunter x Hunter: Phantom Rouge", 2013),
            search_summary(45952, "Hunter x Hunter", 1999),
            search_summary(68098, "Monster Hunter Stories: Ride On", 2016),
        ];

        rank_search_results(&mut items, "Hunter x Hunter");

        assert_eq!(items[0].title, "Hunter x Hunter");
        assert_eq!(items[0].year, 2011);
        assert_eq!(items[1].title, "Hunter x Hunter");
        assert_eq!(items[1].year, 1999);
        assert_eq!(items[2].title, "Hunter x Hunter: Phantom Rouge");
    }

    #[test]
    fn search_ranking_prefers_the_year_the_person_typed() {
        let mut items = vec![
            search_summary(46298, "Hunter x Hunter", 2011),
            search_summary(45952, "Hunter x Hunter", 1999),
        ];

        rank_search_results(&mut items, "Hunter x Hunter 1999");

        assert_eq!(items[0].year, 1999);
        assert_eq!(items[1].year, 2011);
    }

    #[test]
    fn search_ranking_folds_the_multiplication_sign() {
        assert_eq!(
            normalize_search_title("HUNTER×HUNTER"),
            normalize_search_title("Hunter x Hunter")
        );
        assert_eq!(normalize_search_title("Hunter × Hunter"), "hunterxhunter");

        let mut items = vec![
            search_summary(46298, "Hunter x Hunter", 2011),
            search_summary(45952, "HUNTER×HUNTER", 1999),
        ];

        rank_search_results(&mut items, "hunter x hunter");

        assert_eq!(items.len(), 2);
        assert_eq!(items[0].year, 2011);
        assert_eq!(items[1].year, 1999);
    }
}
