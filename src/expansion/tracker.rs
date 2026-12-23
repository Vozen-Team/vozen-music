//! Counts how commands are used and how far each server gets, for the private
//! owner panel, which reads these tables from the file. They hold nothing about a
//! person, and no option, channel, recording, error text or time of day.
use super::Store;
use crate::Error;
use rusqlite::{Connection, params};

/// `day` and every column that ends in `_on` hold a UTC day as YYYY-MM-DD. The kind
/// of the first and last command tells `/stop` from the button with the same name.
pub(super) const TABLES: &str = "
  CREATE TABLE IF NOT EXISTS command_daily(day TEXT NOT NULL,kind TEXT NOT NULL,command TEXT NOT NULL,
    outcome TEXT NOT NULL CHECK(outcome IN ('ok','refused','failed')),reason TEXT NOT NULL,runs INTEGER NOT NULL,
    PRIMARY KEY(day,kind,command,outcome,reason)) WITHOUT ROWID;
  CREATE TABLE IF NOT EXISTS command_server_last(guild TEXT NOT NULL,kind TEXT NOT NULL,command TEXT NOT NULL,
    last_on TEXT NOT NULL,PRIMARY KEY(guild,kind,command)) WITHOUT ROWID;
  CREATE TABLE IF NOT EXISTS command_journey(guild TEXT PRIMARY KEY,joined_on TEXT,
    first_command_on TEXT,first_command_kind TEXT,first_command TEXT,setup_on TEXT,first_use_on TEXT,week_later_on TEXT,
    last_command_kind TEXT,last_command TEXT,last_command_outcome TEXT,last_command_on TEXT,left_on TEXT);
  CREATE TABLE IF NOT EXISTS command_tracker(id INTEGER PRIMARY KEY CHECK(id=1),started_on TEXT NOT NULL);
  CREATE TABLE IF NOT EXISTS command_list(kind TEXT NOT NULL,command TEXT NOT NULL,restricted INTEGER NOT NULL,
    PRIMARY KEY(kind,command)) WITHOUT ROWID;
  INSERT OR IGNORE INTO command_tracker VALUES(1,date('now'));";

/// One use of a slash command or a player button. `reason` is empty for `ok`.
pub struct Run<'a> {
    pub kind: &'a str,
    pub command: &'a str,
    pub outcome: &'a str,
    pub reason: &'a str,
}

impl Run<'_> {
    /// Which servers used these stays unknown, because they are about one person's data.
    fn is_private(&self) -> bool {
        self.kind == "slash" && self.command.split(' ').next() == Some("privacy")
    }

    fn starts_music(&self) -> bool {
        self.kind == "slash" && self.outcome == "ok" && matches!(self.command, "play" | "station")
    }
}

impl Store {
    /// Replaces the names that may be counted. Each entry has the kind, the name and
    /// whether only people who manage the server can use it.
    pub fn replace_command_list(&mut self, commands: &[(&str, String, bool)]) -> Result<(), Error> {
        let tx = self.db.transaction()?;
        tx.execute("DELETE FROM command_list", [])?;
        for (kind, command, restricted) in commands {
            tx.execute(
                "INSERT INTO command_list VALUES(?1,?2,?3)",
                params![kind, command, restricted],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Counts one run. Without a server, as in direct messages, only the daily total
    /// changes. A name that is not registered is input, so it is stored as `unknown`.
    pub fn record_run(&mut self, guild: Option<u64>, run: &Run, now: i64) -> Result<(), Error> {
        let tx = self.db.transaction()?;
        let registered: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM command_list WHERE kind=?1 AND command=?2)",
            params![run.kind, run.command],
            |row| row.get(0),
        )?;
        let command = if registered { run.command } else { "unknown" };
        tx.execute(
            "INSERT INTO command_daily VALUES(date(?1,'unixepoch'),?2,?3,?4,?5,1)
             ON CONFLICT(day,kind,command,outcome,reason) DO UPDATE SET runs=runs+1",
            params![now, run.kind, command, run.outcome, run.reason],
        )?;
        if let Some(guild) = guild.filter(|_| !run.is_private()) {
            let guild = guild.to_string();
            tx.execute(
                "INSERT INTO command_server_last VALUES(?1,?2,?3,date(?4,'unixepoch'))
                 ON CONFLICT(guild,kind,command) DO UPDATE SET last_on=MAX(last_on,excluded.last_on)",
                params![guild, run.kind, command, now],
            )?;
            tx.execute(
                "INSERT INTO command_journey(guild,first_command_on,first_command_kind,first_command,
                   last_command_on,last_command_kind,last_command,last_command_outcome)
                 VALUES(?1,date(?2,'unixepoch'),?3,?4,date(?2,'unixepoch'),?3,?4,?5)
                 ON CONFLICT(guild) DO UPDATE SET
                   first_command_on=COALESCE(first_command_on,excluded.first_command_on),
                   first_command_kind=COALESCE(first_command_kind,excluded.first_command_kind),
                   first_command=COALESCE(first_command,excluded.first_command),
                   last_command_on=excluded.last_command_on,
                   last_command_kind=excluded.last_command_kind,
                   last_command=excluded.last_command,
                   last_command_outcome=excluded.last_command_outcome",
                params![guild, now, run.kind, command, run.outcome],
            )?;
            if run.starts_music() {
                Self::write_first_use(&tx, &guild, now)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Discord reports every server at each start, so only a join since counting
    /// started begins a journey, and only a return begins a new one. Call this
    /// before `cancel_departure`, which deletes the time of the last leave.
    pub fn record_join(&mut self, guild: u64, joined_at: i64) -> Result<(), Error> {
        let guild = guild.to_string();
        let tx = self.db.transaction()?;
        // The second half finds a server that left and returned while Music was offline.
        let returned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM departures WHERE guild=?1 AND left_at<?2)
                 OR EXISTS(SELECT 1 FROM command_journey WHERE guild=?1
                   AND COALESCE(joined_on,first_command_on)<date(?2,'unixepoch'))",
            params![guild, joined_at],
            |row| row.get(0),
        )?;
        if returned {
            tx.execute("DELETE FROM command_journey WHERE guild=?1", [&guild])?;
        }
        // Music is here, so an earlier mark was wrong.
        tx.execute(
            "UPDATE command_journey SET left_on=NULL WHERE guild=?1 AND left_on IS NOT NULL",
            [&guild],
        )?;
        tx.execute(
            "INSERT INTO command_journey(guild,joined_on)
             SELECT ?1,date(?2,'unixepoch') FROM command_tracker WHERE started_on<=date(?2,'unixepoch')
             ON CONFLICT(guild) DO UPDATE SET joined_on=excluded.joined_on WHERE joined_on IS NULL",
            params![guild, joined_at],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Copies the day of the leave from the departure mark.
    pub(super) fn record_leave(&self, guild: u64) -> Result<(), Error> {
        self.db.execute(
            "UPDATE command_journey SET left_on=
               (SELECT date(left_at,'unixepoch') FROM departures WHERE guild=?1) WHERE guild=?1",
            [guild.to_string()],
        )?;
        Ok(())
    }

    /// A manager saved the server settings.
    pub fn mark_setup(&self, guild: u64, now: i64) -> Result<(), Error> {
        self.db.execute(
            "UPDATE command_journey SET setup_on=date(?2,'unixepoch')
             WHERE guild=?1 AND setup_on IS NULL",
            params![guild.to_string(), now],
        )?;
        Ok(())
    }

    /// Somebody's arrival or command started the music.
    pub fn mark_first_use(&self, guild: u64, now: i64) -> Result<(), Error> {
        Self::write_first_use(&self.db, &guild.to_string(), now)
    }

    /// People listened without a new start, which counts only as use a week later.
    pub fn mark_still_used(&self, guild: u64, now: i64) -> Result<(), Error> {
        Self::write_still_used(&self.db, &guild.to_string(), now)
    }

    fn write_first_use(db: &Connection, guild: &str, now: i64) -> Result<(), Error> {
        db.execute(
            "UPDATE command_journey SET first_use_on=date(?2,'unixepoch')
             WHERE guild=?1 AND first_use_on IS NULL",
            params![guild, now],
        )?;
        Self::write_still_used(db, guild, now)
    }

    fn write_still_used(db: &Connection, guild: &str, now: i64) -> Result<(), Error> {
        db.execute(
            "UPDATE command_journey SET week_later_on=date(?2,'unixepoch')
             WHERE guild=?1 AND week_later_on IS NULL
               AND date(?2,'unixepoch')>=date(joined_on,'+7 days')",
            params![guild, now],
        )?;
        Ok(())
    }

    /// Drops daily totals after 400 days and a server's last use after 30. Journeys
    /// go with the rest of the server's data.
    pub fn prune_tracker(&self, now: i64) -> Result<(), Error> {
        self.db.execute(
            "DELETE FROM command_daily WHERE day<date(?1,'unixepoch','-400 days')",
            [now],
        )?;
        self.db.execute(
            "DELETE FROM command_server_last WHERE last_on<date(?1,'unixepoch','-30 days')",
            [now],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const DAY: i64 = 86_400;
    /// 2026-09-21, 14:13:20 UTC.
    const NOW: i64 = 1_790_000_000;

    /// An empty store that started counting on 2026-09-01 and knows a few commands.
    fn store() -> Store {
        let mut store =
            Store::open(Path::new(":memory:"), Path::new("nonexistent-import.json")).unwrap();
        store
            .db
            .execute("UPDATE command_tracker SET started_on='2026-09-01'", [])
            .unwrap();
        let known = [
            ("slash", "help"),
            ("slash", "play"),
            ("slash", "privacy"),
            ("slash", "stop"),
            ("button", "stop"),
        ]
        .map(|(kind, name)| (kind, name.to_string(), false));
        store.replace_command_list(&known).unwrap();
        store
    }

    fn run<'a>(kind: &'a str, command: &'a str, outcome: &'a str, reason: &'a str) -> Run<'a> {
        Run {
            kind,
            command,
            outcome,
            reason,
        }
    }

    fn number(store: &Store, query: &str) -> i64 {
        store.db.query_row(query, [], |row| row.get(0)).unwrap()
    }

    /// One column of the journey of a server that has one.
    fn journey(store: &Store, guild: u64, column: &str) -> Option<String> {
        store
            .db
            .query_row(
                &format!("SELECT {column} FROM command_journey WHERE guild=?1"),
                [guild.to_string()],
                |row| row.get(0),
            )
            .unwrap()
    }

    #[test]
    fn the_tables_have_no_column_for_a_person_a_channel_or_a_text() {
        let store = store();
        for (table, columns) in [
            ("command_daily", "day,kind,command,outcome,reason,runs"),
            ("command_server_last", "guild,kind,command,last_on"),
            (
                "command_journey",
                "guild,joined_on,first_command_on,first_command_kind,first_command,setup_on,\
                 first_use_on,week_later_on,last_command_kind,last_command,last_command_outcome,\
                 last_command_on,left_on",
            ),
            ("command_tracker", "id,started_on"),
            ("command_list", "kind,command,restricted"),
        ] {
            let mut statement = store
                .db
                .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
                .unwrap();
            let found: Vec<String> = statement
                .query_map([table], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(found.join(","), columns, "{table}");
        }
    }

    #[test]
    fn runs_add_up_per_day_and_a_server_keeps_one_row_per_command() {
        let mut store = store();
        let ok = run("slash", "play", "ok", "");
        let refused = run("slash", "play", "refused", "not_in_call");
        store.record_run(Some(11), &ok, NOW).unwrap();
        store.record_run(Some(11), &ok, NOW).unwrap();
        store.record_run(Some(12), &refused, NOW).unwrap();
        store.record_run(Some(11), &refused, NOW + DAY).unwrap();
        // A clock that goes back must not move the last use back.
        store.record_run(Some(11), &ok, NOW - DAY).unwrap();
        let runs = |filter: &str| {
            let query = format!("SELECT COALESCE(SUM(runs),0) FROM command_daily WHERE {filter}");
            number(&store, &query)
        };
        assert_eq!(runs("day='2026-09-21' AND outcome='ok' AND reason=''"), 2);
        assert_eq!(runs("day='2026-09-21' AND reason='not_in_call'"), 1);
        assert_eq!(runs("day='2026-09-22'"), 1);
        assert_eq!(runs("command='play' AND kind='slash'"), 5);
        assert_eq!(number(&store, "SELECT COUNT(*) FROM command_daily"), 4);
        assert_eq!(
            number(&store, "SELECT COUNT(*) FROM command_server_last"),
            2
        );
        let last: String = store
            .db
            .query_row(
                "SELECT last_on FROM command_server_last WHERE guild='11'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(last, "2026-09-22");
    }

    #[test]
    fn a_failed_server_row_leaves_the_total_unchanged() {
        let mut store = store();
        store
            .db
            .execute_batch(
                "CREATE TRIGGER reject BEFORE INSERT ON command_server_last
                 BEGIN SELECT RAISE(ABORT,'test write failure'); END;",
            )
            .unwrap();
        let play = run("slash", "play", "ok", "");
        assert!(store.record_run(Some(11), &play, NOW).is_err());
        assert_eq!(number(&store, "SELECT COUNT(*) FROM command_daily"), 0);
        store.record_run(None, &play, NOW).unwrap();
        assert_eq!(number(&store, "SELECT COUNT(*) FROM command_daily"), 1);
    }

    #[test]
    fn a_name_that_is_not_registered_is_stored_as_unknown() {
        let mut store = store();
        for (kind, command) in [
            ("slash", "my secret"),
            ("slash", "Play"),
            ("button", "play"),
        ] {
            store
                .record_run(Some(11), &run(kind, command, "ok", ""), NOW)
                .unwrap();
        }
        assert_eq!(
            number(
                &store,
                "SELECT SUM(runs) FROM command_daily WHERE command='unknown'"
            ),
            3
        );
        assert_eq!(
            number(
                &store,
                "SELECT COUNT(*) FROM command_server_last WHERE command<>'unknown'"
            ),
            0
        );
        assert_eq!(
            journey(&store, 11, "first_command").as_deref(),
            Some("unknown")
        );
    }

    #[test]
    fn private_commands_and_direct_messages_change_only_the_totals() {
        let mut store = store();
        store.record_join(11, NOW).unwrap();
        store
            .record_run(Some(11), &run("slash", "privacy", "ok", ""), NOW)
            .unwrap();
        // Private although nobody registered it, so it is counted as unknown.
        store
            .record_run(Some(11), &run("slash", "privacy erase", "ok", ""), NOW)
            .unwrap();
        store
            .record_run(None, &run("slash", "help", "ok", ""), NOW)
            .unwrap();
        assert_eq!(number(&store, "SELECT SUM(runs) FROM command_daily"), 3);
        assert_eq!(
            number(&store, "SELECT COUNT(*) FROM command_server_last"),
            0
        );
        assert_eq!(number(&store, "SELECT COUNT(*) FROM command_journey"), 1);
        assert_eq!(journey(&store, 11, "first_command"), None);
        assert_eq!(journey(&store, 11, "last_command"), None);
    }

    #[test]
    fn a_journey_keeps_the_first_command_and_moves_the_last_one() {
        let mut store = store();
        store.record_join(11, NOW).unwrap();
        for (kind, command, outcome, reason, now) in [
            ("slash", "play", "refused", "not_in_call", NOW),
            ("slash", "play", "ok", "", NOW + DAY),
            ("button", "stop", "failed", "voice", NOW + 2 * DAY),
        ] {
            store
                .record_run(Some(11), &run(kind, command, outcome, reason), now)
                .unwrap();
        }
        for (column, expected) in [
            ("joined_on", "2026-09-21"),
            ("first_command_on", "2026-09-21"),
            ("first_command_kind", "slash"),
            ("first_command", "play"),
            // The refused /play was not a use.
            ("first_use_on", "2026-09-22"),
            ("last_command_on", "2026-09-23"),
            ("last_command_kind", "button"),
            ("last_command", "stop"),
            ("last_command_outcome", "failed"),
        ] {
            assert_eq!(
                journey(&store, 11, column).as_deref(),
                Some(expected),
                "{column}"
            );
        }
        for column in ["setup_on", "week_later_on", "left_on"] {
            assert_eq!(journey(&store, 11, column), None, "{column}");
        }
    }

    #[test]
    fn use_a_week_later_counts_from_the_seventh_day_on() {
        let mut store = store();
        for guild in [11, 12] {
            store.record_join(guild, NOW).unwrap();
        }
        store.mark_first_use(11, NOW + 6 * DAY).unwrap();
        store.mark_still_used(12, NOW + 6 * DAY).unwrap();
        for guild in [11, 12] {
            assert_eq!(journey(&store, guild, "week_later_on"), None);
        }
        for days in [7, 9] {
            store.mark_still_used(12, NOW + days * DAY).unwrap();
        }
        let play = run("slash", "play", "ok", "");
        store.record_run(Some(11), &play, NOW + 8 * DAY).unwrap();
        for (guild, column, expected) in [
            (11, "first_use_on", Some("2026-09-27")),
            (11, "week_later_on", Some("2026-09-29")),
            // A recording that ended does not say who started the music.
            (12, "first_use_on", None),
            (12, "week_later_on", Some("2026-09-28")),
        ] {
            assert_eq!(
                journey(&store, guild, column).as_deref(),
                expected,
                "{guild} {column}"
            );
        }
    }

    #[test]
    fn setup_and_use_change_only_a_journey_that_exists() {
        let mut store = store();
        store.mark_setup(11, NOW).unwrap();
        store.mark_first_use(11, NOW).unwrap();
        store.mark_still_used(11, NOW).unwrap();
        store.mark_left_now(11, NOW).unwrap();
        assert_eq!(number(&store, "SELECT COUNT(*) FROM command_journey"), 0);
        store.record_join(12, NOW).unwrap();
        store.mark_setup(12, NOW + DAY).unwrap();
        store.mark_setup(12, NOW + 2 * DAY).unwrap();
        assert_eq!(
            journey(&store, 12, "setup_on").as_deref(),
            Some("2026-09-22")
        );
    }

    #[test]
    fn servers_from_before_the_count_have_no_join_date() {
        let mut store = store();
        let before = NOW - 60 * DAY;
        store.record_join(11, before).unwrap();
        assert_eq!(number(&store, "SELECT COUNT(*) FROM command_journey"), 0);
        let play = run("slash", "play", "ok", "");
        store.record_run(Some(11), &play, NOW).unwrap();
        store.record_run(Some(11), &play, NOW + 20 * DAY).unwrap();
        store.record_join(11, before).unwrap();
        assert_eq!(journey(&store, 11, "joined_on"), None);
        assert_eq!(journey(&store, 11, "week_later_on"), None);
        // The first day of the count is part of it.
        store.record_join(12, 1_788_220_800).unwrap();
        assert_eq!(
            journey(&store, 12, "joined_on").as_deref(),
            Some("2026-09-01")
        );
    }

    #[test]
    fn a_restart_keeps_the_journey_and_a_return_starts_a_new_one() {
        let mut store = store();
        let help = run("slash", "help", "ok", "");
        store.record_join(11, NOW).unwrap();
        store.record_run(Some(11), &help, NOW).unwrap();
        store.record_join(11, NOW).unwrap();
        assert_eq!(
            journey(&store, 11, "first_command").as_deref(),
            Some("help")
        );

        // The Ready sweep was wrong: Music never left.
        store.mark_departed(11, NOW + DAY).unwrap();
        assert_eq!(
            journey(&store, 11, "left_on").as_deref(),
            Some("2026-09-22")
        );
        store.record_join(11, NOW).unwrap();
        store.cancel_departure(11).unwrap();
        assert_eq!(journey(&store, 11, "left_on"), None);
        assert_eq!(
            journey(&store, 11, "first_command").as_deref(),
            Some("help")
        );

        // It left and came back on the day it joined.
        store.mark_left_now(11, NOW + 60).unwrap();
        assert_eq!(
            journey(&store, 11, "left_on").as_deref(),
            Some("2026-09-21")
        );
        store.record_join(11, NOW + 120).unwrap();
        store.cancel_departure(11).unwrap();
        for column in ["left_on", "first_command", "last_command"] {
            assert_eq!(journey(&store, 11, column), None, "{column}");
        }

        // It left and came back while Music was offline, so nothing marked the leave.
        store.record_run(Some(11), &help, NOW + 180).unwrap();
        store.record_join(11, NOW + 3 * DAY).unwrap();
        assert_eq!(
            journey(&store, 11, "joined_on").as_deref(),
            Some("2026-09-24")
        );
        assert_eq!(journey(&store, 11, "first_command"), None);

        // A command can be counted before Discord reports the new server.
        store.record_run(Some(12), &help, NOW).unwrap();
        store.record_join(12, NOW - 5).unwrap();
        assert_eq!(
            journey(&store, 12, "joined_on").as_deref(),
            Some("2026-09-21")
        );
        assert_eq!(
            journey(&store, 12, "first_command").as_deref(),
            Some("help")
        );
    }

    #[test]
    fn totals_live_400_days_and_the_last_use_of_a_server_30() {
        let mut store = store();
        let help = run("slash", "help", "ok", "");
        for days in [30, 31, 400, 401] {
            // One server per age, so each has its own row.
            store
                .record_run(Some(days as u64), &help, NOW - days * DAY)
                .unwrap();
        }
        store.prune_tracker(NOW).unwrap();
        assert_eq!(number(&store, "SELECT COUNT(*) FROM command_daily"), 3);
        assert_eq!(
            number(&store, "SELECT COUNT(*) FROM command_server_last"),
            1
        );
        assert_eq!(
            number(&store, "SELECT guild='30' FROM command_server_last"),
            1
        );
        assert_eq!(number(&store, "SELECT COUNT(*) FROM command_journey"), 4);
    }

    #[test]
    fn the_count_keeps_its_first_day_and_only_the_current_commands() {
        let root = std::env::temp_dir().join(format!("music-tracker-{}", rand::random::<u64>()));
        let path = root.join("skip-settings.sqlite3");
        let legacy = root.join("skip-settings.json");
        {
            let mut store = Store::open(&path, &legacy).unwrap();
            assert_eq!(
                number(&store, "SELECT started_on=date('now') FROM command_tracker"),
                1
            );
            store
                .db
                .execute("UPDATE command_tracker SET started_on='2026-09-01'", [])
                .unwrap();
            store
                .replace_command_list(&[("slash", "old".into(), false)])
                .unwrap();
        }
        let mut store = Store::open(&path, &legacy).unwrap();
        assert_eq!(
            number(
                &store,
                "SELECT COUNT(*) FROM command_tracker WHERE started_on='2026-09-01'"
            ),
            1
        );
        store
            .replace_command_list(&[("slash", "new".into(), true)])
            .unwrap();
        assert_eq!(number(&store, "SELECT COUNT(*) FROM command_list"), 1);
        assert_eq!(
            number(
                &store,
                "SELECT restricted FROM command_list WHERE command='new'"
            ),
            1
        );
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}
