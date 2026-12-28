use std::{
    collections::HashMap,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use reqwest::{Client, Method, RequestBuilder, Response};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use thiserror::Error;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::{Mutex, RwLock};
use tokio::task;
use tracing::{trace, warn};

use crate::config::SonarrConfig;
use crate::ids::TvdbId;
use crate::newer::{Grab, SeasonFiles};

const CACHE_FILENAME: &str = "sonarr_titles.json";
/// Sonarr waits for all of its indexers when searching.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub struct SonarrClient {
    http: Client,
    config: SonarrConfig,
    cache: Arc<RwLock<HashMap<TvdbId, String>>>,
    persist_lock: Arc<Mutex<()>>,
    cache_path: PathBuf,
}

impl SonarrClient {
    pub fn new(http: Client, config: SonarrConfig, data_path: PathBuf) -> anyhow::Result<Self> {
        let cache_path = data_path.join(CACHE_FILENAME);

        let cache = load_cache(&cache_path)?;

        Ok(Self {
            http,
            config,
            cache: Arc::new(RwLock::new(cache)),
            persist_lock: Arc::new(Mutex::new(())),
            cache_path,
        })
    }

    pub async fn resolve_name(&self, tvdb_id: TvdbId) -> Result<String, SonarrError> {
        if let Some(cached) = self.cached_title(tvdb_id).await {
            trace!(%tvdb_id, "using cached Sonarr title");
            return Ok(cached);
        }

        let mut url = self
            .config
            .url
            .join("api/v3/series/lookup")
            .map_err(SonarrError::Url)?;

        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("term", &format!("tvdb:{tvdb_id}"));
        }

        trace!(
            %tvdb_id,
            url = %url,
            "requesting Sonarr series lookup"
        );

        let response = self
            .http
            .get(url)
            .header("X-Api-Key", &self.config.api_key)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            warn!(
                %tvdb_id,
                status = status.as_u16(),
                body = %body,
                "Sonarr series lookup returned non-success status"
            );
            return Err(SonarrError::Api {
                tvdb_id,
                status: status.as_u16(),
                body,
            });
        }

        let payload: Vec<SeriesLookupEntry> = response.json().await?;

        trace!(
            %tvdb_id,
            results = payload.len(),
            "Sonarr series lookup response received"
        );

        let Some(title) = payload.into_iter().find_map(|entry| entry.title) else {
            return Err(SonarrError::NotFound { tvdb_id });
        };

        if let Err(error) = self.store_title(tvdb_id, &title).await {
            warn!(%error, "failed to save Sonarr cache to disk");
        }

        Ok(title)
    }

    /// Traces the files Sonarr has for a season back to the torrents they came
    /// from. Empty if Sonarr doesn't have the series or any files for the season.
    pub async fn season_files(
        &self,
        tvdb_id: TvdbId,
        season: u32,
    ) -> Result<SeasonFiles, SonarrError> {
        let series: Vec<LibrarySeries> = self
            .get("api/v3/series", &[("tvdbId", tvdb_id.to_string())])
            .await?;
        let Some(series) = series.first() else {
            return Ok(SeasonFiles::default());
        };
        let series_id = ("seriesId", series.id.to_string());

        let mut files: Vec<EpisodeFile> = self
            .get("api/v3/episodefile", std::slice::from_ref(&series_id))
            .await?;
        files.retain(|file| file.season_number == season);
        if files.is_empty() {
            return Ok(SeasonFiles::default());
        }

        let history: Vec<HistoryRecord> = self
            .get(
                "api/v3/history/series",
                &[series_id, ("seasonNumber", season.to_string())],
            )
            .await?;

        Ok(trace_files(&files, &history))
    }

    /// Every series in Sonarr.
    pub async fn library(&self) -> Result<Vec<Series>, SonarrError> {
        self.get("api/v3/series", &[]).await
    }

    /// The id of the tag with this name, if there is one.
    pub async fn tag_id(&self, label: &str) -> Result<Option<u32>, SonarrError> {
        let tags: Vec<Tag> = self.get("api/v3/tag", &[]).await?;
        Ok(tags
            .into_iter()
            .find(|tag| tag.label.eq_ignore_ascii_case(label))
            .map(|tag| tag.id))
    }

    pub async fn series_files(&self, series_id: u32) -> Result<Vec<SeriesFile>, SonarrError> {
        self.get("api/v3/episodefile", &[("seriesId", series_id.to_string())])
            .await
    }

    /// Sonarr's own poster for a series.
    pub async fn poster(&self, series_id: u32) -> Result<Response, SonarrError> {
        self.send(
            &format!("api/v3/mediacover/{series_id}/poster-500.jpg"),
            &[],
        )
        .await
    }

    /// The downloads in Sonarr's queue, one for each season they are for.
    pub async fn queue(&self) -> Result<Vec<Download>, SonarrError> {
        let queue: Queue = self
            .get("api/v3/queue", &[("pageSize", "1000".to_string())])
            .await?;
        Ok(downloads(queue.records))
    }

    /// Has Sonarr search for a season and download the release with this SeaDex
    /// record id, even if it isn't an upgrade. Returns whether the search found it.
    pub async fn download(
        &self,
        series_id: u32,
        season: u32,
        record_id: &str,
    ) -> Result<bool, SonarrError> {
        let params = [
            ("seriesId", series_id.to_string()),
            ("seasonNumber", season.to_string()),
        ];
        let request = self.request(Method::GET, "api/v3/release", &params)?;
        let found: Vec<FoundRelease> = check(request.timeout(SEARCH_TIMEOUT).send().await?)
            .await?
            .json()
            .await?;

        let suffix = format!("({record_id})");
        let Some(release) = found
            .iter()
            .find(|release| release.title.ends_with(&suffix))
        else {
            return Ok(false);
        };
        let request = self.request(Method::POST, "api/v3/release", &[])?;
        check(
            request
                .timeout(SEARCH_TIMEOUT)
                .json(&json!({ "guid": release.guid, "indexerId": release.indexer_id }))
                .send()
                .await?,
        )
        .await?;
        Ok(true)
    }

    async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<T, SonarrError> {
        Ok(self.send(path, params).await?.json().await?)
    }

    async fn send(&self, path: &str, params: &[(&str, String)]) -> Result<Response, SonarrError> {
        check(self.request(Method::GET, path, params)?.send().await?).await
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        params: &[(&str, String)],
    ) -> Result<RequestBuilder, SonarrError> {
        let mut url = self.config.url.join(path).map_err(SonarrError::Url)?;
        if !params.is_empty() {
            url.query_pairs_mut().extend_pairs(params);
        }
        Ok(self
            .http
            .request(method, url)
            .header("X-Api-Key", &self.config.api_key))
    }

    async fn cached_title(&self, tvdb_id: TvdbId) -> Option<String> {
        let guard = self.cache.read().await;
        guard.get(&tvdb_id).cloned()
    }

    async fn store_title(&self, tvdb_id: TvdbId, title: &str) -> Result<(), SonarrError> {
        {
            let mut guard = self.cache.write().await;
            guard.insert(tvdb_id, title.to_string());
        }
        self.persist_cache().await
    }

    async fn persist_cache(&self) -> Result<(), SonarrError> {
        let _lock = self.persist_lock.lock().await;

        // Clone snapshot under the read lock, then offload serialization + write
        // to a blocking thread to avoid blocking tokio worker threads.
        let snapshot = {
            let guard = self.cache.read().await;
            guard.clone()
        };

        let path = self.cache_path.clone();

        let result = task::spawn_blocking(
            move || -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                let json = serde_json::to_vec_pretty(&snapshot)?;
                crate::fs::write_atomic(&path, &json)?;
                Ok(())
            },
        )
        .await
        .map_err(|source| SonarrError::CacheWrite {
            source: std::io::Error::other(format!("join error: {source}")),
            path: self.cache_path.clone(),
        })?;

        if let Err(err) = result {
            return Err(SonarrError::CacheWrite {
                source: std::io::Error::other(err.to_string()),
                path: self.cache_path.clone(),
            });
        }

        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct SeriesLookupEntry {
    #[serde(default)]
    title: Option<String>,
}

async fn check(response: Response) -> Result<Response, SonarrError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    Err(SonarrError::Status {
        path: response.url().path().to_string(),
        status: status.as_u16(),
        body: response.text().await.unwrap_or_default(),
    })
}

#[derive(Debug, Deserialize)]
struct Queue {
    #[serde(default)]
    records: Vec<QueueItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueItem {
    series_id: Option<u32>,
    season_number: Option<u32>,
    download_id: Option<String>,
    #[serde(default)]
    size: f64,
    #[serde(default)]
    sizeleft: f64,
    timeleft: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    tracked_download_state: String,
    #[serde(default)]
    status_messages: Vec<StatusMessage>,
    error_message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StatusMessage {
    #[serde(default)]
    messages: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DownloadState {
    Queued,
    Downloading,
    Stalled,
    Paused,
    Importing,
    /// It needs attention, see [`Download::problem`].
    Problem,
}

#[derive(Debug)]
pub struct Download {
    pub series_id: u32,
    pub season: u32,
    /// Lowercase info hash, for torrents.
    pub id: String,
    pub state: DownloadState,
    /// From 0 to 1.
    pub progress: f64,
    pub seconds_left: Option<u64>,
    /// Why Sonarr can't download or import it.
    pub problem: Option<String>,
}

/// A season pack has a record for each of its episodes, all with the size and
/// progress of the whole pack.
fn downloads(records: Vec<QueueItem>) -> Vec<Download> {
    let mut downloads: Vec<Download> = Vec::new();
    for item in records {
        let (Some(series_id), Some(season), Some(id)) =
            (item.series_id, item.season_number, item.download_id)
        else {
            continue;
        };
        let id = id.to_lowercase();
        if downloads
            .iter()
            .any(|known| (known.series_id, known.season, &known.id) == (series_id, season, &id))
        {
            continue;
        }

        let progress = if item.size > 0.0 {
            1.0 - item.sizeleft / item.size
        } else {
            0.0
        };
        let problem = item
            .status_messages
            .into_iter()
            .find_map(|status| status.messages.into_iter().next())
            .or(item.error_message);
        let stalled = problem
            .as_ref()
            .is_some_and(|problem| problem.contains("stalled"));
        let state = match (item.status.as_str(), item.tracked_download_state.as_str()) {
            _ if stalled => DownloadState::Stalled,
            _ if problem.is_some() => DownloadState::Problem,
            ("failed" | "downloadClientUnavailable", _) => DownloadState::Problem,
            ("completed", _) | (_, "importPending" | "importing") => DownloadState::Importing,
            ("paused", _) => DownloadState::Paused,
            ("queued" | "delay", _) => DownloadState::Queued,
            _ => DownloadState::Downloading,
        };
        downloads.push(Download {
            series_id,
            season,
            id,
            state,
            progress,
            seconds_left: item.timeleft.as_deref().and_then(parse_timeleft),
            problem: problem.filter(|_| !stalled),
        });
    }
    downloads
}

/// Parses `[days.]hours:minutes:seconds`.
fn parse_timeleft(value: &str) -> Option<u64> {
    let (days, time) = match value.split_once('.') {
        Some((days, time)) if !days.contains(':') => (days.parse().ok()?, time),
        _ => (0, value),
    };
    let mut parts = time
        .split(':')
        .map(|part| part.split('.').next()?.parse::<u64>().ok());
    let (hours, minutes, seconds) = (parts.next()??, parts.next()??, parts.next()??);
    let total = ((days * 24 + hours) * 60 + minutes) * 60 + seconds;
    (total > 0).then_some(total)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FoundRelease {
    guid: String,
    indexer_id: u32,
    title: String,
}

#[derive(Debug, Deserialize)]
struct Tag {
    id: u32,
    label: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Series {
    pub id: u32,
    pub tvdb_id: TvdbId,
    pub title: String,
    #[serde(default)]
    pub sort_title: String,
    #[serde(default)]
    pub year: u32,
    #[serde(default)]
    pub monitored: bool,
    #[serde(default)]
    pub tags: Vec<u32>,
    #[serde(default)]
    pub seasons: Vec<Season>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Season {
    pub season_number: u32,
    #[serde(default)]
    pub monitored: bool,
    pub statistics: Option<SeasonStatistics>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeasonStatistics {
    pub total_episode_count: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesFile {
    pub season_number: u32,
    pub size: u64,
    pub release_group: Option<String>,
}

#[derive(Debug, Deserialize)]
struct LibrarySeries {
    id: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EpisodeFile {
    id: u32,
    season_number: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryRecord {
    event_type: String,
    #[serde(default)]
    source_title: String,
    date: String,
    download_id: Option<String>,
    #[serde(default)]
    data: HistoryData,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryData {
    file_id: Option<String>,
}

/// Links each file to its import, and that import to the grab sharing its
/// download id, which is the info hash for torrents.
fn trace_files(files: &[EpisodeFile], history: &[HistoryRecord]) -> SeasonFiles {
    let mut grabs: HashMap<String, Grab> = HashMap::new();
    let mut imports: HashMap<&str, String> = HashMap::new();

    for record in history {
        let Some(download_id) = record.download_id.as_deref().map(str::to_lowercase) else {
            continue;
        };
        match record.event_type.as_str() {
            "grabbed" => {
                let Ok(date) = OffsetDateTime::parse(&record.date, &Rfc3339) else {
                    continue;
                };
                let grab = Grab {
                    info_hash: download_id.clone(),
                    date,
                    from_seadexerr: is_generated_title(&record.source_title),
                };
                // The same torrent can be grabbed more than once; keep the latest.
                match grabs.get(&download_id) {
                    Some(known) if known.date >= date => {}
                    _ => {
                        grabs.insert(download_id, grab);
                    }
                }
            }
            "downloadFolderImported" => {
                if let Some(file_id) = record.data.file_id.as_deref() {
                    imports.insert(file_id, download_id);
                }
            }
            _ => {}
        }
    }

    SeasonFiles {
        sources: files
            .iter()
            .map(|file| {
                let download_id = imports.get(file.id.to_string().as_str())?;
                grabs.get(download_id).cloned()
            })
            .collect(),
        grabbed: grabs.into_keys().collect(),
    }
}

/// Recognizes season pack titles made by Seadexerr, including those from before
/// record ids were added to them.
fn is_generated_title(title: &str) -> bool {
    let without_id = match title.rsplit_once(" (") {
        Some((rest, id)) if id.ends_with(')') => rest,
        _ => title,
    };
    without_id
        .strip_suffix(crate::service::NEWER_MARKER)
        .map_or(without_id, str::trim_end)
        .ends_with(" Bluray 1080p remux")
}

fn load_cache(path: &Path) -> Result<HashMap<TvdbId, String>, SonarrError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| SonarrError::CacheDir {
            source,
            path: parent.to_path_buf(),
        })?;
    }

    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(source) => {
            return Err(SonarrError::CacheRead {
                source,
                path: path.to_path_buf(),
            });
        }
    };

    if bytes.is_empty() {
        return Ok(HashMap::new());
    }

    let data: HashMap<TvdbId, String> =
        serde_json::from_slice(&bytes).map_err(|source| SonarrError::CacheParse {
            source,
            path: path.to_path_buf(),
        })?;

    Ok(data)
}

#[derive(Debug, Error)]
pub enum SonarrError {
    #[error("failed to build Sonarr request url")]
    Url(#[from] url::ParseError),
    #[error("http error when querying Sonarr api")]
    Http(#[from] reqwest::Error),
    #[error("Sonarr api returned {status} for tvdb {tvdb_id}: {body}")]
    Api {
        tvdb_id: TvdbId,
        status: u16,
        body: String,
    },
    #[error("Sonarr api returned {status} for {path}: {body}")]
    Status {
        path: String,
        status: u16,
        body: String,
    },
    #[error("no Sonarr series title found for tvdb {tvdb_id}")]
    NotFound { tvdb_id: TvdbId },
    #[error("failed to read cached Sonarr titles at {path}")]
    CacheRead {
        #[source]
        source: std::io::Error,
        path: PathBuf,
    },
    #[error("failed to write cached Sonarr titles at {path}")]
    CacheWrite {
        #[source]
        source: std::io::Error,
        path: PathBuf,
    },
    #[error("failed to parse cached Sonarr titles at {path}")]
    CacheParse {
        #[source]
        source: serde_json::Error,
        path: PathBuf,
    },
    #[error("failed to create cache directory at {path}")]
    CacheDir {
        #[source]
        source: std::io::Error,
        path: PathBuf,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn traces_files_to_their_grabs() {
        let files: Vec<EpisodeFile> = serde_json::from_str(
            r#"[{"id":1,"seasonNumber":2},{"id":2,"seasonNumber":2},{"id":3,"seasonNumber":2}]"#,
        )
        .unwrap();
        let history: Vec<HistoryRecord> = serde_json::from_str(
            r#"[
                {"eventType":"downloadFolderImported","sourceTitle":"[FLE] Show - S02E01","date":"2026-12-24T04:48:04Z","downloadId":"4574ACA7","data":{"fileId":"1"}},
                {"eventType":"downloadFolderImported","sourceTitle":"Show - S02E02","date":"2026-12-20T04:48:04Z","downloadId":"BEEF","data":{"fileId":"2"}},
                {"eventType":"downloadFolderImported","sourceTitle":"Show - S02E03","date":"2026-12-20T04:48:04Z","data":{"fileId":"3"}},
                {"eventType":"grabbed","sourceTitle":"Show S02 Bluray 1080p remux (sixoni30q6a4q8g)","date":"2026-12-24T03:29:47Z","downloadId":"4574ACA7","data":{"indexer":"Seadexerr"}},
                {"eventType":"grabbed","sourceTitle":"[Yameii] Show S2 [English Dub]","date":"2026-12-20T03:29:47Z","downloadId":"BEEF","data":{}}
            ]"#,
        )
        .unwrap();

        let traced = trace_files(&files, &history);
        assert_eq!(
            traced.sources,
            vec![
                Some(Grab {
                    info_hash: "4574aca7".to_string(),
                    date: OffsetDateTime::parse("2026-12-24T03:29:47Z", &Rfc3339).unwrap(),
                    from_seadexerr: true,
                }),
                Some(Grab {
                    info_hash: "beef".to_string(),
                    date: OffsetDateTime::parse("2026-12-20T03:29:47Z", &Rfc3339).unwrap(),
                    from_seadexerr: false,
                }),
                None,
            ]
        );
        assert_eq!(traced.grabbed.len(), 2);
    }

    #[test]
    fn reads_the_queue() {
        let queue: Queue = serde_json::from_str(
            r#"{"records":[
                {"seriesId":1,"seasonNumber":2,"downloadId":"AB","size":100,"sizeleft":25,"timeleft":"1.02:00:05","status":"downloading","trackedDownloadState":"downloading"},
                {"seriesId":1,"seasonNumber":2,"downloadId":"AB","size":100,"sizeleft":25,"status":"downloading"},
                {"seriesId":3,"seasonNumber":1,"downloadId":"CD","size":100,"sizeleft":100,"status":"warning","errorMessage":"The download is stalled with no connections"},
                {"seriesId":4,"seasonNumber":1,"downloadId":"EF","size":100,"sizeleft":0,"status":"completed","trackedDownloadState":"importPending","statusMessages":[{"title":"x","messages":["Not an upgrade"]}]},
                {"downloadId":"GH","size":1,"sizeleft":1}
            ]}"#,
        )
        .unwrap();
        let downloads = downloads(queue.records);
        assert_eq!(downloads.len(), 3);
        assert_eq!(downloads[0].id, "ab");
        assert_eq!(downloads[0].state, DownloadState::Downloading);
        assert_eq!(downloads[0].progress, 0.75);
        assert_eq!(downloads[0].seconds_left, Some(26 * 3600 + 5));
        assert_eq!(downloads[1].state, DownloadState::Stalled);
        assert_eq!(downloads[1].problem, None);
        assert_eq!(downloads[2].state, DownloadState::Problem);
        assert_eq!(downloads[2].problem.as_deref(), Some("Not an upgrade"));
    }

    #[test]
    fn recognizes_generated_titles() {
        assert!(is_generated_title("Code Geass S01 Bluray 1080p remux"));
        assert!(is_generated_title(
            "Solo Leveling S02 Bluray 1080p remux (sixoni30q6a4q8g)"
        ));
        assert!(is_generated_title(
            "Solo Leveling S02 Bluray 1080p remux SeaDexNewer (sixoni30q6a4q8g)"
        ));
        assert!(!is_generated_title("Show S01 1080p BluRay Remux-GROUP"));
    }

    fn make_config() -> SonarrConfig {
        SonarrConfig {
            url: reqwest::Url::parse("http://localhost:8989/").unwrap(),
            api_key: "test-key".to_string(),
        }
    }

    fn make_client(dir: &TempDir) -> SonarrClient {
        SonarrClient::new(
            crate::http::client().unwrap(),
            make_config(),
            dir.path().to_path_buf(),
        )
        .expect("client construction must succeed")
    }

    #[test]
    fn loads_cache_from_disk() {
        let dir = TempDir::new().unwrap();

        let missing = dir.path().join("missing.json");
        assert!(load_cache(&missing).unwrap().is_empty());

        let empty = dir.path().join("empty.json");
        std::fs::write(&empty, "").unwrap();
        assert!(load_cache(&empty).unwrap().is_empty());

        let populated = dir.path().join("populated.json");
        std::fs::write(&populated, r#"{"42":"Naruto","99":"Bleach"}"#).unwrap();
        let cache = load_cache(&populated).unwrap();
        assert_eq!(cache.get(&TvdbId(42)), Some(&"Naruto".to_string()));
        assert_eq!(cache.get(&TvdbId(99)), Some(&"Bleach".to_string()));

        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "not json").unwrap();
        assert!(matches!(
            load_cache(&bad),
            Err(SonarrError::CacheParse { .. })
        ));
    }

    #[tokio::test]
    async fn stores_and_retrieves_titles() {
        let dir = TempDir::new().unwrap();
        let client = make_client(&dir);

        assert_eq!(client.cached_title(TvdbId(42)).await, None);

        client.store_title(TvdbId(42), "Naruto").await.unwrap();
        assert_eq!(
            client.cached_title(TvdbId(42)).await,
            Some("Naruto".to_string())
        );

        let reloaded = load_cache(&dir.path().join(CACHE_FILENAME)).unwrap();
        assert_eq!(reloaded.get(&TvdbId(42)), Some(&"Naruto".to_string()));
    }

    #[tokio::test]
    async fn concurrent_stores_do_not_corrupt_cache() {
        let dir = TempDir::new().unwrap();
        let client = make_client(&dir);

        let mut handles = Vec::new();
        for i in 0..50 {
            let c = client.clone();
            handles.push(tokio::spawn(async move {
                c.store_title(
                    TvdbId(i),
                    &format!("Title {i} with some padding text to vary payload length {i}"),
                )
                .await
                .unwrap();
            }));
        }

        for handle in handles {
            handle.await.unwrap();
        }

        let reloaded = load_cache(&dir.path().join(CACHE_FILENAME)).unwrap();
        assert_eq!(reloaded.len(), 50);
        for i in 0..50 {
            assert_eq!(
                reloaded.get(&TvdbId(i)),
                Some(&format!(
                    "Title {i} with some padding text to vary payload length {i}"
                ))
            );
        }
    }
}
