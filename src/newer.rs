//! Finds releases that should replace what Sonarr already has: a new best on
//! releases.moe that is newer than the release the current files came from.

use std::collections::HashSet;

use anyhow::Result;
use time::OffsetDateTime;
use tracing::{info, warn};

use crate::ids::TvdbId;
use crate::releases::{ReleasesClient, Torrent};
use crate::scoring::{PreferNewer, ScoringConfig};
use crate::sonarr::SonarrClient;

/// Where the files Sonarr has for one season came from.
#[derive(Debug, Clone, Default)]
pub struct SeasonFiles {
    /// The grab behind each file, or `None` when Sonarr's history doesn't say.
    pub sources: Vec<Option<Grab>>,
    /// Lowercase info hashes of everything ever grabbed for the season.
    pub grabbed: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Grab {
    /// Lowercase info hash of the grabbed torrent.
    pub info_hash: String,
    pub date: OffsetDateTime,
    /// Whether the release title is one Seadexerr generates.
    pub from_seadexerr: bool,
}

/// The id of the release in `packs`, one releases.moe entry's season packs, that
/// should be marked as newer than the files Sonarr has, if any.
pub async fn find(
    sonarr: &SonarrClient,
    client: &ReleasesClient,
    scoring: &ScoringConfig,
    tvdb_id: TvdbId,
    season: u32,
    packs: &[Torrent],
) -> Option<String> {
    if scoring.prefer_newer == PreferNewer::Off {
        return None;
    }
    let pick = candidate(packs, scoring)?;

    let check = is_newer(sonarr, client, scoring, tvdb_id, season, pick, packs);
    let result = match tokio::time::timeout(crate::http::TIMEOUT, check).await {
        Ok(result) => result,
        Err(elapsed) => Err(elapsed.into()),
    };
    match result {
        Ok(true) => {}
        Ok(false) => return None,
        Err(error) => {
            warn!(%tvdb_id, season, %error, "failed to compare a release with Sonarr's files");
            return None;
        }
    }

    let marked = scoring.prefer_newer == PreferNewer::On;
    info!(
        %tvdb_id,
        season,
        torrent_id = %pick.id,
        url = %pick.source_url,
        size_bytes = pick.size_bytes,
        marked,
        "best release is newer than Sonarr's files"
    );
    marked.then(|| pick.id.clone())
}

async fn is_newer(
    sonarr: &SonarrClient,
    client: &ReleasesClient,
    scoring: &ScoringConfig,
    tvdb_id: TvdbId,
    season: u32,
    pick: &Torrent,
    packs: &[Torrent],
) -> Result<bool> {
    let files = sonarr.season_files(tvdb_id, season).await?;
    let Some(unlisted) = replaces(pick, packs, &files, scoring) else {
        return Ok(false);
    };

    // A release listed under another entry covers other episodes of the season,
    // so it hasn't been replaced.
    for info_hash in unlisted {
        if client.is_listed(&info_hash).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The pick from `releases` that could replace a season's files: the highest
/// scorer, if it is marked Best. Ties go to the newest.
fn candidate<'a>(releases: &'a [Torrent], scoring: &ScoringConfig) -> Option<&'a Torrent> {
    let allowed: Vec<Torrent> = releases
        .iter()
        .filter(|release| !scoring.is_excluded(release))
        .cloned()
        .collect();
    let id = allowed
        .iter()
        .zip(scoring.priorities(&allowed))
        .filter(|(release, preferred)| *preferred && release.is_best)
        .max_by_key(|(release, _)| release.created)
        .map(|(release, _)| release.id.clone())?;

    releases.iter().find(|release| release.id == id)
}

/// Whether `pick` is newer than the release behind every file in the season.
/// `releases` is the full releases.moe entry, excluded releases included.
///
/// Returns the info hashes that must be confirmed as no longer listed on
/// releases.moe, or `None` if the files should be left alone. Any file of
/// unknown or non-SeaDex origin rules the season out, since Sonarr can accept a
/// season pack when only some of its episodes are upgrades. So does a file from a
/// release that is still an acceptable Best.
fn replaces(
    pick: &Torrent,
    releases: &[Torrent],
    files: &SeasonFiles,
    scoring: &ScoringConfig,
) -> Option<Vec<String>> {
    let created = pick.created?;
    // Private trackers' hashes can be redacted, which would defeat the check below.
    let pick_hash = pick.info_hash.as_deref()?.to_lowercase();
    if !pick_hash.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }

    // Offering a release again after it was grabbed could loop, e.g. when it
    // lacks an episode that the old release had.
    if files.sources.is_empty() || files.grabbed.contains(&pick_hash) {
        return None;
    }

    let mut unlisted = HashSet::new();
    for source in &files.sources {
        let grab = source.as_ref()?;
        let listed = releases.iter().find(|release| {
            release
                .info_hash
                .as_deref()
                .is_some_and(|hash| hash.eq_ignore_ascii_case(&grab.info_hash))
        });
        let older = match listed {
            Some(release) => {
                let current = release.is_best && !scoring.is_excluded(release);
                !current && release.id != pick.id && release.created? < created
            }
            None => {
                unlisted.insert(grab.info_hash.clone());
                // A repack can take over the old release's record, which then
                // keeps its creation date, so go by the last edit instead.
                grab.from_seadexerr && grab.date < pick.published.unwrap_or(created)
            }
        };
        if !older {
            return None;
        }
    }

    Some(unlisted.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::releases::Tracker;

    // Release ids in these tests double as info hashes, so they must be hex.
    const OLD: &str = "01d";
    const NEW: &str = "2e3";
    const REMOVED: &str = "4e5";
    const OTHER: &str = "6e7";

    /// A release that lost its Best mark.
    fn old_release() -> Torrent {
        Torrent {
            is_best: false,
            ..release(OLD, 1)
        }
    }

    fn check(pick: &Torrent, releases: &[Torrent], files: &SeasonFiles) -> Option<Vec<String>> {
        replaces(pick, releases, files, &ScoringConfig::default())
    }

    fn day(day: i64) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH + time::Duration::days(day)
    }

    fn release(id: &str, created: i64) -> Torrent {
        Torrent {
            id: id.to_string(),
            download_url: String::new(),
            source_url: String::new(),
            info_hash: Some(id.to_string()),
            published: None,
            created: Some(day(created)),
            feature_count: 12,
            episode_bytes: 0,
            is_remux: false,
            size_bytes: 100,
            is_best: true,
            dual_audio: true,
            tags: Vec::new(),
            anilist_id: None,
            tracker: Tracker::Nyaa,
        }
    }

    fn grab(hash: &str, date: i64) -> Option<Grab> {
        Some(Grab {
            info_hash: hash.to_string(),
            date: day(date),
            from_seadexerr: true,
        })
    }

    fn files(sources: Vec<Option<Grab>>) -> SeasonFiles {
        let grabbed = sources
            .iter()
            .flatten()
            .map(|grab| grab.info_hash.clone())
            .collect();
        SeasonFiles { sources, grabbed }
    }

    #[test]
    fn candidate_is_the_newest_top_scoring_best() {
        let scoring = ScoringConfig::default();
        let japanese = Torrent {
            dual_audio: false,
            ..release("japanese", 9)
        };
        let alternative = Torrent {
            is_best: false,
            ..release("alternative", 8)
        };
        let releases = [release(OLD, 1), release(NEW, 5), japanese, alternative];
        assert_eq!(candidate(&releases, &scoring).unwrap().id, NEW);
        assert!(candidate(&releases[2..], &scoring).is_none());
    }

    #[test]
    fn replaces_an_older_listed_release() {
        let releases = [old_release(), release(NEW, 5)];
        let have_old = files(vec![grab(OLD, 2), grab(OLD, 2)]);
        let have_new = files(vec![grab(NEW, 6)]);
        assert_eq!(check(&releases[1], &releases, &have_old), Some(Vec::new()));
        assert_eq!(check(&releases[0], &releases, &have_new), None);
        assert_eq!(check(&releases[1], &releases, &have_new), None);
        assert_eq!(check(&releases[1], &releases, &files(vec![])), None);
    }

    #[test]
    fn unlisted_releases_need_confirming() {
        let releases = [release(NEW, 5)];
        let removed = files(vec![grab(REMOVED, 2)]);
        assert_eq!(
            check(&releases[0], &releases, &removed),
            Some(vec![REMOVED.to_string()])
        );
        // Grabbed when the pick was already available.
        let later = files(vec![grab(REMOVED, 6)]);
        assert_eq!(check(&releases[0], &releases, &later), None);
    }

    #[test]
    fn replaces_a_release_repacked_in_place() {
        let repacked = Torrent {
            published: Some(day(5)),
            ..release(NEW, 1)
        };
        let releases = [repacked];
        let have_old = files(vec![grab(OLD, 2)]);
        assert_eq!(
            check(&releases[0], &releases, &have_old),
            Some(vec![OLD.to_string()])
        );
        // Edited before the grab, so the files came from something else.
        let later = files(vec![grab(OLD, 6)]);
        assert_eq!(check(&releases[0], &releases, &later), None);
    }

    #[test]
    fn leaves_other_files_alone() {
        let releases = [old_release(), release(NEW, 5)];
        let unknown = files(vec![grab(OLD, 2), None]);
        assert_eq!(check(&releases[1], &releases, &unknown), None);

        let other_indexer = Grab {
            from_seadexerr: false,
            ..grab(OTHER, 2).unwrap()
        };
        let mixed = files(vec![grab(OLD, 2), Some(other_indexer)]);
        assert_eq!(check(&releases[1], &releases, &mixed), None);
    }

    #[test]
    fn never_offers_a_release_twice() {
        let releases = [old_release(), release(NEW, 5)];
        let mut have_old = files(vec![grab(OLD, 2)]);
        have_old.grabbed.insert(NEW.to_string());
        assert_eq!(check(&releases[1], &releases, &have_old), None);
    }

    #[test]
    fn keeps_a_release_that_is_still_best() {
        let have_old = files(vec![grab(OLD, 2)]);
        let releases = [release(OLD, 1), release(NEW, 5)];
        assert_eq!(check(&releases[1], &releases, &have_old), None);

        // Unless it wouldn't be offered anymore.
        let japanese = Torrent {
            dual_audio: false,
            ..release(OLD, 1)
        };
        let releases = [japanese, release(NEW, 5)];
        assert!(check(&releases[1], &releases, &have_old).is_some());
    }

    #[test]
    fn skips_picks_with_a_redacted_hash() {
        let redacted = Torrent {
            info_hash: Some("<redacted>".to_string()),
            ..release(NEW, 5)
        };
        let releases = [old_release(), redacted];
        let have_old = files(vec![grab(OLD, 2)]);
        assert_eq!(check(&releases[1], &releases, &have_old), None);
    }
}
