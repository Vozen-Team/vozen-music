use crate::Error;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SkipAccess {
    #[default]
    Everyone,
    Moderators,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SkipMode {
    #[default]
    Instant,
    Majority,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MajorityScope {
    #[default]
    Call,
    Eligible,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SkipSettings {
    pub access: SkipAccess,
    pub mode: SkipMode,
    pub majority_scope: MajorityScope,
    #[serde(with = "crate::expansion::id_set")]
    pub moderator_roles: BTreeSet<u64>,
}

impl SkipSettings {
    pub fn allows(&self, manager: bool, moderator: bool, roles: &[u64]) -> bool {
        self.access == SkipAccess::Everyone
            || manager
            || if self.moderator_roles.is_empty() {
                moderator
            } else {
                roles.iter().any(|id| self.moderator_roles.contains(id))
            }
    }

    pub fn required_votes(&self, humans: usize, eligible: usize) -> usize {
        match self.mode {
            SkipMode::Instant => 1,
            SkipMode::Majority => match self.majority_scope {
                MajorityScope::Call => humans / 2 + 1,
                MajorityScope::Eligible => eligible / 2 + 1,
            },
        }
    }

    pub fn summary(&self) -> String {
        let access = match self.access {
            SkipAccess::Everyone => "Everyone in the voice channel",
            SkipAccess::Moderators => "Moderators only (server managers are always eligible)",
        };
        let mode = match (self.mode, self.majority_scope) {
            (SkipMode::Instant, _) => "Instant: one eligible member is enough",
            (SkipMode::Majority, MajorityScope::Call) => {
                "Majority of all humans in the voice channel"
            }
            (SkipMode::Majority, MajorityScope::Eligible) => {
                "Majority of eligible humans in the voice channel"
            }
        };
        let roles = if self.moderator_roles.is_empty() {
            "None: use server moderation permissions".to_owned()
        } else {
            let mut roles = self
                .moderator_roles
                .iter()
                .take(10)
                .map(|id| format!("<@&{id}>"))
                .collect::<Vec<_>>()
                .join(", ");
            if self.moderator_roles.len() > 10 {
                roles.push_str(" (additional roles omitted)");
            }
            roles
        };
        format!("Access: {access}\nMode: {mode}\nModerator roles: {roles}")
    }
}

pub struct SettingsStore {
    pub db: crate::expansion::Store,
    guilds: BTreeMap<u64, SkipSettings>,
    /// The JSON file imported into SQLite once. It is kept after the import.
    legacy: PathBuf,
}
impl SettingsStore {
    pub fn load(path: PathBuf) -> Result<Self, Error> {
        let db = crate::expansion::Store::open(&path.with_extension("sqlite3"), &path)?;
        let mut guilds = BTreeMap::new();
        for guild in db.servers()? {
            guilds.insert(guild, db.settings(guild)?.skip);
        }
        Ok(Self {
            db,
            guilds,
            legacy: path,
        })
    }

    /// Deletes every stored trace of servers Music left at least 30 days ago:
    /// their database rows, their cached skip settings and their entries in
    /// the imported JSON file. Servers `still_member` reports are kept.
    pub fn purge_departed(
        &mut self,
        now: i64,
        still_member: impl Fn(u64) -> bool,
    ) -> Result<Vec<u64>, Error> {
        let purged = self.db.purge_departed(now, &still_member)?;
        for guild in &purged {
            self.guilds.remove(guild);
        }
        // Runs every time, so a failed rewrite is retried on the next pass.
        let stored = self.db.stored_guilds()?;
        remove_legacy_servers(&self.legacy, |guild| {
            !stored.contains(&guild) && !still_member(guild)
        })
        .map_err(|e| format!("Could not update the imported skip settings file: {e}"))?;
        if !purged.is_empty() {
            self.db.checkpoint()?;
        }
        Ok(purged)
    }
    pub fn get(&self, guild: u64) -> SkipSettings {
        self.guilds.get(&guild).cloned().unwrap_or_default()
    }
    pub fn set(&mut self, guild: u64, settings: SkipSettings) -> Result<(), Error> {
        let mut config = self.db.settings(guild)?;
        config.skip = settings.clone();
        self.db.save(guild, config)?;
        self.guilds.insert(guild, settings);
        Ok(())
    }
    pub fn save(
        &mut self,
        guild: u64,
        settings: crate::expansion::ServerSettings,
    ) -> Result<crate::expansion::ServerSettings, Error> {
        let saved = self.db.save(guild, settings)?;
        self.guilds.insert(guild, saved.skip.clone());
        Ok(saved)
    }
}

/// Removes servers from the legacy skip-settings JSON, which is keyed by
/// server ID. Every server in it was imported into SQLite when the store
/// opened, and only the retention purge deletes imported settings, so a server
/// that has no SQLite data and that Music is not in was deleted. The file is
/// replaced in one rename; a missing file is fine.
fn remove_legacy_servers(
    path: &std::path::Path,
    deleted: impl Fn(u64) -> bool,
) -> Result<(), Error> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let mut servers: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(&bytes)?;
    let before = servers.len();
    servers.retain(|key, _| key.parse::<u64>().map_or(true, |guild| !deleted(guild)));
    if servers.len() == before {
        return Ok(());
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".purge");
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, serde_json::to_vec_pretty(&servers)?)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

#[derive(Debug, Default)]
pub struct SkipVotes {
    generation: usize,
    pub voters: BTreeSet<u64>,
    pub required: usize,
    requests: BTreeMap<u64, std::time::Instant>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct VoteProgress {
    pub votes: usize,
    pub required: usize,
    pub added: bool,
}

impl VoteProgress {
    pub fn passed(&self) -> bool {
        self.votes >= self.required
    }
}

impl SkipVotes {
    pub fn reset(&mut self, generation: usize) {
        self.generation = generation;
        self.voters.clear();
        self.required = 0;
        self.requests.clear();
    }

    /// Whether someone already voted to skip this recording.
    pub fn open(&self, generation: usize) -> bool {
        self.generation == generation && !self.voters.is_empty()
    }

    pub fn begin_request(
        &mut self,
        voter: u64,
        now: std::time::Instant,
        present: &BTreeSet<u64>,
    ) -> Result<(), Error> {
        self.requests.retain(|id, _| present.contains(id));
        if self.requests.get(&voter).is_some_and(|last| {
            now.saturating_duration_since(*last) < std::time::Duration::from_secs(2)
        }) {
            return Err("Please wait two seconds before voting again.".into());
        }
        self.requests.insert(voter, now);
        Ok(())
    }

    pub fn cast(
        &mut self,
        generation: usize,
        voter: u64,
        eligible: &BTreeSet<u64>,
        required: usize,
    ) -> Result<VoteProgress, Error> {
        if !eligible.contains(&voter) || required == 0 {
            return Err("You are not eligible to skip this track.".into());
        }
        if self.generation != generation {
            self.reset(generation);
        }
        self.voters.retain(|id| eligible.contains(id));
        let added = self.voters.insert(voter);
        self.required = required;
        Ok(VoteProgress {
            votes: self.voters.len(),
            required,
            added,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_vote_is_open_only_for_its_own_recording() {
        let mut votes = SkipVotes::default();
        assert!(!votes.open(0));
        votes.cast(3, 7, &BTreeSet::from([7, 8]), 2).unwrap();
        assert!(votes.open(3));
        assert!(!votes.open(4));
        votes.reset(4);
        assert!(!votes.open(4));
    }

    #[test]
    fn defaults_and_both_majority_scopes() {
        let mut policy = SkipSettings::default();
        assert!(policy.allows(false, false, &[]));
        assert_eq!(policy.required_votes(10, 2), 1);
        policy.mode = SkipMode::Majority;
        assert_eq!(policy.required_votes(10, 2), 6);
        assert_eq!(policy.required_votes(3, 3), 2);
        assert_eq!(policy.required_votes(1, 1), 1);
        policy.majority_scope = MajorityScope::Eligible;
        assert_eq!(policy.required_votes(10, 2), 2);
    }

    #[test]
    fn custom_roles_and_server_managers() {
        let mut policy = SkipSettings {
            access: SkipAccess::Moderators,
            ..Default::default()
        };
        assert!(!policy.allows(false, false, &[]));
        assert!(policy.allows(false, true, &[]));
        policy.moderator_roles.insert(22);
        assert!(!policy.allows(false, true, &[23]));
        assert!(policy.allows(false, false, &[22]));
        assert!(policy.allows(true, false, &[]));
    }

    #[test]
    fn duplicate_departed_and_previous_track_votes_do_not_count() {
        let mut votes = SkipVotes::default();
        let humans = BTreeSet::from([1, 2, 3]);
        assert!(!votes.cast(1, 1, &humans, 2).unwrap().passed());
        assert_eq!(
            votes.cast(1, 1, &humans, 2).unwrap(),
            VoteProgress {
                votes: 1,
                required: 2,
                added: false
            }
        );
        assert!(votes.cast(1, 2, &humans, 2).unwrap().passed());
        assert_eq!(
            votes.cast(1, 3, &BTreeSet::from([2, 3]), 2).unwrap().votes,
            2
        );
        assert_eq!(votes.cast(2, 3, &humans, 2).unwrap().votes, 1);
        assert!(votes.cast(2, 9, &humans, 2).is_err());
        votes.reset(2);
        assert!(votes.voters.is_empty());
    }

    #[test]
    fn repeated_vote_requests_are_throttled_without_delaying_a_new_track() {
        let mut votes = SkipVotes::default();
        let now = std::time::Instant::now();
        let present = BTreeSet::from([1, 2]);
        assert!(votes.begin_request(1, now, &present).is_ok());
        assert!(
            votes
                .begin_request(1, now + std::time::Duration::from_secs(1), &present)
                .is_err()
        );
        assert!(votes.begin_request(2, now, &present).is_ok());
        assert!(
            votes
                .begin_request(1, now + std::time::Duration::from_secs(2), &present)
                .is_ok()
        );
        votes.reset(1);
        assert!(votes.begin_request(1, now, &present).is_ok());
    }

    #[test]
    fn a_purge_clears_the_cache_and_the_imported_file_but_keeps_other_servers() {
        let root = std::env::temp_dir().join(format!(
            "vozen-skip-purge-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("skip-settings.json");
        fs::write(
            &path,
            br#"{"11":{"access":"moderators","mode":"majority","majority_scope":"eligible","moderator_roles":[22]},
                 "12":{"access":"moderators","mode":"majority","majority_scope":"eligible","moderator_roles":[33]}}"#,
        )
        .unwrap();
        let mut store = SettingsStore::load(path.clone()).unwrap();
        assert_eq!(store.get(11).moderator_roles, BTreeSet::from([22]));
        let left = 1_790_000_000;
        store.db.mark_departed(11, left).unwrap();
        let day_30 = left + crate::expansion::RETENTION_SECONDS;
        assert!(
            store
                .purge_departed(day_30 - 1, |_| false)
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.get(11).moderator_roles, BTreeSet::from([22]));
        assert_eq!(store.purge_departed(day_30, |_| false).unwrap(), vec![11]);
        assert_eq!(store.get(11), SkipSettings::default());
        assert_eq!(store.get(12).moderator_roles, BTreeSet::from([33]));
        let legacy: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(legacy.get("11").is_none());
        assert_eq!(legacy["12"]["moderator_roles"][0], 33);
        assert!(!root.join("skip-settings.json.purge").exists());
        // Entries added after the import have no SQLite rows: only those of
        // servers Music is not in are removed.
        let mut later = legacy.as_object().unwrap().clone();
        later.insert("13".into(), legacy["12"].clone());
        later.insert("14".into(), legacy["12"].clone());
        fs::write(&path, serde_json::to_vec(&later).unwrap()).unwrap();
        assert!(
            store
                .purge_departed(day_30, |guild| guild == 13)
                .unwrap()
                .is_empty()
        );
        let legacy: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(legacy.get("13").is_some() && legacy.get("12").is_some());
        assert!(legacy.get("14").is_none());
        drop(store);
        let store = SettingsStore::load(path.clone()).unwrap();
        assert_eq!(store.get(11), SkipSettings::default());
        assert_eq!(store.get(12).moderator_roles, BTreeSet::from([33]));
        drop(store);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn settings_survive_restart_and_corruption_fails_closed() {
        let root = std::env::temp_dir().join(format!(
            "vozen-skip-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = root.join("settings.json");
        let mut store = SettingsStore::load(path.clone()).unwrap();
        let policy = SkipSettings {
            access: SkipAccess::Moderators,
            mode: SkipMode::Majority,
            majority_scope: MajorityScope::Eligible,
            moderator_roles: BTreeSet::from([22, 33]),
        };
        store.set(11, policy.clone()).unwrap();
        store.set(12, SkipSettings::default()).unwrap();
        assert_eq!(SettingsStore::load(path.clone()).unwrap().get(11), policy);
        assert_eq!(store.get(13), SkipSettings::default());
        let invalid = SkipSettings {
            moderator_roles: BTreeSet::from([11]),
            ..Default::default()
        };
        assert!(store.set(11, invalid).is_err());
        assert_eq!(store.get(11), policy);
        drop(store);
        fs::write(path.with_extension("sqlite3"), b"broken SQLite").unwrap();
        assert!(SettingsStore::load(path).is_err());
        assert!(root.starts_with(std::env::temp_dir()));
        fs::remove_dir_all(root).unwrap();
    }
}
