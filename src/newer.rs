//! Finds releases that should replace what Sonarr already has: a new best on
//! releases.moe that is newer than the release the current files came from.

use std::collections::HashSet;

use time::OffsetDateTime;

use crate::releases::Torrent;
use crate::scoring::ScoringConfig;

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

/// The pick from `releases` that could replace a season's files: the highest
/// scorer, if it is marked Best. Ties go to the newest.
pub fn candidate<'a>(releases: &'a [Torrent], scoring: &ScoringConfig) -> Option<&'a Torrent> {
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
/// season pack when only some of its episodes are upgrades.
pub fn replaces(pick: &Torrent, releases: &[Torrent], files: &SeasonFiles) -> Option<Vec<String>> {
    let created = pick.created?;
    let pick_hash = pick.info_hash.as_deref()?.to_lowercase();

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
            Some(release) => release.id != pick.id && release.created? < created,
            None => {
                unlisted.insert(grab.info_hash.clone());
                grab.from_seadexerr && grab.date < created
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
        let releases = [release("old", 1), release("new", 5), japanese, alternative];
        assert_eq!(candidate(&releases, &scoring).unwrap().id, "new");
        assert!(candidate(&releases[2..], &scoring).is_none());
    }

    #[test]
    fn replaces_an_older_listed_release() {
        let releases = [release("old", 1), release("new", 5)];
        let have_old = files(vec![grab("old", 2), grab("old", 2)]);
        let have_new = files(vec![grab("new", 6)]);
        assert_eq!(
            replaces(&releases[1], &releases, &have_old),
            Some(Vec::new())
        );
        assert_eq!(replaces(&releases[0], &releases, &have_new), None);
        assert_eq!(replaces(&releases[1], &releases, &have_new), None);
        assert_eq!(replaces(&releases[1], &releases, &files(vec![])), None);
    }

    #[test]
    fn unlisted_releases_need_confirming() {
        let releases = [release("new", 5)];
        let removed = files(vec![grab("removed", 2)]);
        assert_eq!(
            replaces(&releases[0], &releases, &removed),
            Some(vec!["removed".to_string()])
        );
        // Grabbed when the pick was already available.
        let later = files(vec![grab("removed", 6)]);
        assert_eq!(replaces(&releases[0], &releases, &later), None);
    }

    #[test]
    fn leaves_other_files_alone() {
        let releases = [release("old", 1), release("new", 5)];
        let unknown = files(vec![grab("old", 2), None]);
        assert_eq!(replaces(&releases[1], &releases, &unknown), None);

        let other_indexer = Grab {
            from_seadexerr: false,
            ..grab("yameii", 2).unwrap()
        };
        let mixed = files(vec![grab("old", 2), Some(other_indexer)]);
        assert_eq!(replaces(&releases[1], &releases, &mixed), None);
    }

    #[test]
    fn never_offers_a_release_twice() {
        let releases = [release("old", 1), release("new", 5)];
        let mut have_old = files(vec![grab("old", 2)]);
        have_old.grabbed.insert("new".to_string());
        assert_eq!(replaces(&releases[1], &releases, &have_old), None);
    }
}
