//! A page that shows the anime in Sonarr next to what SeaDex lists for it, and can
//! have Sonarr download a release.

use std::collections::{HashMap, HashSet, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Mutex, RwLock, Semaphore};
use tokio::task::JoinSet;
use tracing::{info, warn};
use url::{Host, Url};

use crate::ids::{AniListId, TvdbId};
use crate::plex::{PlexClient, Posters};
use crate::qbittorrent::QbittorrentClient;
use crate::releases::{Entry, Listing, Torrent};
use crate::scoring::ScoringConfig;
use crate::service::SearchService;
use crate::sonarr::{DownloadState, Series, SeriesFile, SonarrClient};

const PAGE: &str = include_str!("library.html");
/// Series with this Sonarr tag are shown even if they aren't mapped to AniList.
const ANIME_TAG: &str = "anime";
/// How old the overview can get before opening the page updates it.
const MAX_AGE: Duration = Duration::from_secs(10 * 60);
/// How old it has to be to update it on request.
const MIN_AGE: Duration = Duration::from_secs(20);
const MAX_CONCURRENT_REQUESTS: usize = 6;
const POSTER_WIDTH: u32 = 480;

struct Library {
    service: Arc<SearchService>,
    plex: Option<PlexClient>,
    qbittorrent: Option<QbittorrentClient>,
    current: RwLock<Option<Arc<Snapshot>>>,
    /// Held while updating, so that only one update runs at a time.
    update: Mutex<()>,
    /// Held while Sonarr searches, to go easy on its indexers.
    search: Mutex<()>,
}

struct Snapshot {
    created: Instant,
    json: Bytes,
    posters: Posters,
    /// Sonarr's series ids, for shows without a poster in Plex.
    series: HashMap<TvdbId, u32>,
    /// The releases that can be downloaded, by series, season and record id.
    downloadable: HashSet<(TvdbId, u32, String)>,
    /// The seasons each release is listed for, by lowercase info hash.
    torrents: HashMap<String, Vec<(TvdbId, u32)>>,
}

pub fn router(
    service: Arc<SearchService>,
    plex: Option<PlexClient>,
    qbittorrent: Option<QbittorrentClient>,
) -> Router {
    let library = Arc::new(Library {
        service,
        plex,
        qbittorrent,
        current: RwLock::new(None),
        update: Mutex::new(()),
        search: Mutex::new(()),
    });
    Router::new()
        .route("/", get(page))
        .route("/library", get(overview))
        .route("/library/queue", get(queue))
        .route("/library/download", post(download))
        .route("/library/poster/{tvdb_id}/{season}", get(poster))
        .with_state(library)
}

async fn page() -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-cache")], Html(PAGE))
}

#[derive(Debug, Deserialize)]
struct OverviewQuery {
    /// Set after a download finishes, when an old overview won't do.
    #[serde(default)]
    fresh: bool,
}

async fn overview(
    State(library): State<Arc<Library>>,
    Query(query): Query<OverviewQuery>,
) -> Response {
    let snapshot = if query.fresh {
        library.fresh_snapshot().await
    } else {
        library.snapshot().await
    };
    match snapshot {
        Ok(snapshot) => (
            [
                (header::CONTENT_TYPE, "application/json"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            snapshot.json.clone(),
        )
            .into_response(),
        Err(error) => {
            warn!(error = format!("{error:#}"), "failed to build the overview");
            let body = json!({ "error": error.to_string() });
            (StatusCode::BAD_GATEWAY, Json(body)).into_response()
        }
    }
}

async fn queue(State(library): State<Arc<Library>>) -> Response {
    match library.queue().await {
        Ok(queue) => ([(header::CACHE_CONTROL, "no-store")], Json(queue)).into_response(),
        Err(error) => {
            warn!(error = format!("{error:#}"), "failed to read the queue");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadRequest {
    tvdb_id: TvdbId,
    season: u32,
    /// The SeaDex record id of the release.
    release: String,
}

/// Has Sonarr download a release. Other websites can't call this from a visitor's
/// browser: [`Json`] only accepts a content type they need permission for, and
/// [`is_same_site`] stops ones that point their own domain at this server.
async fn download(
    State(library): State<Arc<Library>>,
    headers: HeaderMap,
    Json(request): Json<DownloadRequest>,
) -> Response {
    if !is_same_site(&headers, library.service.config.public_base_url.as_ref()) {
        warn!("refused a download requested through an unknown address");
        let body = json!({
            "error": "Open this page by IP address, or set SEADEXERR_PUBLIC_BASE_URL"
        });
        return (StatusCode::FORBIDDEN, Json(body)).into_response();
    }
    let (status, error) = match library.download(&request).await {
        Ok(true) => {
            info!(
                tvdb_id = %request.tvdb_id,
                season = request.season,
                torrent_id = request.release,
                "sent a release to Sonarr"
            );
            return StatusCode::NO_CONTENT.into_response();
        }
        Ok(false) => (
            StatusCode::NOT_FOUND,
            "Sonarr's search didn't find this release",
        ),
        Err(error) => {
            warn!(
                error = format!("{error:#}"),
                "failed to send a release to Sonarr"
            );
            (
                StatusCode::BAD_GATEWAY,
                "Sonarr couldn't start this download",
            )
        }
    };
    (status, Json(json!({ "error": error }))).into_response()
}

/// Whether a request comes from this page, opened through a local address or the
/// configured public one.
fn is_same_site(headers: &HeaderMap, public_url: Option<&Url>) -> bool {
    let text = |name| {
        headers
            .get(name)
            .and_then(|value: &HeaderValue| value.to_str().ok())
    };
    let Some(address) = text(header::HOST) else {
        return false;
    };
    if let Some(origin) = text(header::ORIGIN)
        && origin.split_once("://").map(|(_, host)| host) != Some(address)
    {
        return false;
    }
    let Ok(url) = Url::parse(&format!("http://{address}")) else {
        return false;
    };
    match url.host() {
        Some(Host::Domain(domain)) => {
            !domain.contains('.')
                || domain.ends_with(".local")
                || public_url.and_then(Url::host_str) == Some(domain)
        }
        Some(_) => true,
        None => false,
    }
}

/// Serves a season's poster, or the show's if `season` isn't a number.
async fn poster(
    State(library): State<Arc<Library>>,
    Path((tvdb_id, season)): Path<(TvdbId, String)>,
) -> Response {
    match library.poster(tvdb_id, season.parse().ok()).await {
        Ok(Some(image)) => image,
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            warn!(%tvdb_id, season, error = format!("{error:#}"), "failed to load a poster");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

impl Library {
    /// The latest overview. An old one is returned as is and updated in the background.
    async fn snapshot(self: &Arc<Self>) -> Result<Arc<Snapshot>> {
        if let Some(snapshot) = self.current.read().await.clone() {
            if snapshot.created.elapsed() > MAX_AGE {
                let library = self.clone();
                tokio::spawn(async move {
                    let Ok(_updating) = library.update.try_lock() else {
                        return;
                    };
                    if let Err(error) = library.refresh().await {
                        warn!(
                            error = format!("{error:#}"),
                            "failed to update the overview"
                        );
                    }
                });
            }
            return Ok(snapshot);
        }

        let _updating = self.update.lock().await;
        if let Some(snapshot) = self.current.read().await.clone() {
            return Ok(snapshot);
        }
        self.refresh().await
    }

    async fn fresh_snapshot(&self) -> Result<Arc<Snapshot>> {
        let _updating = self.update.lock().await;
        if let Some(snapshot) = self.current.read().await.clone()
            && snapshot.created.elapsed() < MIN_AGE
        {
            return Ok(snapshot);
        }
        self.refresh().await
    }

    async fn refresh(&self) -> Result<Arc<Snapshot>> {
        let snapshot = Arc::new(self.build().await?);
        *self.current.write().await = Some(snapshot.clone());
        Ok(snapshot)
    }

    async fn build(&self) -> Result<Snapshot> {
        let started = Instant::now();
        let sonarr = self
            .service
            .sonarr
            .as_ref()
            .context("This page needs Sonarr to be set up")?;

        let anime_tag = sonarr
            .tag_id(ANIME_TAG)
            .await
            .context("Couldn't reach Sonarr")?;
        let mut library = Vec::new();
        for series in sonarr.library().await.context("Couldn't reach Sonarr")? {
            let seasons = self
                .service
                .mappings
                .resolve_seasons(series.tvdb_id)
                .await
                .context("Couldn't read the AniList mappings")?;
            let tagged = anime_tag.is_some_and(|tag| series.tags.contains(&tag));
            if tagged || !seasons.is_empty() {
                library.push((series, seasons));
            }
        }
        library.sort_by(|(a, _), (b, _)| a.sort_title.cmp(&b.sort_title));

        let anilist_ids: HashSet<AniListId> = library
            .iter()
            .flat_map(|(_, seasons)| seasons)
            .filter(|(season, _)| *season > 0)
            .map(|(_, anilist_id)| *anilist_id)
            .collect();
        let anilist_ids: Vec<AniListId> = anilist_ids.into_iter().collect();

        let (files, entries, posters) = tokio::join!(
            series_files(sonarr, library.iter().map(|(series, _)| series.id)),
            self.service.releases.entries(&anilist_ids),
            self.posters(),
        );
        let files = files.context("Couldn't read the episode files from Sonarr")?;
        let entries: HashMap<AniListId, Entry> = entries
            .context("Couldn't reach SeaDex")?
            .into_iter()
            .map(|entry| (entry.anilist_id, entry))
            .collect();

        let shows: Vec<ShowView> = library
            .iter()
            .map(|(series, seasons)| {
                let files = files.get(&series.id).map_or(&[][..], Vec::as_slice);
                let scoring = &self.service.config.scoring;
                show_view(series, seasons, files, &entries, &posters, scoring)
            })
            .collect();
        info!(
            shows = shows.len(),
            entries = entries.len(),
            posters = posters.len(),
            seconds = started.elapsed().as_secs(),
            "updated the overview"
        );

        let downloadable = shows
            .iter()
            .flat_map(|show| show.seasons.iter().map(move |season| (show, season)))
            .flat_map(|(show, season)| {
                season
                    .entries
                    .iter()
                    .flat_map(|entry| &entry.releases)
                    .filter_map(|release| release.id.clone())
                    .map(|id| (show.tvdb_id, season.number, id))
            })
            .collect();

        let mut torrents: HashMap<String, Vec<(TvdbId, u32)>> = HashMap::new();
        for (series, seasons) in &library {
            for (season, anilist_id) in seasons.iter().filter(|(season, _)| *season > 0) {
                let listings = entries.get(anilist_id).map(|entry| &entry.listings);
                for torrent in listings
                    .into_iter()
                    .flatten()
                    .filter_map(|listing| listing.torrent.as_ref())
                {
                    if let Some(info_hash) = &torrent.info_hash {
                        let seasons = torrents.entry(info_hash.to_lowercase()).or_default();
                        if !seasons.contains(&(series.tvdb_id, *season)) {
                            seasons.push((series.tvdb_id, *season));
                        }
                    }
                }
            }
        }

        Ok(Snapshot {
            created: Instant::now(),
            json: serde_json::to_vec(&json!({ "shows": shows }))?.into(),
            posters,
            series: library
                .iter()
                .map(|(series, _)| (series.tvdb_id, series.id))
                .collect(),
            downloadable,
            torrents,
        })
    }

    /// What is being downloaded for the shows on the page. qBittorrent also knows
    /// about torrents that Sonarr didn't start.
    async fn queue(self: &Arc<Self>) -> Result<Vec<DownloadView>> {
        let snapshot = self.snapshot().await?;
        let sonarr = self
            .service
            .sonarr
            .as_ref()
            .context("Sonarr isn't set up")?;
        let (queue, torrents) = tokio::join!(sonarr.queue(), async {
            match &self.qbittorrent {
                Some(qbittorrent) => qbittorrent.downloads().await,
                None => Ok(Vec::new()),
            }
        });
        let torrents = torrents.unwrap_or_else(|error| {
            let error = format!("{:#}", anyhow::Error::from(error));
            warn!(error, "failed to read downloads from qBittorrent");
            Vec::new()
        });

        let tvdb_ids: HashMap<u32, TvdbId> = snapshot
            .series
            .iter()
            .map(|(tvdb_id, series_id)| (*series_id, *tvdb_id))
            .collect();
        let queue = queue?;
        let known: HashSet<String> = queue.iter().map(|download| download.id.clone()).collect();
        let mut views: Vec<DownloadView> = queue
            .into_iter()
            .filter_map(|download| {
                Some(DownloadView {
                    tvdb_id: *tvdb_ids.get(&download.series_id)?,
                    season: download.season,
                    id: download.id,
                    state: download.state,
                    progress: download.progress,
                    seconds_left: download.seconds_left,
                    problem: download.problem,
                })
            })
            .collect();

        for torrent in torrents {
            let id = torrent.hash.to_lowercase();
            if known.contains(&id) {
                continue;
            }
            for (tvdb_id, season) in snapshot.torrents.get(&id).into_iter().flatten() {
                views.push(DownloadView {
                    tvdb_id: *tvdb_id,
                    season: *season,
                    id: id.clone(),
                    state: torrent.state(),
                    progress: torrent.progress,
                    seconds_left: torrent.seconds_left(),
                    problem: None,
                });
            }
        }
        Ok(views)
    }

    async fn download(self: &Arc<Self>, request: &DownloadRequest) -> Result<bool> {
        let snapshot = self.snapshot().await?;
        let (Some(sonarr), Some(series_id)) =
            (&self.service.sonarr, snapshot.series.get(&request.tvdb_id))
        else {
            return Ok(false);
        };
        let release = (request.tvdb_id, request.season, request.release.clone());
        if !snapshot.downloadable.contains(&release) {
            return Ok(false);
        }
        let _searching = self.search.lock().await;
        Ok(sonarr
            .download(*series_id, request.season, &request.release)
            .await?)
    }

    async fn posters(&self) -> Posters {
        let Some(plex) = &self.plex else {
            return Posters::new();
        };
        plex.posters().await.unwrap_or_else(|error| {
            let error = format!("{:#}", anyhow::Error::from(error));
            warn!(error, "failed to list Plex posters; using Sonarr's");
            Posters::new()
        })
    }

    async fn poster(
        self: &Arc<Self>,
        tvdb_id: TvdbId,
        season: Option<u32>,
    ) -> Result<Option<Response>> {
        let snapshot = self.snapshot().await?;
        let path = snapshot.posters.get(&(tvdb_id, season));

        let response = if let (Some(plex), Some(path)) = (&self.plex, path) {
            plex.poster(path, POSTER_WIDTH).await?
        } else if let (Some(sonarr), Some(series_id)) =
            (&self.service.sonarr, snapshot.series.get(&tvdb_id))
        {
            sonarr.poster(*series_id).await?
        } else {
            return Ok(None);
        };

        // Never pass on anything but an image, whatever the server says it is.
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .filter(|value| value.as_bytes().starts_with(b"image/"))
            .cloned()
            .unwrap_or(HeaderValue::from_static("image/jpeg"));
        let image = response.bytes().await?;
        // The page adds a version to the address that changes with the poster.
        let cache = HeaderValue::from_static("private, max-age=2592000, immutable");
        Ok(Some(
            (
                [
                    (header::CONTENT_TYPE, content_type),
                    (header::CACHE_CONTROL, cache),
                    (
                        header::X_CONTENT_TYPE_OPTIONS,
                        HeaderValue::from_static("nosniff"),
                    ),
                ],
                image,
            )
                .into_response(),
        ))
    }
}

async fn series_files(
    sonarr: &SonarrClient,
    series_ids: impl Iterator<Item = u32>,
) -> Result<HashMap<u32, Vec<SeriesFile>>> {
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS));
    let mut requests = JoinSet::new();
    for series_id in series_ids {
        let (sonarr, semaphore) = (sonarr.clone(), semaphore.clone());
        requests.spawn(async move {
            let _permit = semaphore.acquire_owned().await?;
            anyhow::Ok((series_id, sonarr.series_files(series_id).await?))
        });
    }

    let mut files = HashMap::new();
    while let Some(result) = requests.join_next().await {
        let (series_id, series_files) = result??;
        files.insert(series_id, series_files);
    }
    Ok(files)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ShowView {
    title: String,
    year: u32,
    tvdb_id: TvdbId,
    monitored: bool,
    poster: String,
    seasons: Vec<SeasonView>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SeasonView {
    number: u32,
    monitored: bool,
    poster: String,
    episodes: u32,
    files: usize,
    size: u64,
    /// Release groups of the files, most common first.
    groups: Vec<String>,
    /// How many files are from a release on SeaDex.
    from_seadex: usize,
    /// How many files are from a release SeaDex marks Best.
    from_best: usize,
    entries: Vec<EntryView>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct EntryView {
    anilist_id: AniListId,
    notes: String,
    incomplete: bool,
    /// Whether Sonarr's searches for the season cover this entry.
    searched: bool,
    releases: Vec<ReleaseView>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReleaseView {
    /// Set if Sonarr can find this in a search for the season.
    id: Option<String>,
    /// Lowercase, for finding it in Sonarr's queue.
    info_hash: Option<String>,
    group: String,
    links: Vec<Link>,
    /// More than one if the group released its episodes separately.
    torrents: usize,
    best: bool,
    dual_audio: bool,
    remux: bool,
    tags: Vec<String>,
    size: u64,
    episode_size: u64,
    /// How many full-length files it has. It can cover only a part of the season.
    episodes: usize,
    /// How many of the season's files are from this release.
    files: usize,
    /// Whether this is what Sonarr would be offered first.
    pick: bool,
    /// Why Sonarr is never offered this.
    rejection: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadView {
    tvdb_id: TvdbId,
    season: u32,
    /// Lowercase info hash.
    id: String,
    state: DownloadState,
    progress: f64,
    seconds_left: Option<u64>,
    problem: Option<String>,
}

#[derive(Debug, Serialize)]
struct Link {
    name: String,
    url: String,
}

fn show_view(
    series: &Series,
    mapped: &[(u32, AniListId)],
    files: &[SeriesFile],
    entries: &HashMap<AniListId, Entry>,
    posters: &Posters,
    scoring: &ScoringConfig,
) -> ShowView {
    let show_poster = posters.get(&(series.tvdb_id, None));
    let mut seasons: Vec<SeasonView> = series
        .seasons
        .iter()
        .filter(|season| season.season_number > 0)
        .map(|season| {
            let number = season.season_number;
            let files: Vec<&SeriesFile> = files
                .iter()
                .filter(|file| file.season_number == number)
                .collect();
            let entries: Vec<&Entry> = mapped
                .iter()
                .filter(|(season, _)| *season == number)
                .filter_map(|(_, anilist_id)| entries.get(anilist_id))
                .collect();
            // Searches only use the first mapped entry.
            let searched = mapped
                .iter()
                .find(|(season, _)| *season == number)
                .map(|(_, anilist_id)| *anilist_id);
            let from = |wanted: fn(&Listing) -> bool| {
                files
                    .iter()
                    .filter(|file| {
                        entries
                            .iter()
                            .flat_map(|entry| &entry.listings)
                            .any(|listing| {
                                wanted(listing) && listing.file_sizes.contains(&file.size)
                            })
                    })
                    .count()
            };

            let poster = match posters.get(&(series.tvdb_id, Some(number))) {
                Some(path) => poster_url(series.tvdb_id, &number.to_string(), Some(path)),
                None => poster_url(series.tvdb_id, "show", show_poster),
            };
            SeasonView {
                number,
                monitored: series.monitored && season.monitored,
                poster,
                episodes: season
                    .statistics
                    .as_ref()
                    .map_or(0, |statistics| statistics.total_episode_count),
                files: files.len(),
                size: files.iter().map(|file| file.size).sum(),
                groups: release_groups(&files),
                from_seadex: from(|_| true),
                from_best: from(|listing| listing.is_best),
                entries: entries
                    .iter()
                    .map(|entry| {
                        entry_view(entry, searched == Some(entry.anilist_id), &files, scoring)
                    })
                    .collect(),
            }
        })
        .collect();
    seasons.sort_by_key(|season| season.number);

    ShowView {
        title: series.title.clone(),
        year: series.year,
        tvdb_id: series.tvdb_id,
        monitored: series.monitored,
        poster: poster_url(series.tvdb_id, "show", show_poster),
        seasons,
    }
}

/// `path` is only used for a version, so that browsers can keep posters until
/// they change.
fn poster_url(tvdb_id: TvdbId, season: &str, path: Option<&String>) -> String {
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    let version = hasher.finish();
    format!("library/poster/{tvdb_id}/{season}?v={version:x}")
}

fn release_groups(files: &[&SeriesFile]) -> Vec<String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for group in files
        .iter()
        .filter_map(|file| file.release_group.as_deref())
    {
        *counts.entry(group).or_default() += 1;
    }
    let mut groups: Vec<(&str, usize)> = counts.into_iter().collect();
    groups.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    groups
        .into_iter()
        .map(|(group, _)| group.to_string())
        .collect()
}

fn entry_view(
    entry: &Entry,
    searched: bool,
    files: &[&SeriesFile],
    scoring: &ScoringConfig,
) -> EntryView {
    let offered: Vec<Torrent> = entry
        .listings
        .iter()
        .filter_map(|listing| listing.torrent.clone())
        .filter(|torrent| searched && torrent.feature_count > 1 && scoring.is_allowed(torrent))
        .collect();
    let picks: HashSet<&str> = offered
        .iter()
        .zip(scoring.priorities(&offered))
        .filter(|(_, preferred)| *preferred)
        .map(|(torrent, _)| torrent.id.as_str())
        .collect();

    let mut releases: Vec<ReleaseView> = Vec::new();
    // The same release is often listed once for each tracker it is on.
    let mut seen: HashMap<(&str, u64, bool), usize> = HashMap::new();
    // Groups that released single episodes, which are shown as one release.
    let mut singles: HashMap<(&str, &str, bool, bool), usize> = HashMap::new();
    for listing in &entry.listings {
        let link = Link {
            name: listing.tracker.clone(),
            url: listing.url.clone(),
        };
        let pick = listing
            .torrent
            .as_ref()
            .is_some_and(|torrent| picks.contains(torrent.id.as_str()));
        let rejection = rejection(listing, scoring);
        let id = listing
            .torrent
            .as_ref()
            .filter(|_| searched && rejection.is_none())
            .map(|torrent| torrent.id.clone());
        let info_hash = listing
            .torrent
            .as_ref()
            .and_then(|torrent| torrent.info_hash.as_deref())
            .map(str::to_lowercase);

        let key = (
            listing.release_group.as_str(),
            listing.size_bytes,
            listing.is_best,
        );
        if let Some(index) = seen.get(&key) {
            let release = &mut releases[*index];
            release.links.push(link);
            release.pick |= pick;
            if release.id.is_none() {
                release.id = id;
            }
            // Private trackers' hashes can be redacted, so prefer a public one.
            if listing.tracker == "Nyaa" || release.info_hash.is_none() {
                release.info_hash = info_hash;
            }
            // Available if any of the trackers has it. Otherwise, the reason from
            // one that is set up says more than the tracker missing.
            release.rejection = match (release.rejection.take(), rejection) {
                (Some(_), Some(new)) if listing.torrent.is_some() => Some(new),
                (Some(known), Some(_)) => Some(known),
                _ => None,
            };
            continue;
        }
        let have = files
            .iter()
            .filter(|file| listing.file_sizes.contains(&file.size))
            .count();
        if listing.feature_count < 2 {
            let key = (
                listing.release_group.as_str(),
                listing.tracker.as_str(),
                listing.is_best,
                listing.dual_audio,
            );
            if let Some(index) = singles.get(&key) {
                let release = &mut releases[*index];
                release.torrents += 1;
                release.size += listing.size_bytes;
                release.files += have;
                release.episodes += listing.feature_count;
                continue;
            }
            singles.insert(key, releases.len());
        }
        seen.insert(key, releases.len());
        releases.push(ReleaseView {
            id,
            info_hash,
            group: listing.release_group.clone(),
            links: vec![link],
            best: listing.is_best,
            dual_audio: listing.dual_audio,
            remux: listing.is_remux,
            tags: listing.tags.clone(),
            size: listing.size_bytes,
            episode_size: listing.episode_bytes,
            episodes: listing.feature_count,
            files: have,
            torrents: 1,
            pick,
            rejection,
        });
    }
    releases.sort_by_key(|release| {
        (
            release.files == 0,
            !release.pick,
            release.rejection.is_some(),
            !release.best,
        )
    });

    EntryView {
        anilist_id: entry.anilist_id,
        notes: entry.notes.clone(),
        incomplete: entry.incomplete,
        searched,
        releases,
    }
}

fn rejection(listing: &Listing, scoring: &ScoringConfig) -> Option<String> {
    let Some(torrent) = &listing.torrent else {
        return Some(if listing.tags.iter().any(|tag| tag == "Incomplete") {
            "Incomplete".to_string()
        } else {
            format!("Only on {}", listing.tracker)
        });
    };
    if torrent.feature_count < 2 {
        return Some("Not a season pack".to_string());
    }
    scoring.rejection(torrent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::releases::Tracker;

    fn listing(group: &str, tracker: &str, features: usize, sizes: &[u64]) -> Listing {
        let size_bytes = sizes.iter().sum();
        let torrent = (tracker == "Nyaa").then(|| Torrent {
            id: format!("{group}{size_bytes}"),
            download_url: String::new(),
            source_url: String::new(),
            info_hash: None,
            published: None,
            created: None,
            feature_count: features,
            episode_bytes: sizes[0],
            is_remux: false,
            size_bytes,
            is_best: true,
            dual_audio: true,
            tags: Vec::new(),
            anilist_id: None,
            tracker: Tracker::Nyaa,
        });
        Listing {
            release_group: group.to_string(),
            tracker: tracker.to_string(),
            url: String::new(),
            is_best: true,
            dual_audio: true,
            tags: Vec::new(),
            size_bytes,
            episode_bytes: sizes[0],
            is_remux: false,
            feature_count: features,
            file_sizes: sizes.iter().copied().collect(),
            torrent,
        }
    }

    fn view(listings: Vec<Listing>, sizes: &[u64]) -> EntryView {
        let entry = Entry {
            anilist_id: AniListId(1),
            notes: String::new(),
            incomplete: false,
            listings,
        };
        let files: Vec<SeriesFile> = sizes
            .iter()
            .map(|size| SeriesFile {
                season_number: 1,
                size: *size,
                release_group: None,
            })
            .collect();
        let files: Vec<&SeriesFile> = files.iter().collect();
        entry_view(&entry, true, &files, &ScoringConfig::default())
    }

    #[test]
    fn only_accepts_requests_from_the_page() {
        let public = Url::parse("https://anime.example.com/").unwrap();
        let check = |host: &str, origin: Option<&str>| {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, host.parse().unwrap());
            if let Some(origin) = origin {
                headers.insert(header::ORIGIN, origin.parse().unwrap());
            }
            is_same_site(&headers, Some(&public))
        };
        assert!(check("192.168.1.2:2071", Some("http://192.168.1.2:2071")));
        assert!(check("anime.local", Some("http://anime.local")));
        assert!(check("seadexerr:2071", None));
        assert!(check(
            "anime.example.com",
            Some("https://anime.example.com")
        ));
        assert!(!check("192.168.1.2:2071", Some("https://evil.example")));
        assert!(!check("192.168.1.2:2071", Some("null")));
        assert!(!check("evil.example", Some("http://evil.example")));
    }

    #[test]
    fn merges_trackers_of_a_release() {
        let listings = vec![
            listing("Other", "AB", 2, &[7, 8]),
            listing("Group", "AB", 2, &[10, 11]),
            listing("Group", "Nyaa", 2, &[10, 11]),
        ];
        let releases = view(listings, &[10, 11, 99]).releases;
        assert_eq!(releases.len(), 2);
        assert_eq!(releases[0].group, "Group");
        assert_eq!(releases[0].links.len(), 2);
        assert_eq!(releases[0].files, 2);
        assert_eq!(releases[0].episodes, 2);
        assert!(releases[0].pick);
        assert_eq!(releases[0].id.as_deref(), Some("Group21"));
        assert_eq!(releases[1].id, None);
        assert_eq!(releases[0].rejection, None);
        assert_eq!(releases[1].rejection.as_deref(), Some("Only on AB"));
        assert!(!releases[1].pick);
    }

    #[test]
    fn merges_single_episodes_of_a_group() {
        let listings = vec![
            listing("Group", "Nyaa", 1, &[10]),
            listing("Group", "Nyaa", 1, &[11]),
        ];
        let releases = view(listings, &[10, 11]).releases;
        assert_eq!(releases.len(), 1);
        assert_eq!((releases[0].torrents, releases[0].files), (2, 2));
        assert_eq!(releases[0].size, 21);
        assert!(!releases[0].pick);
    }
}
