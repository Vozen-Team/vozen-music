//! Deletes a server's stored data 30 days after Music leaves it, as the
//! privacy policy promises. A leave starts the clock, a rejoin stops it, and
//! an hourly job deletes the servers whose 30 days are over.
use super::*;
use std::collections::BTreeSet;

/// How often the deletion job runs. Data is deleted at most this long after
/// its 30 days end, while Music is running.
const RETENTION_CHECK: Duration = Duration::from_secs(60 * 60);

/// Servers with stored data that the gateway does not list: Music was removed
/// while it was offline. A Ready event lists only its own shard's servers.
fn missing_from_gateway(
    stored: &BTreeSet<u64>,
    present: &BTreeSet<u64>,
    shard: Option<(u32, u32)>,
) -> Vec<u64> {
    stored
        .iter()
        .copied()
        .filter(|guild| !present.contains(guild))
        .filter(|guild| {
            shard.is_none_or(|(id, total)| {
                total == 0 || (guild >> 22) % u64::from(total) == u64::from(id)
            })
        })
        .collect()
}

impl Bot {
    /// Discord removed a server from Music. Only a real leave starts the 30
    /// days, replacing any earlier mark; `unavailable` means an outage, which
    /// keeps everything.
    pub(crate) async fn record_departure(
        &self,
        guild: GuildId,
        unavailable: bool,
        now: i64,
    ) -> bool {
        if unavailable {
            return false;
        }
        if let Err(error) = self
            .settings
            .lock()
            .await
            .db
            .mark_left_now(guild.get(), now)
        {
            eprintln!("Could not schedule the deletion of a server Music left: {error}");
        }
        true
    }

    /// Music is in this server, so nothing of it is deleted.
    pub(crate) async fn record_presence(&self, guild: GuildId) {
        if let Err(error) = self.settings.lock().await.db.cancel_departure(guild.get()) {
            eprintln!("Could not cancel a scheduled server deletion: {error}");
        }
    }

    /// After connecting, starts the 30 days for servers that removed Music
    /// while it was offline. Discord sends no leave event for those. `present`
    /// is the Ready event's own list: the cache can keep servers Music has
    /// left. A server this marks but Music is in keeps its data, because the
    /// deletion job skips servers in the cache, and a later leave resets it.
    pub(crate) async fn record_offline_departures(
        &self,
        present: &BTreeSet<u64>,
        shard: Option<(u32, u32)>,
        now: i64,
    ) {
        let store = self.settings.lock().await;
        let missing = match store.db.stored_guilds() {
            Ok(stored) => missing_from_gateway(&stored, present, shard),
            Err(error) => {
                eprintln!("Could not list the servers with stored data: {error}");
                return;
            }
        };
        for guild in missing {
            if let Err(error) = store.db.mark_departed(guild, now) {
                eprintln!("Could not schedule the deletion of a server Music left: {error}");
            }
        }
    }

    /// Deletes the data of servers Music left at least 30 days ago. Servers in
    /// `present` keep their data and their mark until they leave the cache.
    async fn purge_departed(&self, present: &BTreeSet<u64>, now: i64) {
        let purged = self
            .settings
            .lock()
            .await
            .purge_departed(now, |guild| present.contains(&guild));
        match purged {
            Ok(purged) if !purged.is_empty() => println!(
                "Deleted the stored data of {} server(s) Music left at least 30 days ago.",
                purged.len()
            ),
            Ok(_) => {}
            Err(error) => eprintln!("Could not delete the data of servers Music left: {error}"),
        }
    }

    /// Deletes the counts of commands that are too old.
    async fn prune_tracker(&self, now: i64) {
        if let Err(error) = self.settings.lock().await.db.prune_tracker(now) {
            eprintln!("Could not delete old command counts: {error}");
        }
    }

    /// Starts the hourly deletion job, first run immediately. Start it only
    /// after Ready, when the cache lists every server Music is in.
    pub(crate) fn start_retention(&self, cache: Arc<Cache>) {
        let bot = self.clone();
        tokio::spawn(async move {
            let mut check = tokio::time::interval(RETENTION_CHECK);
            check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                check.tick().await;
                // Available and unavailable servers: an outage is not a leave.
                let present = cache.guilds().into_iter().map(|g| g.get()).collect();
                let now = chrono::Utc::now().timestamp();
                bot.purge_departed(&present, now).await;
                bot.prune_tracker(now).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vozen_music::expansion::RETENTION_SECONDS;

    const NOW: i64 = 1_790_000_000;

    async fn departure(bot: &Bot, guild: u64) -> Option<i64> {
        bot.settings.lock().await.db.departure(guild).unwrap()
    }

    #[test]
    fn only_stored_servers_missing_from_this_shard_count_as_left() {
        let (a, b, c) = (1u64 << 22, 2u64 << 22, 3u64 << 22);
        let stored = BTreeSet::from([a, b, c]);
        let present = BTreeSet::from([a]);
        assert_eq!(missing_from_gateway(&stored, &present, None), vec![b, c]);
        assert_eq!(
            missing_from_gateway(&stored, &present, Some((0, 1))),
            vec![b, c]
        );
        assert_eq!(
            missing_from_gateway(&stored, &present, Some((0, 2))),
            vec![b]
        );
        assert_eq!(
            missing_from_gateway(&stored, &present, Some((1, 2))),
            vec![c]
        );
        assert!(missing_from_gateway(&stored, &stored, None).is_empty());
    }

    #[tokio::test]
    async fn leaves_rejoins_outages_and_offline_removals_drive_the_clock() {
        let bot = crate::test_bot(None);
        {
            let store = bot.settings.lock().await;
            store.db.rate(11, 2, "a", 1).unwrap();
            store.db.rate(12, 2, "a", 1).unwrap();
        }
        let guild = GuildId::new(11);
        assert!(!bot.record_departure(guild, true, NOW).await);
        assert_eq!(departure(&bot, 11).await, None);
        assert!(bot.record_departure(guild, false, NOW).await);
        assert_eq!(departure(&bot, 11).await, Some(NOW));
        bot.record_presence(guild).await;
        assert_eq!(departure(&bot, 11).await, None);
        bot.record_offline_departures(&BTreeSet::from([11]), Some((0, 1)), NOW)
            .await;
        assert_eq!(departure(&bot, 11).await, None);
        assert_eq!(departure(&bot, 12).await, Some(NOW));
        // A wrong mark from the Ready sweep is reset by a real leave.
        bot.record_offline_departures(&BTreeSet::new(), None, NOW - 90 * 86_400)
            .await;
        assert_eq!(departure(&bot, 11).await, Some(NOW - 90 * 86_400));
        assert_eq!(departure(&bot, 12).await, Some(NOW));
        assert!(bot.record_departure(guild, false, NOW).await);
        assert_eq!(departure(&bot, 11).await, Some(NOW));
        // 11 is still in the cache: its data and mark stay; 12 is deleted.
        bot.purge_departed(&BTreeSet::from([11]), NOW + RETENTION_SECONDS)
            .await;
        {
            let store = bot.settings.lock().await;
            assert_eq!(store.db.stored_guilds().unwrap(), BTreeSet::from([11]));
            assert_eq!(store.db.departure(11).unwrap(), Some(NOW));
            assert_eq!(store.db.departure(12).unwrap(), None);
        }
        bot.purge_departed(&BTreeSet::new(), NOW + RETENTION_SECONDS)
            .await;
        assert!(
            bot.settings
                .lock()
                .await
                .db
                .stored_guilds()
                .unwrap()
                .is_empty()
        );
    }
}
