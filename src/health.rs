//! What Music tells about itself: the state behind `/music/health`, the exit from
//! a frozen session map, and the log of failed commands and buttons.
use super::*;
use std::{collections::BTreeMap, time::Instant};

/// Starting a station holds the session map while Music posts the player, so
/// shorter waits are normal.
const SESSIONS_STUCK: Duration = Duration::from_secs(60);
const SESSIONS_FROZEN: Duration = Duration::from_secs(120);

#[derive(Default)]
pub struct Health {
    pub gateway: AtomicBool,
    pub sessions_stuck: AtomicBool,
}

impl Health {
    pub fn report(&self) -> serde_json::Value {
        let gateway = self.gateway.load(Ordering::SeqCst);
        let sessions_stuck = self.sessions_stuck.load(Ordering::SeqCst);
        serde_json::json!({
            "status": if gateway && !sessions_stuck { "ok" } else { "degraded" },
            "gateway": gateway,
            "sessions_stuck": sessions_stuck,
        })
    }

    /// Follows the Discord connection. A shard that restarts leaves the list, so
    /// an empty list means disconnected.
    pub async fn watch_gateway(&self, shards: &ShardManager) {
        loop {
            let connected = {
                let runners = shards.runners.lock().await;
                !runners.is_empty()
                    && runners
                        .values()
                        .all(|runner| runner.stage == ConnectionStage::Connected)
            };
            self.gateway.store(connected, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    /// Returns only when nobody could take the session map for `frozen`.
    pub async fn watch_sessions<T>(&self, sessions: &Mutex<T>, stuck: Duration, frozen: Duration) {
        loop {
            // One place in the queue for the whole wait.
            let mut turn = std::pin::pin!(sessions.lock());
            if tokio::time::timeout(stuck, turn.as_mut()).await.is_err() {
                self.sessions_stuck.store(true, Ordering::SeqCst);
                eprintln!("Music's session map has been locked for {stuck:?}.");
                if tokio::time::timeout(frozen.saturating_sub(stuck), turn)
                    .await
                    .is_err()
                {
                    return;
                }
                self.sessions_stuck.store(false, Ordering::SeqCst);
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }
}

/// Ends the process when the session map is frozen, because then no server can use
/// Music. Systemd starts it again and the saved playbacks resume.
pub async fn restart_when_frozen(bot: Arc<Bot>) {
    bot.health
        .watch_sessions(&bot.sessions, SESSIONS_STUCK, SESSIONS_FROZEN)
        .await;
    eprintln!("Music has been frozen for {SESSIONS_FROZEN:?}. Restarting.");
    std::process::exit(1)
}

/// When each server last logged each error.
type RecentFailures = BTreeMap<(u64, String), Instant>;

fn may_log(recent: &mut RecentFailures, guild: u64, text: &str, now: Instant) -> bool {
    recent.retain(|_, at| now.saturating_duration_since(*at) < Duration::from_secs(60));
    let key = (guild, text.to_owned());
    if recent.contains_key(&key) {
        return false;
    }
    recent.insert(key, now);
    true
}

/// A Discord id in an error text can belong to a person.
fn without_ids(text: &str) -> String {
    text.split_inclusive(|c: char| !c.is_ascii_digit())
        .map(|part| {
            let rest = part.trim_start_matches(|c: char| c.is_ascii_digit());
            if part.len() - rest.len() >= 17 {
                format!("<id>{rest}")
            } else {
                part.to_owned()
            }
        })
        .collect()
}

/// Logs a failed command or player button. Many errors are ordinary mistakes, such
/// as not being in a voice channel, so a server repeats one at most once a minute.
pub fn log_failed_control(name: &str, guild: Option<GuildId>, error: &Error) {
    static RECENT: SyncMutex<RecentFailures> = SyncMutex::new(BTreeMap::new());
    let Some(guild) = guild else { return };
    let text = without_ids(&error.to_string());
    let Ok(mut recent) = RECENT.lock() else {
        return;
    };
    if may_log(&mut recent, guild.get(), &text, Instant::now()) {
        eprintln!("Music control {name} failed in guild {guild}: {text}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_frozen_session_map_ends_the_watch() {
        let health = Health::default();
        let sessions = Mutex::new(());
        let _held = sessions.lock().await;
        let watch = health.watch_sessions(
            &sessions,
            Duration::from_millis(10),
            Duration::from_millis(30),
        );
        tokio::time::timeout(Duration::from_secs(5), watch)
            .await
            .expect("a frozen map must end the watch");
        assert!(health.sessions_stuck.load(Ordering::SeqCst));
    }

    #[test]
    fn a_server_logs_the_same_error_at_most_once_a_minute() {
        let start = Instant::now();
        let mut recent = RecentFailures::new();
        assert!(may_log(&mut recent, 1, "Unknown station.", start));
        let later = start + Duration::from_secs(59);
        assert!(!may_log(&mut recent, 1, "Unknown station.", later));
        // Another server or another error has its own minute.
        assert!(may_log(&mut recent, 2, "Unknown station.", later));
        assert!(may_log(&mut recent, 1, "Audio unavailable.", later));
        let expired = start + Duration::from_secs(60);
        assert!(may_log(&mut recent, 1, "Unknown station.", expired));
        may_log(&mut recent, 3, "Other", expired + Duration::from_secs(60));
        assert_eq!(recent.len(), 1);
    }

    #[test]
    fn logged_errors_hide_discord_ids() {
        assert_eq!(
            without_ids("GET /guilds/123456789012345678/members/98765432109876543: 404 in 3000 ms"),
            "GET /guilds/<id>/members/<id>: 404 in 3000 ms"
        );
    }
}
