use crate::{Error, skip::SkipSettings};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

mod tracker;
pub use tracker::Run;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RadioMode {
    #[default]
    Session,
    Always,
    AutoJoin,
}
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ChannelRule {
    pub allow: bool,
    #[serde(with = "id_set")]
    pub channels: BTreeSet<u64>,
}
impl ChannelRule {
    pub fn permits(&self, channel: u64) -> bool {
        self.channels.is_empty() && !self.allow || self.channels.contains(&channel) == self.allow
    }
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ServerSettings {
    pub revision: u64,
    pub skip: SkipSettings,
    pub volume: u8,
    pub default_station: String,
    pub radio_mode: RadioMode,
    #[serde(with = "optional_id")]
    pub voice_channel: Option<u64>,
    pub voice_rules: ChannelRule,
    pub text_rules: ChannelRule,
    #[serde(with = "id_set")]
    pub dj_roles: BTreeSet<u64>,
    pub djs_only: bool,
    pub player_locked: bool,
    pub announcements: bool,
    #[serde(with = "optional_id")]
    pub announcement_channel: Option<u64>,
    pub tips: bool,
    pub statistics: bool,
}
impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            revision: 0,
            skip: SkipSettings::default(),
            volume: 100,
            default_station: "lofi".into(),
            radio_mode: RadioMode::Session,
            voice_channel: None,
            voice_rules: ChannelRule::default(),
            text_rules: ChannelRule::default(),
            dj_roles: BTreeSet::new(),
            djs_only: false,
            player_locked: false,
            announcements: true,
            announcement_channel: None,
            tips: false,
            statistics: false,
        }
    }
}
impl ServerSettings {
    pub fn changes_shared_music_controls(&self, saved: &Self) -> bool {
        self.volume != saved.volume
            || self.default_station != saved.default_station
            || self.voice_channel != saved.voice_channel
            || self.voice_rules != saved.voice_rules
            || self.text_rules != saved.text_rules
            || self.dj_roles != saved.dj_roles
            || self.djs_only != saved.djs_only
            || self.player_locked != saved.player_locked
            || self.announcements != saved.announcements
            || self.announcement_channel != saved.announcement_channel
    }

    /// Every shared control is as saved or, for a restriction, back to its
    /// default. A server whose Premium ended may still take these off.
    pub fn only_removes_restrictions(&self, saved: &Self) -> bool {
        let open = ChannelRule::default();
        self.volume == saved.volume
            && self.default_station == saved.default_station
            && self.announcements == saved.announcements
            && self.announcement_channel == saved.announcement_channel
            && (self.voice_channel.is_none() || self.voice_channel == saved.voice_channel)
            && (self.voice_rules == open || self.voice_rules == saved.voice_rules)
            && (self.text_rules == open || self.text_rules == saved.text_rules)
            && (!self.djs_only || saved.djs_only)
            && (!self.player_locked || saved.player_locked)
            // Without DJs, a lock that stays on would let only managers through.
            && (self.dj_roles == saved.dj_roles
                || (self.dj_roles.is_empty() && !self.djs_only && !self.player_locked))
    }

    /// Drops roles and channels that no longer exist in Discord, and replaces a
    /// default station that left the catalog. Auto-join falls back to Session
    /// when one of its channels was removed; the flag reports that fallback.
    pub fn without_missing_resources(
        &self,
        roles: &BTreeSet<u64>,
        voice: &BTreeSet<u64>,
        text: &BTreeSet<u64>,
        stations: &BTreeSet<String>,
    ) -> (Self, bool) {
        let mut next = self.clone();
        next.dj_roles.retain(|id| roles.contains(id));
        next.skip.moderator_roles.retain(|id| roles.contains(id));
        next.voice_rules.channels.retain(|id| voice.contains(id));
        next.text_rules.channels.retain(|id| text.contains(id));
        next.voice_channel = next.voice_channel.filter(|id| voice.contains(id));
        next.announcement_channel = next.announcement_channel.filter(|id| text.contains(id));
        if !stations.contains(&next.default_station) {
            next.default_station = "lofi".into();
        }
        let channel_removed = next.voice_channel != self.voice_channel
            || next.announcement_channel != self.announcement_channel;
        let auto_join_off = next.radio_mode == RadioMode::AutoJoin && channel_removed;
        if auto_join_off {
            next.radio_mode = RadioMode::Session;
        }
        (next, auto_join_off)
    }

    pub fn permits_message_channel(&self, channel: u64, voice: bool) -> bool {
        if voice {
            self.voice_rules.permits(channel)
                && self.voice_channel.is_none_or(|fixed| fixed == channel)
        } else {
            self.text_rules.permits(channel)
        }
    }

    pub fn validate_resources(
        &self,
        guild: u64,
        roles: &BTreeSet<u64>,
        voice: &BTreeSet<u64>,
        text: &BTreeSet<u64>,
        stations: &BTreeSet<String>,
    ) -> Result<(), Error> {
        self.validate(guild)?;
        if !stations.contains(&self.default_station)
            || self
                .dj_roles
                .iter()
                .chain(&self.skip.moderator_roles)
                .any(|r| !roles.contains(r))
            || self.voice_rules.channels.iter().any(|c| !voice.contains(c))
            || self.text_rules.channels.iter().any(|c| !text.contains(c))
            || self.voice_channel.is_some_and(|c| !voice.contains(&c))
            || self
                .announcement_channel
                .is_some_and(|c| !text.contains(&c))
        {
            return Err("A selected role, channel or station is unavailable.".into());
        }
        if self.radio_mode == RadioMode::AutoJoin && self.announcement_channel.is_none() {
            return Err("Choose a text channel for Auto-join controls and errors.".into());
        }
        Ok(())
    }
    /// The dashboard shows these messages as they are, so each one names its
    /// own problem and has a translation in `web/dashboard-i18n.js`.
    pub fn validate(&self, guild: u64) -> Result<(), &'static str> {
        if self.dj_roles.len() > 50 {
            return Err("Choose at most 50 DJ roles.");
        }
        if self.skip.moderator_roles.len() > 50 {
            return Err("Choose at most 50 moderator roles.");
        }
        if self.voice_rules.channels.len() > 100 || self.text_rules.channels.len() > 100 {
            return Err("Choose at most 100 channels in each list.");
        }
        if guild == 0
            || self.volume > 100
            || self.default_station.is_empty()
            || self.dj_roles.contains(&0)
            || self.dj_roles.contains(&guild)
            || self.skip.moderator_roles.contains(&0)
            || self.skip.moderator_roles.contains(&guild)
            || self.voice_rules.channels.contains(&0)
            || self.text_rules.channels.contains(&0)
            || self.voice_channel == Some(0)
            || self.announcement_channel == Some(0)
        {
            return Err("Invalid server settings.");
        }
        if self.radio_mode == RadioMode::AutoJoin && self.voice_channel.is_none() {
            return Err("Choose a voice channel for Auto-join.");
        }
        if self
            .voice_channel
            .is_some_and(|id| !self.voice_rules.permits(id))
        {
            return Err("The selected voice channel is blocked by your rules.");
        }
        if self
            .announcement_channel
            .is_some_and(|id| !self.text_rules.permits(id))
        {
            return Err("The announcement channel is blocked by your rules.");
        }
        Ok(())
    }
    pub fn permits_control(&self, manager: bool, roles: &[u64]) -> bool {
        manager
            || !(self.player_locked || self.djs_only)
            || roles.iter().any(|r| self.dj_roles.contains(r))
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Privacy {
    pub enabled: bool,
    pub visible: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlaybackIntent {
    pub guild: u64,
    pub channel: u64,
    pub text_channel: u64,
    pub station: String,
    pub track: String,
    pub active: bool,
    pub sleep_until: Option<i64>,
}

/// How long a server's data is kept after Music leaves it, as the privacy
/// policy states.
pub const RETENTION_SECONDS: i64 = 30 * 86_400;

/// Every table that holds data about one server or its members, keyed by its
/// `guild` column. Deleting a server deletes its rows in all of them.
const GUILD_TABLES: [&str; 8] = [
    "settings",
    "ratings",
    "privacy",
    "track_listening",
    "playback",
    "station_usage",
    "command_server_last",
    "command_journey",
];

/// Every table that holds data about one person, keyed by its `user` column.
const MEMBER_TABLES: [&str; 2] = ["ratings", "privacy"];

pub struct Store {
    db: Connection,
}
impl Store {
    /// Starts the retention clock for a server found missing after a
    /// reconnect. An existing mark keeps its earlier time.
    pub fn mark_departed(&self, guild: u64, now: i64) -> Result<(), Error> {
        self.write_departure(guild, now, "DO NOTHING")
    }

    /// Starts the retention clock when Discord reports the leave itself. That
    /// event is authoritative, so it replaces any earlier mark.
    pub fn mark_left_now(&self, guild: u64, now: i64) -> Result<(), Error> {
        self.write_departure(guild, now, "DO UPDATE SET left_at=excluded.left_at")
    }

    fn write_departure(&self, guild: u64, now: i64, conflict: &str) -> Result<(), Error> {
        if guild == 0 {
            return Err("Invalid server.".into());
        }
        self.db.execute(
            &format!(
                "INSERT INTO departures(guild,left_at) VALUES(?1,?2) ON CONFLICT(guild) {conflict}"
            ),
            params![guild.to_string(), now],
        )?;
        self.record_leave(guild)
    }

    /// Music is in this server again, so its data stays.
    pub fn cancel_departure(&self, guild: u64) -> Result<bool, Error> {
        Ok(self
            .db
            .execute("DELETE FROM departures WHERE guild=?1", [guild.to_string()])?
            != 0)
    }

    /// When Music left this server, while its data waits for deletion.
    pub fn departure(&self, guild: u64) -> Result<Option<i64>, Error> {
        Ok(self
            .db
            .query_row(
                "SELECT left_at FROM departures WHERE guild=?1",
                [guild.to_string()],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Every server with data in any table.
    pub fn stored_guilds(&self) -> Result<BTreeSet<u64>, Error> {
        let query = GUILD_TABLES
            .iter()
            .map(|table| format!("SELECT guild FROM {table}"))
            .collect::<Vec<_>>()
            .join(" UNION ");
        let mut statement = self.db.prepare(&query)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows.iter().map(|guild| Ok(guild.parse()?)).collect()
    }

    /// Deletes everything stored for servers Music left at least
    /// `RETENTION_SECONDS` before `now`: server settings, members' ratings and
    /// listening time, track totals, playback state, the station counter and which
    /// commands it used.
    /// A due server that `still_member` reports keeps its data and its mark
    /// for a later pass. Returns the deleted servers.
    pub fn purge_departed(
        &mut self,
        now: i64,
        still_member: impl Fn(u64) -> bool,
    ) -> Result<Vec<u64>, Error> {
        let tx = self.db.transaction()?;
        let due = {
            let mut statement = tx.prepare("SELECT guild FROM departures WHERE left_at<=?1")?;
            statement
                .query_map([now.saturating_sub(RETENTION_SECONDS)], |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut purged = Vec::new();
        for guild in due {
            let id: u64 = guild.parse()?;
            // Skipped, mark kept: a stale cache entry must not cancel a real
            // leave, and a later leave event resets a wrong mark.
            if still_member(id) {
                continue;
            }
            for table in GUILD_TABLES.iter().chain(&["departures"]) {
                tx.execute(&format!("DELETE FROM {table} WHERE guild=?1"), [&guild])?;
            }
            purged.push(id);
        }
        tx.commit()?;
        Ok(purged)
    }

    /// Copies committed changes into the database file and empties the
    /// write-ahead log, so deleted rows do not linger there.
    pub fn checkpoint(&self) -> Result<(), Error> {
        self.db
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }

    pub fn export_legacy(&self) -> Result<serde_json::Value, Error> {
        let mut value = serde_json::to_value(self.export_skip()?)?;
        for policy in value
            .as_object_mut()
            .ok_or("Invalid settings export.")?
            .values_mut()
        {
            let roles = policy["moderator_roles"]
                .as_array_mut()
                .ok_or("Invalid role export.")?;
            for role in roles {
                let id = role.as_str().ok_or("Invalid role ID.")?.parse::<u64>()?;
                *role = serde_json::json!(id);
            }
        }
        Ok(value)
    }
    pub fn export_skip(&self) -> Result<BTreeMap<u64, SkipSettings>, Error> {
        self.servers()?
            .into_iter()
            .map(|g| Ok((g, self.settings(g)?.skip)))
            .collect()
    }
    pub fn open(path: &Path, legacy: &Path) -> Result<Self, Error> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let mut db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(3))?;
        // secure_delete overwrites deleted rows instead of leaving them in free pages.
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON; PRAGMA secure_delete=ON;
          CREATE TABLE IF NOT EXISTS metadata(key TEXT PRIMARY KEY,value TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS departures(guild TEXT PRIMARY KEY,left_at INTEGER NOT NULL);
          CREATE TABLE IF NOT EXISTS settings(guild TEXT PRIMARY KEY, revision INTEGER NOT NULL, body TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS ratings(guild TEXT,user TEXT,track TEXT,value INTEGER NOT NULL CHECK(value IN (-1,1)),PRIMARY KEY(guild,user,track));
          CREATE TABLE IF NOT EXISTS privacy(guild TEXT,user TEXT,enabled INTEGER NOT NULL,visible INTEGER NOT NULL,seconds INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(guild,user));
          CREATE TABLE IF NOT EXISTS track_listening(guild TEXT,track TEXT,seconds INTEGER NOT NULL,PRIMARY KEY(guild,track));
          CREATE TABLE IF NOT EXISTS playback(guild TEXT PRIMARY KEY,body TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS station_usage(guild TEXT PRIMARY KEY,
            day INTEGER NOT NULL, changes INTEGER NOT NULL CHECK(changes BETWEEN 0 AND 6));")?;
        db.execute_batch(tracker::TABLES)?;
        let imported: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM metadata WHERE key='legacy_imported')",
            [],
            |r| r.get(0),
        )?;
        if !imported {
            let policies: BTreeMap<u64, SkipSettings> = match std::fs::read(legacy) {
                Ok(bytes) => serde_json::from_slice(&bytes)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
                Err(e) => return Err(e.into()),
            };
            let tx = db.transaction()?;
            for (guild, skip) in policies {
                let s = ServerSettings {
                    skip,
                    ..Default::default()
                };
                s.validate(guild)?;
                tx.execute(
                    "INSERT OR IGNORE INTO settings VALUES(?1,0,?2)",
                    params![guild.to_string(), serde_json::to_string(&s)?],
                )?;
            }
            tx.execute("INSERT INTO metadata VALUES('legacy_imported','1')", [])?;
            tx.commit()?;
        }
        let integrity: String = db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if integrity != "ok" {
            return Err("Music database integrity check failed.".into());
        }
        Ok(Self { db })
    }
    pub fn settings(&self, guild: u64) -> Result<ServerSettings, Error> {
        let body: Option<String> = self
            .db
            .query_row(
                "SELECT body FROM settings WHERE guild=?1",
                [guild.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        let s: ServerSettings = body
            .map(|b| serde_json::from_str(&b))
            .transpose()?
            .unwrap_or_default();
        s.validate(guild)?;
        Ok(s)
    }

    pub fn last_playback_station(&self, guild: u64) -> Result<Option<String>, Error> {
        Ok(self
            .db
            .query_row(
                "SELECT json_extract(body,'$.station') FROM playback WHERE guild=?1",
                [guild.to_string()],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn station_changes(
        &self,
        guild: u64,
        station: &str,
        day: i64,
        limited: bool,
    ) -> Result<i64, Error> {
        let prior_station = self.last_playback_station(guild)?;
        let mut changes: i64 = self
            .db
            .query_row(
                "SELECT changes FROM station_usage WHERE guild=?1 AND day=?2",
                params![guild.to_string(), day],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0);
        if limited && prior_station.is_some_and(|previous| previous != station) {
            if changes >= 6 {
                return Err("This server has used its six free station changes today. The limit resets at midnight UTC.".into());
            }
            changes += 1;
        }
        Ok(changes)
    }

    pub fn start_playback(
        &self,
        intent: &PlaybackIntent,
        usage: Option<(i64, i64)>,
    ) -> Result<(), Error> {
        let tx = self.db.unchecked_transaction()?;
        if let Some((day, changes)) = usage {
            tx.execute(
                "INSERT INTO station_usage (guild,day,changes) VALUES(?1,?2,?3)
                 ON CONFLICT(guild) DO UPDATE SET day=excluded.day,changes=excluded.changes",
                params![intent.guild.to_string(), day, changes],
            )?;
        }
        Self::write_intent(&tx, intent)?;
        tx.commit()?;
        Ok(())
    }
    pub fn save(
        &mut self,
        guild: u64,
        mut settings: ServerSettings,
    ) -> Result<ServerSettings, Error> {
        settings.validate(guild)?;
        let tx = self.db.transaction()?;
        let actual: u64 = tx
            .query_row(
                "SELECT revision FROM settings WHERE guild=?1",
                [guild.to_string()],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0) as u64;
        if actual != settings.revision {
            return Err("Settings changed. Reload before saving.".into());
        }
        settings.revision += 1;
        tx.execute("INSERT INTO settings VALUES(?1,?2,?3) ON CONFLICT(guild) DO UPDATE SET revision=excluded.revision,body=excluded.body",params![guild.to_string(),settings.revision as i64,serde_json::to_string(&settings)?])?;
        tx.commit()?;
        Ok(settings)
    }
    pub fn rate(&self, g: u64, u: u64, track: &str, value: i8) -> Result<(), Error> {
        if g == 0 || u == 0 || track.is_empty() || !(-1..=1).contains(&value) {
            return Err("Invalid rating.".into());
        }
        if value == 0 {
            self.db.execute(
                "DELETE FROM ratings WHERE guild=?1 AND user=?2 AND track=?3",
                params![g.to_string(), u.to_string(), track],
            )?;
        } else {
            self.db.execute("INSERT INTO ratings VALUES(?1,?2,?3,?4) ON CONFLICT(guild,user,track) DO UPDATE SET value=excluded.value",params![g.to_string(),u.to_string(),track,value])?;
        }
        Ok(())
    }
    pub fn ratings(
        &self,
        g: u64,
        users: &BTreeSet<u64>,
    ) -> Result<BTreeMap<u64, BTreeMap<String, i8>>, Error> {
        let mut statement = self
            .db
            .prepare("SELECT user,track,value FROM ratings WHERE guild=?1")?;
        let mut result = BTreeMap::new();
        for row in statement.query_map([g.to_string()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i8>(2)?,
            ))
        })? {
            let (u, t, v) = row?;
            let u = u.parse()?;
            if users.contains(&u) {
                result.entry(u).or_insert_with(BTreeMap::new).insert(t, v);
            }
        }
        Ok(result)
    }
    pub fn toggle_like(&self, g: u64, u: u64, track: &str) -> Result<bool, Error> {
        let liked: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM ratings WHERE guild=?1 AND user=?2 AND track=?3 AND value=1)",
            params![g.to_string(), u.to_string(), track],
            |row| row.get(0),
        )?;
        self.rate(g, u, track, if liked { 0 } else { 1 })?;
        Ok(!liked)
    }
    pub fn privacy(&self, g: u64, u: u64) -> Result<(Privacy, u64), Error> {
        Ok(self
            .db
            .query_row(
                "SELECT enabled,visible,seconds FROM privacy WHERE guild=?1 AND user=?2",
                params![g.to_string(), u.to_string()],
                |r| {
                    Ok((
                        Privacy {
                            enabled: r.get(0)?,
                            visible: r.get(1)?,
                        },
                        r.get::<_, i64>(2)? as u64,
                    ))
                },
            )
            .optional()?
            .unwrap_or_default())
    }
    /// Erasing deletes the whole row, so nothing about the person stays; a
    /// missing row means tracking is off.
    pub fn set_privacy(&self, g: u64, u: u64, p: Privacy, erase: bool) -> Result<(), Error> {
        if erase {
            self.db.execute(
                "DELETE FROM privacy WHERE guild=?1 AND user=?2",
                params![g.to_string(), u.to_string()],
            )?;
            return Ok(());
        }
        self.db.execute("INSERT INTO privacy(guild,user,enabled,visible) VALUES(?1,?2,?3,?4) ON CONFLICT(guild,user) DO UPDATE SET enabled=excluded.enabled,visible=excluded.visible",params![g.to_string(),u.to_string(),p.enabled,p.visible])?;
        Ok(())
    }

    /// Deletes everything stored about this person in every server, including
    /// servers they left. Track totals stay: they do not say who listened.
    pub fn delete_member_data(&mut self, user: u64) -> Result<(), Error> {
        let tx = self.db.transaction()?;
        for table in MEMBER_TABLES {
            tx.execute(
                &format!("DELETE FROM {table} WHERE user=?1"),
                [user.to_string()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn record_listening(
        &mut self,
        guild: u64,
        track: &str,
        listeners: &BTreeSet<u64>,
        seconds: u64,
    ) -> Result<(), Error> {
        if listeners.is_empty() || seconds == 0 {
            return Ok(());
        }
        let guild = guild.to_string();
        let seconds = seconds.min(60) as i64;
        let tx = self.db.transaction()?;
        let mut total = 0;
        {
            let mut add_personal = tx.prepare_cached(
                "UPDATE privacy SET seconds=seconds+?3 WHERE guild=?1 AND user=?2 AND enabled=1",
            )?;
            for user in listeners {
                total += add_personal.execute(params![guild, user.to_string(), seconds])? as i64
                    * seconds;
            }
        }
        if total > 0 {
            tx.execute(
                "INSERT INTO track_listening(guild,track,seconds) VALUES(?1,?2,?3)
                 ON CONFLICT(guild,track) DO UPDATE SET seconds=seconds+excluded.seconds",
                params![guild, track, total],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    pub fn top_track(&self, guild: u64) -> Result<Option<(String, i64, i64)>, Error> {
        Ok(self
            .db
            .query_row(
                "SELECT track,seconds,SUM(seconds) OVER () FROM track_listening
             WHERE guild=?1 ORDER BY seconds DESC,track LIMIT 1",
                [guild.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?)
    }
    pub fn leaderboard(&self, g: u64) -> Result<Vec<(String, u64)>, Error> {
        let mut s=self.db.prepare("SELECT user,seconds FROM privacy WHERE guild=?1 AND enabled=1 AND visible=1 ORDER BY seconds DESC,user LIMIT 20")?;
        Ok(s.query_map([g.to_string()], |r| {
            Ok((r.get(0)?, r.get::<_, i64>(1)? as u64))
        })?
        .collect::<Result<_, _>>()?)
    }
    pub fn clear_ratings(&self, g: u64, u: u64) -> Result<(), Error> {
        self.db.execute(
            "DELETE FROM ratings WHERE guild=?1 AND user=?2",
            params![g.to_string(), u.to_string()],
        )?;
        Ok(())
    }
    pub fn intent(&self, intent: &PlaybackIntent) -> Result<(), Error> {
        Self::write_intent(&self.db, intent)
    }

    fn write_intent(db: &Connection, intent: &PlaybackIntent) -> Result<(), Error> {
        db.execute("INSERT INTO playback VALUES(?1,?2) ON CONFLICT(guild) DO UPDATE SET body=excluded.body",params![intent.guild.to_string(),serde_json::to_string(intent)?])?;
        Ok(())
    }
    pub fn update_active_timer(&self, guild: u64, deadline: Option<i64>) -> Result<bool, Error> {
        Ok(self.db.execute(
            "UPDATE playback SET body=json_set(body, '$.sleep_until', ?2)
             WHERE guild=?1 AND json_extract(body, '$.active')=1",
            params![guild.to_string(), deadline],
        )? != 0)
    }
    pub fn playback(&self, guild: u64) -> Result<Option<PlaybackIntent>, Error> {
        let body: Option<String> = self
            .db
            .query_row(
                "SELECT body FROM playback WHERE guild=?1",
                [guild.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(body.map(|b| serde_json::from_str(&b)).transpose()?)
    }
    pub fn intents(&self) -> Result<Vec<PlaybackIntent>, Error> {
        let mut s = self.db.prepare("SELECT body FROM playback")?;
        let rows = s
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows.iter().map(|s| Ok(serde_json::from_str(s)?)).collect()
    }
    pub fn servers(&self) -> Result<Vec<u64>, Error> {
        let mut s = self.db.prepare("SELECT guild FROM settings")?;
        let rows = s
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows.iter().map(|s| Ok(s.parse()?)).collect()
    }
}

pub fn candidates(
    tracks: &[String],
    ratings: &BTreeMap<u64, BTreeMap<String, i8>>,
    current: Option<&str>,
    personal: bool,
    turn: usize,
) -> Vec<(String, f64)> {
    let eligible: Vec<_> = tracks
        .iter()
        .filter(|t| !ratings.values().any(|r| r.get(*t) == Some(&-1)))
        .collect();
    let mut weights = BTreeMap::<String, f64>::new();
    for user in ratings.values() {
        let liked: Vec<_> = eligible
            .iter()
            .filter(|t| user.get(t.as_str()) == Some(&1))
            .collect();
        for t in &liked {
            *weights.entry((**t).clone()).or_default() += 1.0 / liked.len() as f64;
        }
    }
    let favorites = personal && turn % 5 != 4 && !weights.is_empty();
    let discovery =
        personal && turn % 5 == 4 && eligible.iter().any(|t| !weights.contains_key(t.as_str()));
    let pool: Vec<_> = eligible
        .into_iter()
        .filter(|t| {
            (!favorites || weights.contains_key(t.as_str()))
                && (!discovery || !weights.contains_key(t.as_str()))
        })
        .collect();
    let alternatives = pool.iter().any(|t| Some(t.as_str()) != current);
    pool.into_iter()
        .filter(|t| !alternatives || Some(t.as_str()) != current)
        .map(|t| {
            (
                t.clone(),
                if favorites {
                    weights.get(t.as_str()).copied().unwrap_or(0.0)
                } else {
                    1.0 + weights.get(t.as_str()).copied().unwrap_or(0.0)
                },
            )
        })
        .collect()
}

/// Holds back the last recordings that played, `recent` being newest first, until
/// about 70% of the pool has had its turn. At least one recording always stays.
pub fn without_recent(pool: Vec<(String, f64)>, recent: &[String]) -> Vec<(String, f64)> {
    let limit = pool.len().saturating_sub(1).min(pool.len() * 7 / 10);
    let mut held = BTreeSet::new();
    for id in recent {
        if held.len() == limit {
            break;
        }
        if pool.iter().any(|(track, _)| track == id) {
            held.insert(id.as_str());
        }
    }
    if pool.iter().all(|(id, _)| held.contains(id.as_str())) {
        return pool;
    }
    pool.into_iter()
        .filter(|(id, _)| !held.contains(id.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn voice_chat_controls_use_voice_rules_without_bypassing_channel_limits() {
        let mut settings = ServerSettings::default();
        settings.text_rules.allow = true;
        settings.text_rules.channels.insert(10);
        assert!(settings.permits_message_channel(10, false));
        assert!(!settings.permits_message_channel(20, false));
        assert!(settings.permits_message_channel(20, true));
        settings.voice_rules.channels.insert(20);
        assert!(!settings.permits_message_channel(20, true));
        settings.voice_rules.allow = true;
        assert!(settings.permits_message_channel(20, true));
        assert!(!settings.permits_message_channel(30, true));
        settings.voice_channel = Some(30);
        assert!(!settings.permits_message_channel(20, true));
        assert!(settings.permits_message_channel(10, false));
    }

    fn with_resources() -> ServerSettings {
        ServerSettings {
            skip: SkipSettings {
                moderator_roles: BTreeSet::from([7]),
                ..Default::default()
            },
            voice_rules: ChannelRule {
                channels: BTreeSet::from([20, 21]),
                ..Default::default()
            },
            text_rules: ChannelRule {
                channels: BTreeSet::from([30]),
                ..Default::default()
            },
            dj_roles: BTreeSet::from([7, 8]),
            voice_channel: Some(20),
            announcement_channel: Some(30),
            radio_mode: RadioMode::AutoJoin,
            default_station: "gone".into(),
            ..ServerSettings::default()
        }
    }

    #[test]
    fn missing_resources_are_dropped_and_auto_join_falls_back() {
        let (next, auto_join_off) = with_resources().without_missing_resources(
            &BTreeSet::from([8]),
            &BTreeSet::from([21]),
            &BTreeSet::from([30]),
            &BTreeSet::from(["lofi".to_string()]),
        );
        assert_eq!(next.dj_roles, BTreeSet::from([8]));
        assert!(next.skip.moderator_roles.is_empty());
        assert_eq!(next.voice_rules.channels, BTreeSet::from([21]));
        assert_eq!(next.voice_channel, None);
        assert_eq!(next.announcement_channel, Some(30));
        assert_eq!(next.radio_mode, RadioMode::Session);
        assert_eq!(next.default_station, "lofi");
        assert!(auto_join_off);
    }

    #[test]
    fn existing_resources_are_kept() {
        let settings = with_resources();
        let (next, auto_join_off) = settings.without_missing_resources(
            &BTreeSet::from([7, 8]),
            &BTreeSet::from([20, 21]),
            &BTreeSet::from([30]),
            &BTreeSet::from(["gone".to_string()]),
        );
        assert_eq!(next, settings);
        assert!(!auto_join_off);
    }

    fn store() -> Store {
        Store::open(Path::new(":memory:"), Path::new("missing-legacy-test.json")).unwrap()
    }
    #[test]
    fn revisions_ratings_privacy() {
        let mut s = store();
        let original = s.settings(1).unwrap();
        let mut next = original.clone();
        next.volume = 42;
        assert_eq!(s.save(1, next).unwrap().revision, 1);
        assert!(s.save(1, original).is_err());
        s.rate(1, 2, "a", 1).unwrap();
        s.rate(1, 2, "a", -1).unwrap();
        assert_eq!(s.ratings(1, &BTreeSet::from([2])).unwrap()[&2]["a"], -1);
        assert!(s.ratings(9, &BTreeSet::from([2])).unwrap().is_empty());
        s.record_listening(1, "a", &BTreeSet::from([2]), 30)
            .unwrap();
        assert_eq!(s.privacy(1, 2).unwrap().1, 0);
        assert!(s.top_track(1).unwrap().is_none());
        s.set_privacy(
            1,
            2,
            Privacy {
                enabled: true,
                visible: false,
            },
            false,
        )
        .unwrap();
        s.record_listening(1, "a", &BTreeSet::from([2, 3]), 30)
            .unwrap();
        s.record_listening(1, "b", &BTreeSet::from([2]), 10)
            .unwrap();
        assert_eq!(s.top_track(1).unwrap(), Some(("a".into(), 30, 40)));
        assert!(s.top_track(9).unwrap().is_none());
        assert!(s.leaderboard(1).unwrap().is_empty());
        s.set_privacy(
            1,
            2,
            Privacy {
                enabled: true,
                visible: true,
            },
            false,
        )
        .unwrap();
        assert_eq!(s.leaderboard(1).unwrap()[0].1, 40);
        s.set_privacy(1, 2, Privacy::default(), true).unwrap();
        assert_eq!(s.privacy(1, 2).unwrap().1, 0);
        assert_eq!(s.ratings(1, &BTreeSet::from([2])).unwrap()[&2]["a"], -1);
    }
    #[test]
    fn selection_and_rules() {
        let ids = vec!["a".into(), "b".into(), "c".into()];
        let r = BTreeMap::from([
            (1, BTreeMap::from([("a".into(), 1), ("b".into(), 1)])),
            (2, BTreeMap::from([("c".into(), -1)])),
        ]);
        assert_eq!(
            candidates(&ids, &r, Some("a"), true, 0),
            vec![("b".into(), 0.5)]
        );
        assert!(
            candidates(&ids, &r, None, false, 0)
                .iter()
                .all(|(id, _)| id != "c")
        );
        let mut s = ServerSettings {
            radio_mode: RadioMode::AutoJoin,
            ..Default::default()
        };
        assert!(s.validate(1).is_err());
        s.voice_channel = Some(2);
        assert!(s.validate(1).is_ok());
        s.player_locked = true;
        assert!(!s.permits_control(false, &[]));
        assert!(s.permits_control(true, &[]));
    }

    #[test]
    fn each_refused_setting_names_its_own_problem() {
        let refusal = |edit: fn(&mut ServerSettings)| {
            let mut settings = ServerSettings::default();
            edit(&mut settings);
            settings.validate(1).unwrap_err()
        };
        assert_eq!(refusal(|s| s.volume = 101), "Invalid server settings.");
        assert_eq!(
            refusal(|s| s.dj_roles = (2..53).collect()),
            "Choose at most 50 DJ roles."
        );
        assert_eq!(
            refusal(|s| s.skip.moderator_roles = (2..53).collect()),
            "Choose at most 50 moderator roles."
        );
        assert_eq!(
            refusal(|s| s.voice_rules.channels = (2..103).collect()),
            "Choose at most 100 channels in each list."
        );
        assert_eq!(
            refusal(|s| s.text_rules.channels = (2..103).collect()),
            "Choose at most 100 channels in each list."
        );
        assert_eq!(
            refusal(|s| s.radio_mode = RadioMode::AutoJoin),
            "Choose a voice channel for Auto-join."
        );
        assert_eq!(
            refusal(|s| {
                s.voice_channel = Some(4);
                s.voice_rules.channels.insert(4);
            }),
            "The selected voice channel is blocked by your rules."
        );
        assert_eq!(
            refusal(|s| {
                s.announcement_channel = Some(5);
                s.text_rules.channels.insert(5);
            }),
            "The announcement channel is blocked by your rules."
        );
        let mut limits = ServerSettings::default();
        limits.dj_roles = (2..52).collect();
        limits.text_rules.channels = (2..102).collect();
        assert_eq!(limits.validate(1), Ok(()));
    }
}

pub mod id_set {
    use super::*;
    pub fn serialize<S: serde::Serializer>(ids: &BTreeSet<u64>, s: S) -> Result<S::Ok, S::Error> {
        ids.iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .serialize(s)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<BTreeSet<u64>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Id {
            Text(String),
            Number(u64),
        }
        Vec::<Id>::deserialize(d)?
            .into_iter()
            .map(|id| match id {
                Id::Text(v) => v.parse().map_err(serde::de::Error::custom),
                Id::Number(n) => Ok(n),
            })
            .collect()
    }
}
pub mod optional_id {
    use super::*;
    pub fn serialize<S: serde::Serializer>(id: &Option<u64>, s: S) -> Result<S::Ok, S::Error> {
        id.map(|i| i.to_string()).serialize(s)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Id {
            Text(String),
            Number(u64),
        }
        Option::<Id>::deserialize(d)?
            .map(|id| match id {
                Id::Text(v) => v.parse().map_err(serde::de::Error::custom),
                Id::Number(n) => Ok(n),
            })
            .transpose()
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::*;
    #[test]
    fn station_quota_is_shared_by_server_and_survives_restart_and_paid_changes() {
        let root = std::env::temp_dir().join(format!("music-quota-{}", rand::random::<u64>()));
        let path = root.join("settings.sqlite3");
        let legacy = root.join("skip-settings.json");
        let record = |store: &Store, station: &str, day, changes| {
            store
                .start_playback(
                    &PlaybackIntent {
                        guild: 11,
                        channel: 1,
                        text_channel: 2,
                        station: station.into(),
                        track: "fixture".into(),
                        active: true,
                        sleep_until: None,
                    },
                    Some((day, changes)),
                )
                .unwrap();
        };
        {
            let store = Store::open(&path, &legacy).unwrap();
            assert_eq!(store.station_changes(11, "lofi", 4, true).unwrap(), 0);
            record(&store, "lofi", 4, 0);
            for i in 1..=6 {
                let station = if i % 2 == 1 { "night" } else { "lofi" };
                let used = store.station_changes(11, station, 4, true).unwrap();
                assert_eq!(used, i);
                record(&store, station, 4, used);
            }
        }
        let store = Store::open(&path, &legacy).unwrap();
        assert!(store.station_changes(11, "night", 4, true).is_err());
        assert_eq!(store.station_changes(11, "lofi", 4, true).unwrap(), 6);
        let paid = store.station_changes(11, "night", 4, false).unwrap();
        assert_eq!(paid, 6);
        record(&store, "night", 4, paid);
        assert!(store.station_changes(11, "lofi", 4, true).is_err());
        assert_eq!(store.station_changes(12, "night", 4, true).unwrap(), 0);
        assert_eq!(store.station_changes(11, "lofi", 5, true).unwrap(), 1);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn shared_controls_are_separate_from_free_skip_policy_and_statistics() {
        let saved = ServerSettings::default();
        let mut edit = saved.clone();
        edit.statistics = true;
        edit.skip.mode = crate::skip::SkipMode::Majority;
        assert!(!edit.changes_shared_music_controls(&saved));
        edit.volume = 50;
        assert!(edit.changes_shared_music_controls(&saved));
        edit.volume = saved.volume;
        edit.announcements = false;
        assert!(edit.changes_shared_music_controls(&saved));
    }

    #[test]
    fn free_managers_may_only_remove_premium_restrictions() {
        let saved = ServerSettings {
            volume: 60,
            radio_mode: RadioMode::AutoJoin,
            voice_channel: Some(4),
            voice_rules: ChannelRule {
                allow: true,
                channels: [4, 6].into(),
            },
            text_rules: ChannelRule {
                allow: false,
                channels: [7].into(),
            },
            dj_roles: [2, 3].into(),
            djs_only: true,
            player_locked: true,
            announcement_channel: Some(5),
            ..ServerSettings::default()
        };
        let allowed = |edit: fn(&mut ServerSettings)| {
            let mut settings = saved.clone();
            edit(&mut settings);
            settings.only_removes_restrictions(&saved)
        };
        assert!(allowed(|_| {}));
        assert!(allowed(|s| s.tips = true));
        assert!(allowed(|s| {
            s.voice_channel = None;
            s.radio_mode = RadioMode::Session;
        }));
        assert!(allowed(|s| s.voice_rules = ChannelRule::default()));
        assert!(allowed(|s| s.text_rules = ChannelRule::default()));
        assert!(allowed(|s| s.djs_only = false));
        assert!(allowed(|s| s.player_locked = false));
        assert!(allowed(|s| {
            s.djs_only = false;
            s.player_locked = false;
            s.dj_roles.clear();
        }));

        assert!(!allowed(|s| s.voice_channel = Some(6)));
        assert!(!allowed(|s| s.voice_rules.allow = false));
        assert!(!allowed(|s| {
            s.voice_rules.channels.insert(8);
        }));
        // An allowlist without channels blocks every channel.
        assert!(!allowed(|s| s.voice_rules.channels.clear()));
        assert!(!allowed(|s| {
            s.dj_roles.remove(&2);
        }));
        assert!(!allowed(|s| s.dj_roles.clear()));
        assert!(!allowed(|s| {
            s.djs_only = false;
            s.dj_roles.clear();
        }));
        assert!(!allowed(|s| s.volume = 100));
        assert!(!allowed(|s| s.default_station = "rain".into()));
        assert!(!allowed(|s| s.announcements = false));
        assert!(!allowed(|s| s.announcement_channel = None));

        let mut locked = ServerSettings::default();
        locked.player_locked = true;
        assert!(!locked.only_removes_restrictions(&ServerSettings::default()));
    }

    #[test]
    fn imports_once_and_preserves_original_and_rejects_failed_writes() {
        let root = std::env::temp_dir().join(format!("music-import-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&root).unwrap();
        let legacy = root.join("skip-settings.json");
        let bytes=br#"{"1":{"access":"moderators","mode":"majority","majority_scope":"eligible","moderator_roles":[22]}}"#;
        std::fs::write(&legacy, bytes).unwrap();
        let path = root.join("music.sqlite3");
        let mut store = Store::open(&path, &legacy).unwrap();
        assert_eq!(
            store.settings(1).unwrap().skip.mode,
            crate::skip::SkipMode::Majority
        );
        let mut changed = store.settings(1).unwrap();
        changed.volume = 41;
        store.save(1, changed).unwrap();
        drop(store);
        let mut store = Store::open(&path, &legacy).unwrap();
        assert_eq!(store.settings(1).unwrap().volume, 41);
        assert_eq!(std::fs::read(&legacy).unwrap(), bytes);
        assert_eq!(
            store.export_legacy().unwrap()["1"]["moderator_roles"][0],
            22
        );
        store.db.execute_batch("PRAGMA query_only=ON").unwrap();
        let mut changed = store.settings(1).unwrap();
        changed.volume = 90;
        assert!(store.save(1, changed).is_err());
        assert_eq!(store.settings(1).unwrap().volume, 41);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn ids_remain_exact_and_bad_resources_are_rejected() {
        let id = 1524199248248176751;
        let s = ServerSettings {
            voice_channel: Some(id),
            dj_roles: BTreeSet::from([id]),
            ..Default::default()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["voice_channel"], id.to_string());
        assert_eq!(json["dj_roles"][0], id.to_string());
        assert_eq!(serde_json::from_value::<ServerSettings>(json).unwrap(), s);
        assert!(
            s.validate_resources(
                1,
                &BTreeSet::new(),
                &BTreeSet::from([id]),
                &BTreeSet::new(),
                &BTreeSet::from(["lofi".into()])
            )
            .is_err()
        );
    }
    #[test]
    fn listeners_have_equal_weight_and_discovery_avoids_rated_favorites() {
        let ids = vec!["a".into(), "b".into(), "c".into(), "d".into()];
        let ratings = BTreeMap::from([
            (1, BTreeMap::from([("a".into(), 1), ("b".into(), 1)])),
            (2, BTreeMap::from([("c".into(), 1)])),
        ]);
        let weights: BTreeMap<_, _> = candidates(&ids, &ratings, None, true, 0)
            .into_iter()
            .collect();
        assert_eq!(weights["a"] + weights["b"], weights["c"]);
        assert_eq!(
            candidates(&ids, &ratings, None, true, 4),
            vec![("d".into(), 1.0)]
        );
        let all_disliked = BTreeMap::from([(1, ids.iter().map(|id| (id.clone(), -1)).collect())]);
        assert!(candidates(&ids, &all_disliked, None, true, 0).is_empty());
        assert_eq!(
            candidates(&["a".into()], &ratings, Some("a"), true, 0),
            vec![("a".into(), 1.0)]
        );
    }
    #[test]
    fn recent_recordings_wait_until_most_of_the_pool_has_played() {
        let ids: Vec<String> = (0..25).map(|n| format!("t{n}")).collect();
        // t0 is playing, t1 played before it, and so on.
        let left = |count: usize| {
            let pool = candidates(&ids[..count], &BTreeMap::new(), None, false, 0);
            without_recent(pool, &ids)
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
        };
        assert_eq!(left(25), ids[17..]);
        assert_eq!(left(6), ids[4..6]);
        assert_eq!(left(2), ids[1..2]);
        assert_eq!(left(1), ids[..1]);
        assert!(left(0).is_empty());

        // Only recordings in the pool count, each one once, and weights are kept.
        let ratings = BTreeMap::from([(
            1,
            ["t3", "t8", "t20"]
                .map(|id| (id.to_owned(), 1))
                .into_iter()
                .collect(),
        )]);
        let favorites = candidates(&ids, &ratings, Some("t0"), true, 0);
        let recent = ["t0", "t8", "t1", "t8", "t3", "t20"].map(String::from);
        assert_eq!(
            without_recent(favorites, &recent),
            vec![("t20".into(), 1.0 / 3.0)]
        );
    }
    #[test]
    fn ratings_and_counts_are_scoped_and_deletion_is_separate() {
        let mut s =
            Store::open(Path::new(":memory:"), Path::new("nonexistent-import.json")).unwrap();
        s.rate(1, 2, "a", 1).unwrap();
        s.set_privacy(
            1,
            2,
            Privacy {
                enabled: true,
                visible: true,
            },
            false,
        )
        .unwrap();
        s.record_listening(1, "a", &BTreeSet::from([2]), 20)
            .unwrap();
        s.set_privacy(1, 2, Privacy::default(), false).unwrap();
        s.record_listening(1, "a", &BTreeSet::from([2]), 20)
            .unwrap();
        assert_eq!(s.privacy(1, 2).unwrap().1, 20);
        assert_eq!(s.privacy(9, 2).unwrap().1, 0);
        s.clear_ratings(1, 2).unwrap();
        assert_eq!(s.privacy(1, 2).unwrap().1, 20);
        s.set_privacy(1, 2, Privacy::default(), true).unwrap();
        assert_eq!(s.privacy(1, 2).unwrap().1, 0);
    }

    /// Rows about `user` in every table that has a `user` column.
    fn rows_about(store: &Store, user: u64) -> i64 {
        MEMBER_TABLES
            .iter()
            .map(|table| {
                store
                    .db
                    .query_row(
                        &format!("SELECT COUNT(*) FROM {table} WHERE user=?1"),
                        [user.to_string()],
                        |row| row.get::<_, i64>(0),
                    )
                    .unwrap()
            })
            .sum()
    }

    #[test]
    fn erased_time_leaves_no_row_and_tracking_stays_off() {
        let mut s =
            Store::open(Path::new(":memory:"), Path::new("nonexistent-import.json")).unwrap();
        fill(&mut s, 11);
        s.clear_ratings(11, 2).unwrap();
        assert_eq!(rows_about(&s, 2), 1);
        s.set_privacy(11, 2, Privacy::default(), true).unwrap();
        assert_eq!(rows_about(&s, 2), 0);
        s.record_listening(11, "a", &BTreeSet::from([2]), 30)
            .unwrap();
        assert_eq!(rows_about(&s, 2), 0);
        let (privacy, seconds) = s.privacy(11, 2).unwrap();
        assert!(!privacy.enabled && !privacy.visible);
        assert_eq!(seconds, 0);
    }

    #[test]
    fn a_person_is_deleted_in_every_server_and_others_are_kept() {
        let mut s =
            Store::open(Path::new(":memory:"), Path::new("nonexistent-import.json")).unwrap();
        fill(&mut s, 11);
        fill(&mut s, 12);
        s.rate(11, 3, "a", -1).unwrap();
        s.set_privacy(
            11,
            3,
            Privacy {
                enabled: true,
                visible: false,
            },
            false,
        )
        .unwrap();
        s.delete_member_data(2).unwrap();
        assert_eq!(rows_about(&s, 2), 0);
        assert_eq!(rows_about(&s, 3), 2);
        assert_eq!(s.top_track(11).unwrap(), Some(("a".into(), 30, 30)));
        assert_eq!(s.settings(12).unwrap().volume, 50);
    }

    #[test]
    fn personal_deletion_covers_every_table_with_a_user_column() {
        let store =
            Store::open(Path::new(":memory:"), Path::new("nonexistent-import.json")).unwrap();
        let expected: BTreeSet<String> = MEMBER_TABLES.iter().map(|t| t.to_string()).collect();
        assert_eq!(tables_with(&store, "user"), expected);
    }

    /// Writes a row for `guild` in every per-server table.
    fn fill(store: &mut Store, guild: u64) {
        let mut settings = store.settings(guild).unwrap();
        settings.volume = 50;
        store.save(guild, settings).unwrap();
        store.rate(guild, 2, "a", 1).unwrap();
        let shown = Privacy {
            enabled: true,
            visible: true,
        };
        store.set_privacy(guild, 2, shown, false).unwrap();
        store
            .record_listening(guild, "a", &BTreeSet::from([2]), 30)
            .unwrap();
        let intent = PlaybackIntent {
            guild,
            channel: 1,
            text_channel: 2,
            station: "lofi".into(),
            track: "a".into(),
            active: true,
            sleep_until: None,
        };
        store.start_playback(&intent, Some((4, 1))).unwrap();
        let run = Run {
            kind: "slash",
            command: "play",
            outcome: "ok",
            reason: "",
        };
        store.record_run(Some(guild), &run, LEFT).unwrap();
    }

    /// Tables with this column, read from the schema itself.
    fn tables_with(store: &Store, column: &str) -> BTreeSet<String> {
        let mut statement = store
            .db
            .prepare(
                "SELECT m.name FROM sqlite_master AS m, pragma_table_info(m.name) AS c
                 WHERE m.type='table' AND c.name=?1",
            )
            .unwrap();
        statement
            .query_map([column], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// Rows about `guild` in every table that has a `guild` column.
    fn rows_for(store: &Store, guild: u64) -> i64 {
        tables_with(store, "guild")
            .iter()
            .map(|table| {
                store
                    .db
                    .query_row(
                        &format!("SELECT COUNT(*) FROM {table} WHERE guild=?1"),
                        [guild.to_string()],
                        |row| row.get::<_, i64>(0),
                    )
                    .unwrap()
            })
            .sum()
    }

    const LEFT: i64 = 1_790_000_000;

    #[test]
    fn deletion_covers_every_table_with_a_server_column() {
        let store =
            Store::open(Path::new(":memory:"), Path::new("nonexistent-import.json")).unwrap();
        let mut expected: BTreeSet<String> = GUILD_TABLES.iter().map(|t| t.to_string()).collect();
        expected.insert("departures".into());
        assert_eq!(tables_with(&store, "guild"), expected);
    }

    #[test]
    fn a_departed_server_is_deleted_after_thirty_days_and_others_are_kept() {
        let mut s =
            Store::open(Path::new(":memory:"), Path::new("nonexistent-import.json")).unwrap();
        fill(&mut s, 11);
        fill(&mut s, 12);
        let kept = rows_for(&s, 12);
        assert_eq!(kept, 8);
        s.mark_departed(11, LEFT).unwrap();
        assert_eq!(rows_for(&s, 11), 9);
        assert!(
            s.purge_departed(LEFT + RETENTION_SECONDS - 1, |_| false)
                .unwrap()
                .is_empty()
        );
        assert_eq!(rows_for(&s, 11), 9);
        assert_eq!(
            s.purge_departed(LEFT + RETENTION_SECONDS, |_| false)
                .unwrap(),
            vec![11]
        );
        assert_eq!(rows_for(&s, 11), 0);
        assert_eq!(rows_for(&s, 12), kept);
        assert_eq!(s.stored_guilds().unwrap(), BTreeSet::from([12]));
        assert_eq!(s.settings(11).unwrap(), ServerSettings::default());
        assert_eq!(s.settings(12).unwrap().volume, 50);
        assert!(s.mark_departed(0, LEFT).is_err());
    }

    #[test]
    fn rejoining_cancels_deletion_and_a_new_leave_restarts_the_clock() {
        let mut s =
            Store::open(Path::new(":memory:"), Path::new("nonexistent-import.json")).unwrap();
        fill(&mut s, 11);
        s.mark_departed(11, LEFT).unwrap();
        s.mark_departed(11, LEFT + 5).unwrap();
        assert_eq!(s.departure(11).unwrap(), Some(LEFT));
        // A leave event from Discord replaces an earlier mark.
        s.mark_left_now(11, LEFT + 7).unwrap();
        assert_eq!(s.departure(11).unwrap(), Some(LEFT + 7));
        assert!(s.mark_left_now(0, LEFT).is_err());
        assert!(s.cancel_departure(11).unwrap());
        assert!(!s.cancel_departure(11).unwrap());
        assert!(
            s.purge_departed(LEFT + RETENTION_SECONDS, |_| false)
                .unwrap()
                .is_empty()
        );
        assert_eq!(rows_for(&s, 11), 8);
        let again = LEFT + 86_400;
        s.mark_departed(11, again).unwrap();
        assert!(
            s.purge_departed(LEFT + RETENTION_SECONDS, |_| false)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            s.purge_departed(again + RETENTION_SECONDS, |_| false)
                .unwrap(),
            vec![11]
        );
        assert_eq!(rows_for(&s, 11), 0);
    }

    #[test]
    fn a_server_music_is_still_in_is_never_deleted() {
        let mut s =
            Store::open(Path::new(":memory:"), Path::new("nonexistent-import.json")).unwrap();
        fill(&mut s, 11);
        s.mark_departed(11, LEFT).unwrap();
        assert!(
            s.purge_departed(LEFT + RETENTION_SECONDS, |guild| guild == 11)
                .unwrap()
                .is_empty()
        );
        assert_eq!(s.departure(11).unwrap(), Some(LEFT));
        assert_eq!(rows_for(&s, 11), 9);
        // Once the cache no longer lists it, the kept mark is acted on.
        assert_eq!(
            s.purge_departed(LEFT + RETENTION_SECONDS + 3_600, |_| false)
                .unwrap(),
            vec![11]
        );
        assert_eq!(rows_for(&s, 11), 0);
    }

    #[test]
    fn stored_servers_include_those_without_settings() {
        let mut s =
            Store::open(Path::new(":memory:"), Path::new("nonexistent-import.json")).unwrap();
        fill(&mut s, 11);
        s.intent(&PlaybackIntent {
            guild: 13,
            channel: 1,
            text_channel: 2,
            station: "lofi".into(),
            track: "a".into(),
            active: false,
            sleep_until: None,
        })
        .unwrap();
        s.rate(14, 2, "a", -1).unwrap();
        assert_eq!(s.servers().unwrap(), vec![11]);
        assert_eq!(s.stored_guilds().unwrap(), BTreeSet::from([11, 13, 14]));
    }

    #[test]
    fn a_departure_survives_restart_and_deletion_reaches_the_file() {
        let root = std::env::temp_dir().join(format!("music-retention-{}", rand::random::<u64>()));
        let path = root.join("skip-settings.sqlite3");
        let legacy = root.join("skip-settings.json");
        {
            let mut store = Store::open(&path, &legacy).unwrap();
            fill(&mut store, 11);
            store.mark_departed(11, LEFT).unwrap();
        }
        let mut store = Store::open(&path, &legacy).unwrap();
        assert_eq!(store.departure(11).unwrap(), Some(LEFT));
        assert_eq!(
            store
                .purge_departed(LEFT + RETENTION_SECONDS, |_| false)
                .unwrap(),
            vec![11]
        );
        store.checkpoint().unwrap();
        assert_eq!(
            std::fs::metadata(path.with_extension("sqlite3-wal"))
                .map(|m| m.len())
                .unwrap_or(0),
            0
        );
        drop(store);
        let store = Store::open(&path, &legacy).unwrap();
        assert_eq!(rows_for(&store, 11), 0);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn like_toggles_only_the_selected_person_server_and_recording() {
        let s = Store::open(Path::new(":memory:"), Path::new("nonexistent-import.json")).unwrap();
        s.rate(1, 2, "a", 1).unwrap();
        s.rate(2, 3, "a", 1).unwrap();
        s.rate(1, 3, "b", 1).unwrap();
        s.rate(1, 3, "a", -1).unwrap();
        assert!(s.toggle_like(1, 3, "a").unwrap());
        assert_eq!(s.ratings(1, &BTreeSet::from([3])).unwrap()[&3]["a"], 1);
        assert!(!s.toggle_like(1, 3, "a").unwrap());
        let ratings = s.ratings(1, &BTreeSet::from([2, 3])).unwrap();
        assert!(!ratings[&3].contains_key("a"));
        assert_eq!(ratings[&3]["b"], 1);
        assert_eq!(ratings[&2]["a"], 1);
        assert_eq!(s.ratings(2, &BTreeSet::from([3])).unwrap()[&3]["a"], 1);
        assert!(s.toggle_like(1, 3, "a").unwrap());
        for (g, u, track) in [(0, 3, "a"), (1, 0, "a"), (1, 3, "")] {
            assert!(s.toggle_like(g, u, track).is_err());
        }
    }
}
