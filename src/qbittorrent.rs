//! Reads the progress of downloads from qBittorrent, including ones that weren't
//! started by Sonarr.

use reqwest::{
    Client, Response, StatusCode,
    header::{CONTENT_TYPE, COOKIE, SET_COOKIE},
};
use serde::Deserialize;
use thiserror::Error;
use time::OffsetDateTime;
use tokio::sync::Mutex;
use url::form_urlencoded;

use crate::config::QbittorrentConfig;
use crate::sonarr::DownloadState;

/// Finished torrents are only of interest until they are imported.
const RECENT_SECONDS: i64 = 24 * 60 * 60;
const RECENT_LIMIT: &str = "50";
/// What qBittorrent reports as the time left when it can't tell.
const UNKNOWN_ETA: i64 = 8_640_000;

#[derive(Debug)]
pub struct QbittorrentClient {
    http: Client,
    config: QbittorrentConfig,
    cookie: Mutex<Option<String>>,
}

#[derive(Debug, Deserialize)]
pub struct QbittorrentDownload {
    pub hash: String,
    pub progress: f64,
    state: String,
    #[serde(default)]
    eta: i64,
    #[serde(default)]
    completion_on: i64,
}

impl QbittorrentDownload {
    pub fn state(&self) -> DownloadState {
        match self.state.as_str() {
            _ if self.progress >= 1.0 => DownloadState::Importing,
            "stalledDL" => DownloadState::Stalled,
            "queuedDL" => DownloadState::Queued,
            "pausedDL" | "stoppedDL" => DownloadState::Paused,
            "error" | "missingFiles" => DownloadState::Problem,
            _ => DownloadState::Downloading,
        }
    }

    pub fn seconds_left(&self) -> Option<u64> {
        let known = self.eta > 0 && self.eta < UNKNOWN_ETA && self.progress < 1.0;
        known.then(|| self.eta.unsigned_abs())
    }
}

impl QbittorrentClient {
    pub fn new(http: Client, config: QbittorrentConfig) -> Self {
        Self {
            http,
            config,
            cookie: Mutex::new(None),
        }
    }

    /// Unfinished torrents and ones that finished in the last day.
    pub async fn downloads(&self) -> Result<Vec<QbittorrentDownload>, QbittorrentError> {
        let mut downloads = self.torrents(&[("filter", "downloading")]).await?;
        let recent = self
            .torrents(&[
                ("filter", "completed"),
                ("sort", "completion_on"),
                ("reverse", "true"),
                ("limit", RECENT_LIMIT),
            ])
            .await?;
        let since = OffsetDateTime::now_utc().unix_timestamp() - RECENT_SECONDS;
        downloads.extend(
            recent
                .into_iter()
                .filter(|torrent| torrent.completion_on > since),
        );
        Ok(downloads)
    }

    async fn torrents(
        &self,
        params: &[(&str, &str)],
    ) -> Result<Vec<QbittorrentDownload>, QbittorrentError> {
        let mut cookie = self.cookie.lock().await;
        let mut response = self.send(params, cookie.as_deref()).await?;
        // Signed out, or never signed in.
        if response.status() == StatusCode::FORBIDDEN && self.config.username.is_some() {
            *cookie = Some(self.sign_in().await?);
            response = self.send(params, cookie.as_deref()).await?;
        }
        Ok(response.error_for_status()?.json().await?)
    }

    async fn send(
        &self,
        params: &[(&str, &str)],
        cookie: Option<&str>,
    ) -> Result<Response, QbittorrentError> {
        let mut url = self.config.url.join("api/v2/torrents/info")?;
        url.query_pairs_mut().extend_pairs(params);
        let mut request = self.http.get(url);
        if let Some(cookie) = cookie {
            request = request.header(COOKIE, cookie);
        }
        Ok(request.send().await?)
    }

    async fn sign_in(&self) -> Result<String, QbittorrentError> {
        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair(
                "username",
                self.config.username.as_deref().unwrap_or_default(),
            )
            .append_pair(
                "password",
                self.config.password.as_deref().unwrap_or_default(),
            )
            .finish();
        let response = self
            .http
            .post(self.config.url.join("api/v2/auth/login")?)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await?
            .error_for_status()?;
        response
            .headers()
            .get(SET_COOKIE)
            .and_then(|cookie| cookie.to_str().ok())
            .and_then(|cookie| cookie.split(';').next())
            .map(str::to_string)
            .ok_or(QbittorrentError::SignIn)
    }
}

#[derive(Debug, Error)]
pub enum QbittorrentError {
    #[error("failed to build qBittorrent request url")]
    Url(#[from] url::ParseError),
    #[error("http error when querying qBittorrent")]
    Http(#[from] reqwest::Error),
    #[error("qBittorrent didn't accept the username and password")]
    SignIn,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_torrent_states() {
        let torrents: Vec<QbittorrentDownload> = serde_json::from_str(
            r#"[
                {"hash":"a","progress":0.5,"state":"downloading","eta":90,"completion_on":-1},
                {"hash":"b","progress":0.5,"state":"stalledDL","eta":8640000},
                {"hash":"c","progress":0,"state":"stoppedDL"},
                {"hash":"d","progress":1,"state":"stalledUP","eta":60}
            ]"#,
        )
        .unwrap();
        let states: Vec<_> = torrents
            .iter()
            .map(|torrent| (torrent.state(), torrent.seconds_left()))
            .collect();
        assert_eq!(
            states,
            vec![
                (DownloadState::Downloading, Some(90)),
                (DownloadState::Stalled, None),
                (DownloadState::Paused, None),
                (DownloadState::Importing, None),
            ]
        );
    }
}
