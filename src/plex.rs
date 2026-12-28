//! Reads show and season posters from Plex.

use std::collections::HashMap;

use reqwest::{Client, Response, header::ACCEPT};
use serde::{Deserialize, de::DeserializeOwned};
use thiserror::Error;

use crate::config::PlexConfig;
use crate::ids::TvdbId;

const SHOWS: &str = "2";
const SEASONS: &str = "3";

/// Poster paths on the Plex server, by series and season. `None` is the show itself.
pub type Posters = HashMap<(TvdbId, Option<u32>), String>;

#[derive(Debug, Clone)]
pub struct PlexClient {
    http: Client,
    config: PlexConfig,
}

impl PlexClient {
    pub fn new(http: Client, config: PlexConfig) -> Self {
        Self { http, config }
    }

    /// The selected poster of every show and season in Plex's TV libraries.
    pub async fn posters(&self) -> Result<Posters, PlexError> {
        let libraries: Items<Library> = self.get("library/sections", &[]).await?;
        let mut posters = Posters::new();

        for library in libraries.into_inner() {
            if library.kind != "show" {
                continue;
            }
            let path = format!("library/sections/{}/all", library.key);
            let shows: Items<Item> = self
                .get(&path, &[("type", SHOWS), ("includeGuids", "1")])
                .await?;
            let seasons: Items<Item> = self.get(&path, &[("type", SEASONS)]).await?;
            add_posters(&mut posters, shows.into_inner(), seasons.into_inner());
        }

        Ok(posters)
    }

    /// Fetches a poster found by [`Self::posters`], scaled down to `width`.
    pub async fn poster(&self, path: &str, width: u32) -> Result<Response, PlexError> {
        let (width, height) = (width.to_string(), (width * 3 / 2).to_string());
        self.send(
            "photo/:/transcode",
            &[
                ("url", path),
                ("width", &width),
                ("height", &height),
                ("minSize", "1"),
            ],
        )
        .await
    }

    async fn get<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, &str)],
    ) -> Result<T, PlexError> {
        Ok(self.send(path, params).await?.json().await?)
    }

    async fn send(&self, path: &str, params: &[(&str, &str)]) -> Result<Response, PlexError> {
        let mut url = self.config.url.join(path)?;
        if !params.is_empty() {
            url.query_pairs_mut().extend_pairs(params);
        }
        let response = self
            .http
            .get(url)
            .header(ACCEPT, "application/json")
            .header("X-Plex-Token", &self.config.token)
            .send()
            .await?
            .error_for_status()?;
        Ok(response)
    }
}

fn add_posters(posters: &mut Posters, shows: Vec<Item>, seasons: Vec<Item>) {
    let mut tvdb_ids = HashMap::new();
    for show in shows {
        let Some(tvdb_id) = show.tvdb_id() else {
            continue;
        };
        tvdb_ids.insert(show.rating_key, tvdb_id);
        if let Some(thumb) = show.thumb {
            posters.entry((tvdb_id, None)).or_insert(thumb);
        }
    }
    for season in seasons {
        let show = season.parent_rating_key.as_ref();
        if let Some(tvdb_id) = show.and_then(|key| tvdb_ids.get(key))
            && let (Some(number), Some(thumb)) = (season.index, season.thumb)
        {
            posters.entry((*tvdb_id, Some(number))).or_insert(thumb);
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Items<T> {
    media_container: MediaContainer<T>,
}

impl<T> Items<T> {
    fn into_inner(self) -> Vec<T> {
        self.media_container.items
    }
}

#[derive(Debug, Deserialize)]
struct MediaContainer<T> {
    /// Left out by Plex when there is nothing to list.
    #[serde(
        alias = "Directory",
        alias = "Metadata",
        default = "Vec::new",
        bound(deserialize = "T: Deserialize<'de>")
    )]
    items: Vec<T>,
}

#[derive(Debug, Deserialize)]
struct Library {
    key: String,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    rating_key: String,
    parent_rating_key: Option<String>,
    index: Option<u32>,
    thumb: Option<String>,
    #[serde(rename = "Guid", default)]
    guids: Vec<Guid>,
}

impl Item {
    fn tvdb_id(&self) -> Option<TvdbId> {
        self.guids
            .iter()
            .find_map(|guid| guid.id.strip_prefix("tvdb://")?.parse().ok())
    }
}

#[derive(Debug, Deserialize)]
struct Guid {
    id: String,
}

#[derive(Debug, Error)]
pub enum PlexError {
    #[error("failed to build Plex request url")]
    Url(#[from] url::ParseError),
    // The url is left out, but the token isn't in it anyway.
    #[error("http error when querying Plex")]
    Http(#[from] reqwest::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_show_and_season_posters() {
        let shows: Items<Item> = serde_json::from_str(
            r#"{"MediaContainer":{"size":2,"Metadata":[
                {"ratingKey":"10","title":"Show","index":1,"thumb":"/library/metadata/10/thumb/1",
                 "Guid":[{"id":"imdb://tt1"},{"id":"tvdb://389597"}]},
                {"ratingKey":"20","title":"Unmatched","thumb":"/library/metadata/20/thumb/1"}
            ]}}"#,
        )
        .unwrap();
        let seasons: Items<Item> = serde_json::from_str(
            r#"{"MediaContainer":{"size":2,"Metadata":[
                {"ratingKey":"11","parentRatingKey":"10","index":2,"thumb":"/library/metadata/11/thumb/1"},
                {"ratingKey":"21","parentRatingKey":"20","index":1,"thumb":"/library/metadata/21/thumb/1"}
            ]}}"#,
        )
        .unwrap();

        let mut posters = Posters::new();
        add_posters(&mut posters, shows.into_inner(), seasons.into_inner());
        assert_eq!(posters.len(), 2);
        assert_eq!(
            posters[&(TvdbId(389597), None)],
            "/library/metadata/10/thumb/1"
        );
        assert_eq!(
            posters[&(TvdbId(389597), Some(2))],
            "/library/metadata/11/thumb/1"
        );

        let empty: Items<Item> = serde_json::from_str(r#"{"MediaContainer":{"size":0}}"#).unwrap();
        assert!(empty.into_inner().is_empty());
    }
}
