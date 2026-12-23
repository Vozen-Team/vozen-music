use super::*;
use crate::access::Access;
use songbird::{CoreEvent, events::context_data::DisconnectReason};
use std::collections::BTreeSet;
use vozen_music::expansion::{PlaybackIntent, Privacy, RadioMode, ServerSettings};

pub struct Runtime {
    pub guild: GuildId,
    pub channel: ChannelId,
    pub text: ChannelId,
    pub cache: Arc<Cache>,
    pub http: Arc<Http>,
    pub settings: Arc<Mutex<SettingsStore>>,
    pub voice: Weak<songbird::Songbird>,
    pub quality: Arc<Mutex<Option<VoiceQuality>>>,
    pub quality_retry: Arc<std::sync::Mutex<QualityRetry>>,
    pub recovery: Arc<std::sync::Mutex<VoiceRecovery>>,
}

/// Songbird and Discord repair a dropped connection or a voice server change
/// by themselves within this time.
const VOICE_LOSS_GRACE: Duration = Duration::from_secs(15);

/// How long 24/7 stays away after a moderator disconnects Music.
const REMOVED_PAUSE: Duration = Duration::from_secs(60);

/// Signs that the voice connection is gone, and the pace for getting it back.
#[derive(Default)]
pub struct VoiceRecovery {
    /// When songbird's driver gave up on the connection.
    lost_since: Option<std::time::Instant>,
    /// Since when songbird and Discord disagree about Music being in the channel.
    mismatch_since: Option<std::time::Instant>,
    attempts: u32,
    next_at: Option<std::time::Instant>,
}

#[derive(Debug, PartialEq, Eq)]
enum VoiceStep {
    Connected,
    Wait,
    /// The connection is lost: leave now, a later step joins again.
    Leave,
    Rejoin,
    GiveUp,
    /// A moderator disconnected Music, in a mode that respects it.
    Removed,
}

/// The wait before the next attempt, with up to 1 s of jitter, or `None` when
/// the mode has used all its attempts. 24/7 waits 2 s, 4 s, 8 s and so on up to
/// 5 minutes, and never gives up.
fn recovery_delay(mode: RadioMode, attempts: u32) -> Option<Duration> {
    let seconds = if mode == RadioMode::Always {
        (2u64 << attempts.min(8)).min(300)
    } else {
        *[5u64, 20, 60].get(attempts as usize)?
    };
    Some(Duration::from_secs(seconds) + Duration::from_millis(rand::random::<u64>() % 1000))
}

impl VoiceRecovery {
    fn is_lost(&self, now: std::time::Instant) -> bool {
        [self.lost_since, self.mismatch_since]
            .into_iter()
            .flatten()
            .any(|since| now.saturating_duration_since(since) >= VOICE_LOSS_GRACE)
    }

    fn is_pending(&self) -> bool {
        self.attempts > 0 || self.next_at.is_some()
    }

    /// `call` is `None` without a songbird call, otherwise whether that call has a
    /// channel. `listed` is whether Discord shows Music in voice.
    fn step(
        &mut self,
        mode: RadioMode,
        call: Option<bool>,
        listed: bool,
        now: std::time::Instant,
    ) -> VoiceStep {
        if call.is_some_and(|joined| joined != listed) {
            self.mismatch_since.get_or_insert(now);
        } else {
            self.mismatch_since = None;
        }
        if call != Some(true) {
            self.lost_since = None;
        }
        if self.is_lost(now) {
            self.next_at = recovery_delay(mode, self.attempts).map(|delay| now + delay);
            return VoiceStep::Leave;
        }
        if call == Some(true) {
            self.attempts = 0;
            self.next_at = None;
            return VoiceStep::Connected;
        }
        // Music drops the whole call when it leaves, so a call that only lost its
        // channel was disconnected by a moderator.
        if call == Some(false) && !self.is_pending() {
            if listed {
                return VoiceStep::Wait;
            }
            if mode != RadioMode::Always {
                return VoiceStep::Removed;
            }
            self.next_at = Some(now + REMOVED_PAUSE);
        }
        let Some(delay) = recovery_delay(mode, self.attempts) else {
            return VoiceStep::GiveUp;
        };
        let at = *self.next_at.get_or_insert(now + delay);
        // Songbird applies a late "left the channel" to the new call and drops it,
        // so wait for Discord to confirm the leave, but not for ever.
        if now < at || listed && now < at + VOICE_LOSS_GRACE {
            return VoiceStep::Wait;
        }
        self.attempts += 1;
        self.next_at = None;
        VoiceStep::Rejoin
    }
}

/// Songbird keeps reporting the channel after its driver gives up, so only the
/// driver's own events tell that the audio stopped.
struct VoiceWatch(Arc<std::sync::Mutex<VoiceRecovery>>);

fn is_voice_loss(reason: Option<DisconnectReason>) -> bool {
    reason != Some(DisconnectReason::Requested)
}

#[async_trait]
impl AudioEventHandler for VoiceWatch {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        if let Ok(mut recovery) = self.0.lock() {
            match ctx {
                EventContext::DriverDisconnect(data) if is_voice_loss(data.reason) => {
                    recovery
                        .lost_since
                        .get_or_insert_with(std::time::Instant::now);
                }
                EventContext::DriverConnect(_) | EventContext::DriverReconnect(_) => {
                    recovery.lost_since = None;
                }
                _ => {}
            }
        }
        None
    }
}

/// Songbird reuses the call when the station changes, so older handlers go first.
fn watch_voice(call: &mut Call, recovery: &Arc<std::sync::Mutex<VoiceRecovery>>) {
    if let Ok(mut recovery) = recovery.lock() {
        recovery.lost_since = None;
        recovery.mismatch_since = None;
    }
    call.remove_all_global_events();
    for event in [
        CoreEvent::DriverConnect,
        CoreEvent::DriverReconnect,
        CoreEvent::DriverDisconnect,
    ] {
        call.add_global_event(event.into(), VoiceWatch(recovery.clone()));
    }
}

/// The voice channel where Discord shows Music.
fn listed_channel(ctx: &Context, guild: GuildId) -> Option<ChannelId> {
    let bot_id = ctx.cache.current_user().id;
    ctx.cache
        .guild(guild)
        .and_then(|g| g.voice_states.get(&bot_id).and_then(|v| v.channel_id))
}

/// When a failed plan lookup may be retried for this session's voice quality.
#[derive(Default)]
pub struct QualityRetry {
    after: Option<std::time::Instant>,
    failures: u32,
}

/// 5 s, 10 s, 20 s, 40 s, then 60 s, each with up to 1 s of jitter.
fn quality_retry_delay(failures: u32) -> Duration {
    let seconds = 5u64 << failures.saturating_sub(1).min(4);
    Duration::from_secs(seconds.min(60)) + Duration::from_millis(rand::random::<u64>() % 1000)
}

#[cfg(test)]
#[test]
fn failed_quality_lookups_wait_longer_up_to_a_minute() {
    for (failures, low) in [(1, 5), (2, 10), (3, 20), (4, 40), (5, 60), (30, 60)] {
        let delay = quality_retry_delay(failures);
        assert!(
            delay >= Duration::from_secs(low) && delay < Duration::from_secs(low + 1),
            "{failures}"
        );
    }
}

pub struct VoiceQuality {
    members: BTreeSet<u64>,
    checked: std::time::Instant,
    bitrate: u32,
}

fn paid_voice(access: Access, subject: u64, members: &BTreeSet<u64>) -> bool {
    access == Access::Premium || access == Access::Plus && members.contains(&subject)
}

/// Restarting the station that is already playing in the same channel picks a
/// new recording, which is a skip. Only Plus or Premium members may do that.
fn restart_is_free_skip(
    access: Access,
    active: bool,
    same_station: bool,
    same_channel: bool,
) -> bool {
    !access.personal() && active && same_station && same_channel
}

#[cfg(test)]
#[test]
fn only_members_without_plus_are_stopped_from_restarting_the_current_station() {
    assert!(restart_is_free_skip(Access::Free, true, true, true));
    assert!(!restart_is_free_skip(Access::Plus, true, true, true));
    assert!(!restart_is_free_skip(Access::Premium, true, true, true));
    assert!(!restart_is_free_skip(
        Access::Unrestricted,
        true,
        true,
        true
    ));
    assert!(!restart_is_free_skip(Access::Free, false, true, true));
    assert!(!restart_is_free_skip(Access::Free, true, false, true));
    assert!(!restart_is_free_skip(Access::Free, true, true, false));
}

/// A person who changes the station keeps the sleep timer that is running.
fn inherited_sleep(
    manual: bool,
    requested: Option<i64>,
    active: bool,
    deadline: i64,
    now: i64,
) -> Option<i64> {
    (manual && requested.is_none() && active && deadline > now).then_some(deadline)
}

#[cfg(test)]
#[test]
fn manual_station_change_keeps_a_future_sleep_timer() {
    let now = 1_000;
    assert_eq!(inherited_sleep(true, None, true, 1_600, now), Some(1_600));
    // No timer, one that ended, and one that was replaced.
    assert_eq!(inherited_sleep(true, None, true, 0, now), None);
    assert_eq!(inherited_sleep(true, None, true, now, now), None);
    assert_eq!(inherited_sleep(true, Some(2_000), true, 1_600, now), None);
    // A stopped session, and an automatic start, which brings its own timer.
    assert_eq!(inherited_sleep(true, None, false, 1_600, now), None);
    assert_eq!(inherited_sleep(false, None, true, 1_600, now), None);
}

fn voice_bitrate(boosted: bool, cap: Option<u32>) -> u32 {
    let target = if boosted { 128_000 } else { 64_000 };
    target.min(cap.unwrap_or(target))
}

#[cfg(test)]
#[test]
fn plus_voice_depends_on_presence_and_respects_the_channel_cap() {
    let members = BTreeSet::from([7]);
    assert!(paid_voice(Access::Plus, 7, &members));
    assert!(!paid_voice(Access::Plus, 9, &members));
    assert!(!paid_voice(Access::Free, 7, &members));
    assert!(paid_voice(Access::Premium, 9, &BTreeSet::new()));
    assert_eq!(voice_bitrate(true, None), 128_000);
    assert_eq!(voice_bitrate(true, Some(96_000)), 96_000);
    assert_eq!(voice_bitrate(false, None), 64_000);
}

#[cfg(test)]
#[tokio::test]
async fn failed_plan_lookups_do_not_count_as_free_voice() {
    let members = BTreeSet::from([5]);
    let guild = GuildId::new(23);
    let down = crate::test_bot(Some(crate::access::Entitlements::unreachable()));
    assert_eq!(down.voice_boost(guild, 1, &members, None).await, None);
    assert_eq!(
        down.voice_boost(guild, 1, &members, Some((5, Access::Premium)))
            .await,
        Some(true)
    );
    let unconfigured = crate::test_bot(None);
    assert_eq!(
        unconfigured.voice_boost(guild, 1, &members, None).await,
        Some(false)
    );
}

/// Reply from `start_session` when an automatic start finds the radio already connected.
pub const ALREADY_CONNECTED: &str = "Music is already connected.";

pub const USER_PLAY_COOLDOWN: Duration = Duration::from_secs(3);
pub const GUILD_PLAY_COOLDOWN: Duration = Duration::from_secs(2);

const VOICE_JOIN_FAILED: &str =
    "Music could not connect to this voice channel. Try again in a moment.";

/// Leaves voice and drops the call. A call that is already gone counts as left.
async fn leave_voice(manager: &songbird::Songbird, guild: GuildId) -> Result<(), Error> {
    match tokio::time::timeout(Duration::from_secs(5), manager.remove(guild)).await {
        Ok(Ok(()) | Err(songbird::error::JoinError::NoCall)) => Ok(()),
        Ok(Err(error)) => Err(error.into()),
        Err(_) => Err("Leaving voice timed out.".into()),
    }
}

/// Songbird keeps the call of a failed join, still set to the channel it never
/// reached. Commands compare members with that channel, so the call is dropped.
async fn join_voice(
    manager: &songbird::Songbird,
    guild: GuildId,
    channel: ChannelId,
) -> Result<Arc<Mutex<Call>>, Error> {
    let error: Error =
        match tokio::time::timeout(Duration::from_secs(15), manager.join(guild, channel)).await {
            Ok(Ok(call)) => return Ok(call),
            Ok(Err(error)) => error.into(),
            Err(_) => "Voice connection timed out.".into(),
        };
    eprintln!("Could not join voice in guild {guild}: {error}");
    if let Err(error) = leave_voice(manager, guild).await {
        eprintln!("Could not leave voice after a failed join in guild {guild}: {error}");
    }
    Err(VOICE_JOIN_FAILED.into())
}

/// Discord does not answer a join to a full channel unless the bot may move members.
fn voice_channel_is_full(
    limit: Option<u32>,
    occupants: usize,
    bot_inside: bool,
    permissions: Permissions,
) -> bool {
    limit.is_some_and(|limit| limit > 0 && occupants >= limit as usize)
        && !bot_inside
        && !permissions.intersects(Permissions::MOVE_MEMBERS | Permissions::ADMINISTRATOR)
}

/// How long servers may take to arrive from Discord after Music starts.
const RECOVERY_WAIT: Duration = Duration::from_secs(60);

/// What to do with a server that was playing before the restart.
#[derive(Debug, PartialEq, Eq)]
enum RecoveryDecision {
    Resume,
    /// Nobody is listening, so the playback must not start at a later restart.
    Clear,
    /// The listeners are not known yet, which does not mean an empty channel.
    Retry,
    /// Auto-join stays saved, for when somebody enters the channel.
    Keep,
}

fn recovery_decision(mode: RadioMode, listeners: Result<usize, &Error>) -> RecoveryDecision {
    match (listeners, mode) {
        (Err(_), _) => RecoveryDecision::Retry,
        (Ok(0), RadioMode::Session) => RecoveryDecision::Clear,
        (Ok(0), RadioMode::AutoJoin) => RecoveryDecision::Keep,
        (Ok(_), _) => RecoveryDecision::Resume,
    }
}

/// Only somebody entering the radio's own channel starts Auto-join.
fn auto_join_entry(entered: Option<ChannelId>, configured: Option<u64>) -> bool {
    entered.is_some_and(|channel| Some(channel.get()) == configured)
}

/// The `/profile` reply when the counted time is given, otherwise the `/privacy` one.
/// Time is counted only while both the member and the server allow it.
fn statistics_reply(privacy: &Privacy, seconds: Option<u64>, server_enabled: bool) -> String {
    let mut reply = match seconds {
        Some(seconds) => format!(
            "Time in this server's call while Music was playing and you were not deafened: {} minutes. Collection: {}. Leaderboard: {}. Use /privacy to opt in, hide or erase.",
            seconds / 60,
            privacy.enabled,
            privacy.visible
        ),
        None => format!(
            "Time-in-call statistics: {}. Leaderboard visibility: {}. Favorites were not changed.",
            privacy.enabled, privacy.visible
        ),
    };
    if privacy.enabled && !server_enabled {
        reply.push_str(" Time tracking is off in this server, so nothing is being counted. A server manager can turn on Allow time tracking in /settings.");
    }
    reply
}

async fn announce_auto_join(http: &Http, channel: ChannelId, message: String) -> Result<(), Error> {
    channel
        .send_message(
            http,
            CreateMessage::new()
                .content(message)
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await?;
    Ok(())
}

/// One lock per server, held while a station starts or stops there. Music can then
/// join or leave voice with `sessions` free for the other servers. Lock order:
/// this lock, `sessions`, the voice call, `settings`.
#[derive(Default)]
pub struct GuildLocks(SyncMutex<HashMap<GuildId, Arc<Mutex<()>>>>);

impl GuildLocks {
    fn of(&self, guild: GuildId) -> Arc<Mutex<()>> {
        let mut locks = self.0.lock().unwrap_or_else(|error| error.into_inner());
        // Nobody holds or waits for a lock that only this map knows.
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        locks.entry(guild).or_default().clone()
    }

    pub async fn lock(&self, guild: GuildId) -> tokio::sync::OwnedMutexGuard<()> {
        self.of(guild).lock_owned().await
    }

    /// `None` while a start or a stop is under way in this server.
    fn try_lock(&self, guild: GuildId) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.of(guild).try_lock_owned().ok()
    }
}

type Sessions = HashMap<GuildId, Arc<Session>>;

/// Whether the server still has the playback of `runtime`. A skip puts another
/// session in the map, but with the same runtime.
fn still_plays(sessions: &Sessions, guild: GuildId, runtime: &Arc<Runtime>) -> bool {
    sessions
        .get(&guild)
        .and_then(|session| session.runtime.as_ref())
        .is_some_and(|current| Arc::ptr_eq(current, runtime))
}

/// Runs a slow step of one server with `sessions` released, then locks it again.
/// The caller holds the server's lock. The last value tells whether the playback
/// of before the step is still there: a skip puts another session in the map, but
/// with the same runtime.
async fn without_sessions<'a, T>(
    sessions: &'a Mutex<Sessions>,
    held: tokio::sync::MutexGuard<'a, Sessions>,
    guild: GuildId,
    step: impl Future<Output = T>,
) -> (tokio::sync::MutexGuard<'a, Sessions>, T, bool) {
    let before = held.get(&guild).cloned();
    drop(held);
    let result = step.await;
    let held = sessions.lock().await;
    let same = match (&before, held.get(&guild)) {
        (None, None) => true,
        (Some(before), Some(now)) => {
            Arc::ptr_eq(before, now)
                || before.runtime.as_ref().is_some_and(|old| {
                    now.runtime
                        .as_ref()
                        .is_some_and(|runtime| Arc::ptr_eq(old, runtime))
                })
        }
        _ => false,
    };
    (held, result, same)
}

/// Throttles /play and /station: starting a session joins voice and posts the
/// player.
#[derive(Default)]
pub struct PlayCooldowns {
    users: HashMap<UserId, std::time::Instant>,
    guilds: HashMap<GuildId, std::time::Instant>,
}

impl PlayCooldowns {
    pub fn begin(
        &mut self,
        guild: GuildId,
        user: UserId,
        now: std::time::Instant,
    ) -> Result<(), Error> {
        self.users
            .retain(|_, at| now.saturating_duration_since(*at) < USER_PLAY_COOLDOWN);
        self.guilds
            .retain(|_, at| now.saturating_duration_since(*at) < GUILD_PLAY_COOLDOWN);
        if self.users.contains_key(&user) {
            return Err("Please wait a few seconds before changing stations again.".into());
        }
        if self.guilds.contains_key(&guild) {
            return Err(
                "Music is already changing stations in this server. Try again shortly.".into(),
            );
        }
        self.users.insert(user, now);
        self.guilds.insert(guild, now);
        Ok(())
    }
}

pub async fn set_timer(
    session: &Session,
    minutes: Option<i64>,
    cancel: bool,
) -> Result<Option<usize>, Error> {
    if cancel && minutes.is_some() {
        return Err("Choose a duration or cancel, not both.".into());
    }
    if minutes.is_some_and(|m| !(1..=720).contains(&m)) {
        return Err("Choose 1 to 720 minutes.".into());
    }
    if !session.active.load(Ordering::SeqCst) {
        return Ok(None);
    }
    let deadline = match (cancel, minutes) {
        (true, _) => 0,
        (false, Some(minutes)) => (chrono::Utc::now().timestamp() + minutes * 60) as usize,
        (false, None) => return Ok(Some(session.sleep_until.load(Ordering::SeqCst))),
    };
    if let Some(runtime) = &session.runtime {
        let store = runtime.settings.lock().await;
        if !session.active.load(Ordering::SeqCst)
            || !store.db.update_active_timer(
                runtime.guild.get(),
                (deadline != 0).then_some(deadline as i64),
            )?
        {
            return Ok(None);
        }
        session.sleep_until.store(deadline, Ordering::SeqCst);
    } else {
        session.sleep_until.store(deadline, Ordering::SeqCst);
    }
    Ok(Some(deadline))
}

pub fn definitions() -> Vec<CreateCommand> {
    let integer = |name, description, min, max| {
        CreateCommandOption::new(CommandOptionType::Integer, name, description)
            .min_int_value(min)
            .max_int_value(max)
    };
    let mut commands = vec![
        CreateCommand::new("volume")
            .description("View or set the playback volume")
            .add_option(integer("level", "Volume from 0 to 100", 0, 100)),
        CreateCommand::new("sleep")
            .description("View, set or cancel the sleep timer")
            .add_option(integer("minutes", "Stop after this many minutes", 1, 720))
            .add_option(CreateCommandOption::new(
                CommandOptionType::Boolean,
                "cancel",
                "Cancel the timer",
            )),
        CreateCommand::new("library")
            .description("View or remove your ratings in this server")
            .add_option(integer("page", "Library page", 1, 10000))
            .add_option(CreateCommandOption::new(
                CommandOptionType::String,
                "remove",
                "Recording ID to remove",
            ))
            .add_option(CreateCommandOption::new(
                CommandOptionType::Boolean,
                "clear",
                "Delete all your ratings in this server",
            )),
        CreateCommand::new("privacy")
            .description("Control your server listening statistics")
            .add_option(CreateCommandOption::new(
                CommandOptionType::Boolean,
                "enabled",
                "Opt in to your time in calls and unnamed server track totals",
            ))
            .add_option(CreateCommandOption::new(
                CommandOptionType::Boolean,
                "visible",
                "Appear on this server leaderboard",
            ))
            .add_option(CreateCommandOption::new(
                CommandOptionType::Boolean,
                "erase",
                "Erase your listening statistics",
            )),
        CreateCommand::new("premium")
            .description("Manage Vozen Premium on this server")
            .default_member_permissions(Permissions::MANAGE_GUILD)
            .add_option(CreateCommandOption::new(
                CommandOptionType::SubCommand,
                "activate",
                "Activate Vozen Premium on this server",
            )),
        CreateCommand::new("radio-mode")
            .description("Choose how Music behaves in empty calls")
            .default_member_permissions(Permissions::MANAGE_GUILD)
            .add_option(
                CreateCommandOption::new(CommandOptionType::String, "mode", "Radio mode")
                    .add_string_choice("Session", "session")
                    .add_string_choice("24/7", "always")
                    .add_string_choice("Auto-join", "auto_join"),
            )
            .add_option(
                CreateCommandOption::new(
                    CommandOptionType::Channel,
                    "channel",
                    "Voice channel for Auto-join",
                )
                .channel_types(vec![ChannelType::Voice]),
            ),
    ];
    for (name, description) in [
        ("like", "Like this recording"),
        ("dislike", "Dislike this recording"),
        ("panel", "Show a fresh player panel"),
        ("profile", "View your time-in-call profile"),
        ("leaderboard", "View this server's opted-in leaderboard"),
        ("settings", "Open this server's Music settings"),
        ("help", "Show Music commands"),
        ("support", "Get Vozen support"),
        ("invite", "Add Vozen Music to a server"),
        ("feedback", "Find where to send feedback"),
    ] {
        commands.push(CreateCommand::new(name).description(description));
    }
    commands
}

pub async fn humans(
    cache: &Cache,
    http: &Http,
    guild: GuildId,
    channel: ChannelId,
    statistics: bool,
) -> Result<BTreeSet<u64>, Error> {
    let states: Vec<_> = {
        let g = cache.guild(guild).ok_or("The server is still loading.")?;
        g.voice_states
            .iter()
            .filter(|(_, s)| {
                s.channel_id == Some(channel) && (!statistics || !(s.deaf || s.self_deaf))
            })
            .map(|(u, state)| {
                (
                    *u,
                    state
                        .member
                        .as_ref()
                        .map(|m| m.user.bot)
                        .or_else(|| g.members.get(u).map(|m| m.user.bot)),
                )
            })
            .collect()
    };
    let mut result = BTreeSet::new();
    for (user, member_bot) in states {
        let known = member_bot.or_else(|| cache.user(user).map(|u| u.bot));
        let bot = match known {
            Some(b) => b,
            None => guild.member(http, user).await?.user.bot,
        };
        if !bot {
            result.insert(user.get());
        }
    }
    Ok(result)
}

impl Runtime {
    fn voice_is_lost(&self) -> bool {
        self.recovery
            .lock()
            .is_ok_and(|recovery| recovery.is_lost(std::time::Instant::now()))
    }

    fn is_recovering(&self) -> bool {
        self.recovery
            .lock()
            .is_ok_and(|recovery| recovery.is_pending())
    }

    pub async fn allows_recording(&self, id: &str) -> Result<bool, Error> {
        let people = humans(&self.cache, &self.http, self.guild, self.channel, false).await?;
        let ratings = self
            .settings
            .lock()
            .await
            .db
            .ratings(self.guild.get(), &people)?;
        Ok(!ratings.values().any(|r| r.get(id) == Some(&-1)))
    }

    pub async fn next(&self, catalog: &Catalog, session: &Session) -> Result<Option<usize>, Error> {
        let people = humans(&self.cache, &self.http, self.guild, self.channel, false).await?;
        let ratings = self
            .settings
            .lock()
            .await
            .db
            .ratings(self.guild.get(), &people)?;
        let tracks = &catalog.stations[session.station].tracks;
        let ids: Vec<_> = tracks.iter().map(|t| t.id.clone()).collect();
        let current = session.current.load(Ordering::SeqCst);
        let eligible = vozen_music::expansion::candidates(
            &ids,
            &ratings,
            tracks.get(current).map(|t| t.id.as_str()),
            catalog.stations[session.station].id == "my",
            session.turn.load(Ordering::SeqCst),
        );
        if eligible.is_empty() {
            return Ok(None);
        }
        let recent: Vec<_> = session
            .recent()?
            .into_iter()
            .filter_map(|index| ids.get(index).cloned())
            .collect();
        let eligible = vozen_music::expansion::without_recent(eligible, &recent);
        let total: f64 = eligible.iter().map(|(_, w)| w).sum();
        let mut draw = rand::random::<f64>() * total;
        for (id, weight) in &eligible {
            draw -= weight;
            if draw <= 0.0 {
                return Ok(ids.iter().position(|t| t == id));
            }
        }
        Ok(ids
            .iter()
            .position(|t| t == &eligible[eligible.len() - 1].0))
    }
    pub async fn persist(
        &self,
        catalog: &Catalog,
        session: &Session,
        active: bool,
    ) -> Result<(), Error> {
        self.settings
            .lock()
            .await
            .db
            .intent(&self.playback_intent(catalog, session, active))
    }

    fn playback_intent(
        &self,
        catalog: &Catalog,
        session: &Session,
        active: bool,
    ) -> PlaybackIntent {
        PlaybackIntent {
            guild: self.guild.get(),
            channel: self.channel.get(),
            text_channel: self.text.get(),
            station: catalog.stations[session.station].id.clone(),
            track: catalog.stations[session.station].tracks[session.current.load(Ordering::SeqCst)]
                .id
                .clone(),
            active,
            sleep_until: match session.sleep_until.load(Ordering::SeqCst) {
                0 => None,
                v => Some(v as i64),
            },
        }
    }
}

impl Bot {
    /// `None` means a plan lookup failed and no paid member was confirmed, so
    /// callers keep the current voice quality instead of treating it as Free.
    async fn voice_boost(
        &self,
        guild: GuildId,
        bot_id: u64,
        members: &BTreeSet<u64>,
        known: Option<(u64, Access)>,
    ) -> Option<bool> {
        if known.is_some_and(|(subject, access)| paid_voice(access, subject, members)) {
            return Some(true);
        }
        let Some(client) = &self.entitlements else {
            return Some(false);
        };
        tokio::time::timeout(Duration::from_secs(4), async {
            let subjects = members
                .iter()
                .copied()
                .chain(members.is_empty().then_some(bot_id))
                .filter(|subject| known.is_none_or(|(id, _)| id != *subject));
            let mut pending = tokio::task::JoinSet::new();
            let mut complete = true;
            let mut paid = |result| match result {
                Ok((id, Ok(access))) => paid_voice(access, id, members),
                Ok((_, Err(error))) => {
                    crate::access::log_lookup_failure("plan", &error);
                    complete = false;
                    false
                }
                _ => {
                    complete = false;
                    false
                }
            };
            for subject in subjects {
                let client = client.clone();
                pending.spawn(async move { (subject, client.resolve(subject, guild.get()).await) });
                if pending.len() == 8
                    && let Some(result) = pending.join_next().await
                    && paid(result)
                {
                    return Some(true);
                }
            }
            while let Some(result) = pending.join_next().await {
                if paid(result) {
                    return Some(true);
                }
            }
            complete.then_some(false)
        })
        .await
        .ok()
        .flatten()
    }

    fn refresh_voice_quality(&self, runtime: &Arc<Runtime>, members: BTreeSet<u64>) {
        if runtime
            .quality_retry
            .lock()
            .is_ok_and(|retry| retry.after.is_some_and(|at| at > std::time::Instant::now()))
        {
            return;
        }
        let Ok(mut quality) = runtime.quality.clone().try_lock_owned() else {
            return;
        };
        if quality.as_ref().is_some_and(|last| {
            last.members == members && last.checked.elapsed() < Duration::from_secs(30)
        }) {
            return;
        }
        let bot = self.clone();
        let runtime = runtime.clone();
        tokio::spawn(async move {
            let bot_id = runtime.cache.current_user().id.get();
            let Some(boosted) = bot.voice_boost(runtime.guild, bot_id, &members, None).await else {
                // A failed lookup must not downgrade paid audio; retry after a growing pause.
                if let Ok(mut retry) = runtime.quality_retry.lock() {
                    retry.failures = retry.failures.saturating_add(1);
                    retry.after =
                        Some(std::time::Instant::now() + quality_retry_delay(retry.failures));
                }
                return;
            };
            if let Ok(mut retry) = runtime.quality_retry.lock() {
                *retry = QualityRetry::default();
            }
            let cap = runtime.cache.guild(runtime.guild).and_then(|g| {
                g.channels
                    .get(&runtime.channel)
                    .and_then(|channel| channel.bitrate)
            });
            let bitrate = voice_bitrate(boosted, cap);
            if quality.as_ref().is_none_or(|last| last.bitrate != bitrate) {
                let sessions = bot.sessions.lock().await;
                if !sessions.get(&runtime.guild).is_some_and(|s| {
                    s.active.load(Ordering::SeqCst)
                        && s.runtime.as_ref().is_some_and(|r| Arc::ptr_eq(r, &runtime))
                }) {
                    return;
                }
                let Some(call) = runtime.voice.upgrade().and_then(|v| v.get(runtime.guild)) else {
                    return;
                };
                let mut call = call.lock().await;
                if !call
                    .current_channel()
                    .is_some_and(|id| id.0.get() == runtime.channel.get())
                {
                    return;
                }
                call.set_bitrate(songbird::driver::Bitrate::Bits(bitrate as i32));
            }
            *quality = Some(VoiceQuality {
                members,
                checked: std::time::Instant::now(),
                bitrate,
            });
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn start_session(
        &self,
        ctx: &Context,
        guild: GuildId,
        channel: ChannelId,
        text: ChannelId,
        station: usize,
        control: u64,
        restore: Option<&str>,
        sleep: Option<i64>,
        actor: Option<(u64, Option<Access>)>,
        // The playback whose voice connection this start brings back.
        recovering: Option<&Arc<Runtime>>,
    ) -> Result<String, Error> {
        if self.guild.is_some_and(|g| g != guild) {
            return Err("This version is limited to the development server.".into());
        }
        let bot_id = ctx.cache.current_user().id.get();
        let known = match actor {
            Some((_, access)) => access,
            None => self.automatic_access(bot_id, guild.get()).await,
        };
        // A start with an unknown plan keeps the server's saved station and
        // volume, but gets no paid audio until a lookup succeeds.
        let keep_saved = known.is_none();
        let access = known.unwrap_or(crate::access::Access::Free);
        let (members, boost) = if self.entitlements.is_some() {
            let members = humans(&ctx.cache, &ctx.http, guild, channel, false).await?;
            let resolved = match actor {
                Some((user, plan)) => plan.map(|plan| (user, plan)),
                None => Some((bot_id, access)),
            };
            let boost = self.voice_boost(guild, bot_id, &members, resolved).await;
            (members, boost)
        } else {
            (BTreeSet::new(), Some(false))
        };
        let boosted = boost.unwrap_or(false);
        let queued_at = std::time::Instant::now();
        let _slot = if self.entitlements.is_some() {
            Some(self.playback_queue.acquire(boosted).await?)
        } else {
            None
        };
        // Measured before joining voice, which can take up to 15 s.
        let fresh = queued_at.elapsed() < Duration::from_secs(1);
        if queued_at.elapsed() >= Duration::from_secs(1) {
            let current = match actor {
                Some((user, _)) => self.music_access(user, guild.get()).await.ok(),
                None => self.automatic_access(bot_id, guild.get()).await,
            };
            if known.is_some() && current.is_some() && current != known {
                return Err("Music plan access changed while waiting. Try again.".into());
            }
        }
        // Automatic starts on a server without Premium continue the last ordinary
        // station instead of My Station, as /play does.
        let station = if actor.is_none()
            && !keep_saved
            && !access.shared()
            && self.catalog.stations[station].id == "my"
        {
            let last = self
                .settings
                .lock()
                .await
                .db
                .last_playback_station(guild.get())?
                .filter(|id| id != "my");
            let id = last.as_deref().unwrap_or("lofi");
            self.catalog
                .stations
                .iter()
                .position(|s| s.id == id)
                .unwrap_or(station)
        } else {
            station
        };
        let station_id = &self.catalog.stations[station].id;
        crate::access::check_station(station_id, known, actor.is_some())?;
        let cfg = self.settings.lock().await.db.settings(guild.get())?;
        if !cfg.voice_rules.permits(channel.get())
            || !self.message_channel_allowed(ctx, guild, &cfg, text)
            || cfg.voice_channel.is_some_and(|id| id != channel.get())
        {
            return Err("This channel is not allowed by the server's Music settings.".into());
        }
        let channel_bitrate = {
            let server = ctx
                .cache
                .guild(guild)
                .ok_or("The server is still loading.")?;
            let c = server
                .channels
                .get(&channel)
                .ok_or("Voice channel unavailable.")?;
            if c.kind != ChannelType::Voice {
                return Err("Choose a standard voice channel.".into());
            }
            #[allow(deprecated)]
            let permissions = c.permissions_for_user(&ctx.cache, ctx.cache.current_user().id)?;
            if !permissions
                .contains(Permissions::VIEW_CHANNEL | Permissions::CONNECT | Permissions::SPEAK)
            {
                return Err("Music needs View Channel, Connect and Speak.".into());
            }
            let occupants = server
                .voice_states
                .values()
                .filter(|state| state.channel_id == Some(channel))
                .count();
            let bot_inside = server
                .voice_states
                .get(&UserId::new(bot_id))
                .is_some_and(|state| state.channel_id == Some(channel));
            if voice_channel_is_full(c.user_limit, occupants, bot_inside, permissions) {
                return Err("This voice channel is full.".into());
            }
            c.bitrate
        };
        let bitrate = voice_bitrate(boosted, channel_bitrate);
        let manager = songbird::get(ctx)
            .await
            .ok_or("Voice service unavailable.")?;
        let _starting = self.guild_locks.lock(guild).await;
        let sessions = self.sessions.lock().await;
        if let Some((user, _)) = actor {
            let in_channel = ctx.cache.guild(guild).is_some_and(|server| {
                server
                    .voice_states
                    .get(&UserId::new(user))
                    .and_then(|state| state.channel_id)
                    == Some(channel)
            });
            if !in_channel {
                return Err("Join the voice channel before selecting a station.".into());
            }
            if let Some(call) = manager.get(guild)
                && call
                    .lock()
                    .await
                    .current_channel()
                    .is_some_and(|id| id.0.get() != channel.get())
            {
                return Err(
                    "Join the same voice channel as Vozen Music to control the station.".into(),
                );
            }
        }
        if actor.is_some()
            && let Some(current) = sessions.get(&guild)
        {
            let lost = current.runtime.as_ref().is_some_and(|r| r.voice_is_lost());
            let same_channel = !lost
                && match manager.get(guild) {
                    Some(call) => call
                        .lock()
                        .await
                        .current_channel()
                        .is_some_and(|id| id.0.get() == channel.get()),
                    None => false,
                };
            if restart_is_free_skip(
                access,
                current.active.load(Ordering::SeqCst),
                current.station == station,
                same_channel,
            ) {
                let name = &self.catalog.stations[station].name;
                return Ok(if current.paused.load(Ordering::SeqCst) {
                    format!("{name} is paused here. Use /resume to continue.")
                } else if keep_saved {
                    return Err(crate::access::PLAN_UNAVAILABLE.into());
                } else {
                    format!(
                        "{name} is already playing here. Skipping needs Vozen Plus or an active Vozen Premium server."
                    )
                });
            }
        }
        if actor.is_none()
            && sessions
                .get(&guild)
                .is_some_and(|s| s.active.load(Ordering::SeqCst))
            && let Some(call) = manager.get(guild)
            && call.lock().await.current_channel().is_some()
        {
            return Ok(ALREADY_CONNECTED.into());
        }
        // Somebody may have used /stop since the attempt to reconnect began.
        if recovering.is_some_and(|runtime| !still_plays(&sessions, guild, runtime)) {
            return Err("Playback changed while Music was connecting. Try again.".into());
        }
        let selection = if let Some((user, _)) = actor
            && access != crate::access::Access::Unrestricted
        {
            self.playback_queue
                .check_station_cooldown(guild.get(), user, access)?;
            let day = chrono::Utc::now().timestamp().div_euclid(86_400);
            let changes = self.settings.lock().await.db.station_changes(
                guild.get(),
                station_id,
                day,
                crate::access::counts_station_change(known),
            )?;
            Some((day, changes, user))
        } else {
            None
        };
        // A start that fails leaves the call alone only if a session plays on it.
        let in_use = sessions.contains_key(&guild)
            && match manager.get(guild) {
                Some(call) => call.lock().await.current_channel().is_some(),
                None => false,
            };
        let join = join_voice(&manager, guild, channel);
        let (mut sessions, call, same) =
            without_sessions(&self.sessions, sessions, guild, join).await;
        let call = call?;
        if !same {
            if !sessions.contains_key(&guild) {
                drop(sessions);
                let _ = manager.remove(guild).await;
            }
            return Err("Playback changed while Music was connecting. Try again.".into());
        }
        // Settings and the timer can change while Music joins.
        let cfg = self
            .settings
            .lock()
            .await
            .db
            .settings(guild.get())
            .unwrap_or(cfg);
        let sleep = match sessions.get(&guild) {
            // An automatic start continues the session it replaces.
            Some(old) if actor.is_none() => {
                let deadline = old.sleep_until.load(Ordering::SeqCst);
                (deadline > 0).then_some(deadline as i64)
            }
            _ => sleep,
        };
        // Shared with the session being replaced, which keeps the call if this fails.
        let recovery = sessions
            .get(&guild)
            .and_then(|old| old.runtime.as_ref())
            .map(|r| r.recovery.clone())
            .unwrap_or_default();
        watch_voice(&mut *call.lock().await, &recovery);
        // Getting the connection back must not resume what somebody paused.
        let paused = actor.is_none()
            && sessions
                .get(&guild)
                .is_some_and(|old| old.paused.load(Ordering::SeqCst));
        let kept_timer = sessions.get(&guild).and_then(|old| {
            inherited_sleep(
                actor.is_some(),
                sleep,
                old.active.load(Ordering::SeqCst),
                old.sleep_until.load(Ordering::SeqCst) as i64,
                chrono::Utc::now().timestamp(),
            )
        });
        let mut s = Session::new(station, 0, control, cfg.skip, None);
        s.paused.store(paused, Ordering::SeqCst);
        s.volume.store(
            if access.shared() || keep_saved {
                cfg.volume as usize
            } else {
                100
            },
            Ordering::SeqCst,
        );
        s.tips.store(cfg.tips, Ordering::SeqCst);
        s.sleep_until.store(
            sleep.or(kept_timer).unwrap_or(0).max(0) as usize,
            Ordering::SeqCst,
        );
        s.runtime = Some(Arc::new(Runtime {
            guild,
            channel,
            text,
            cache: ctx.cache.clone(),
            http: ctx.http.clone(),
            settings: self.settings.clone(),
            voice: Arc::downgrade(&manager),
            quality: Arc::new(Mutex::new((boost.is_some() && fresh).then_some(
                VoiceQuality {
                    members,
                    checked: queued_at,
                    bitrate,
                },
            ))),
            quality_retry: Arc::default(),
            recovery,
        }));
        let restored = restore.and_then(|id| {
            self.catalog.stations[station]
                .tracks
                .iter()
                .position(|t| t.id == id)
        });
        let index = match restored {
            Some(index) => Some(index),
            // New starts, and restores whose recording left the station, pick fresh.
            None => match s.runtime.as_ref().unwrap().next(&self.catalog, &s).await {
                Ok(index) => index,
                Err(error) => {
                    if !in_use {
                        drop(sessions);
                        let _ = manager.remove(guild).await;
                    }
                    return Err(error);
                }
            },
        };
        let Some(index) = index else {
            drop(sessions);
            let _ = manager.remove(guild).await;
            return Err(
                "No recordings match the listeners' preferences. Change ratings and use /play."
                    .into(),
            );
        };
        s.current.store(index, Ordering::SeqCst);
        if cfg.announcements {
            match player::post(ctx, &self.catalog, &s).await {
                Ok(panel) => *s.panel.lock().map_err(|_| "Panel unavailable.")? = Some(panel),
                Err(e) => {
                    if !in_use {
                        drop(sessions);
                        let _ = manager.remove(guild).await;
                    }
                    return Err(e);
                }
            }
        }
        let s = Arc::new(s);
        let intent = s
            .runtime
            .as_ref()
            .unwrap()
            .playback_intent(&self.catalog, &s, true);
        let recorded = self
            .settings
            .lock()
            .await
            .db
            .start_playback(&intent, selection.map(|(day, changes, _)| (day, changes)));
        if let Err(error) = recorded {
            s.active.store(false, Ordering::SeqCst);
            player::refresh(&ctx.http, &self.catalog, &s, true).await;
            if !in_use {
                drop(sessions);
                let _ = manager.remove(guild).await;
            }
            return Err(error);
        }
        let old = sessions.remove(&guild);
        if let Some(old) = &old {
            old.active.store(false, Ordering::SeqCst);
        }
        let mut locked = call.lock().await;
        if access != crate::access::Access::Unrestricted {
            locked.set_bitrate(songbird::driver::Bitrate::Bits(bitrate as i32));
        }
        play_track(
            &mut locked,
            Advance {
                call: Arc::downgrade(&call),
                catalog: self.catalog.clone(),
                session: s.clone(),
                http: ctx.http.clone(),
                text_channel: text,
                generation: 0,
            },
            index,
        )?;
        if paused
            && let Ok(handle) = s.handle.lock()
            && let Some(handle) = handle.as_ref()
        {
            let _ = handle.pause();
        }
        sessions.insert(guild, s);
        if let Some((_, _, user)) = selection {
            self.playback_queue.mark_station_command(guild.get(), user);
        }
        drop(locked);
        drop(sessions);
        if let Some(old) = old {
            player::refresh(&ctx.http, &self.catalog, &old, true).await;
        }
        Ok(format!(
            "Station selected: {}.{}{}",
            self.catalog.stations[station].name,
            if cfg.announcements {
                format!(" Player controls are in <#{channel}>.")
            } else {
                String::new()
            },
            kept_timer
                .map(|deadline| format!(" Sleep timer still ends <t:{deadline}:R>."))
                .unwrap_or_default()
        ))
    }

    pub async fn stop_session(&self, ctx: &Context, guild: GuildId) -> Result<(), Error> {
        let _stopping = self.guild_locks.lock(guild).await;
        let sessions = self.sessions.lock().await;
        self.stop_locked_session(ctx, guild, sessions).await
    }

    /// Stops the session that an automatic check judged. A start or a stop under
    /// way makes that check outdated, so the next pass looks again.
    async fn stop_checked_session(
        &self,
        ctx: &Context,
        guild: GuildId,
        checked: &Arc<Session>,
    ) -> Result<(), Error> {
        let Some(_stopping) = self.guild_locks.try_lock(guild) else {
            return Ok(());
        };
        let sessions = self.sessions.lock().await;
        if !sessions
            .get(&guild)
            .is_some_and(|session| Arc::ptr_eq(session, checked))
        {
            return Ok(());
        }
        self.stop_locked_session(ctx, guild, sessions).await
    }

    /// The caller holds the server's lock.
    pub async fn stop_locked_session(
        &self,
        ctx: &Context,
        guild: GuildId,
        sessions: tokio::sync::MutexGuard<'_, Sessions>,
    ) -> Result<(), Error> {
        let mut persistence = Ok(());
        if let Some(s) = sessions.get(&guild) {
            if let Some(r) = &s.runtime {
                persistence = r.persist(&self.catalog, s, false).await;
            }
            s.active.store(false, Ordering::SeqCst);
            player::refresh(&ctx.http, &self.catalog, s, true).await;
        }
        let leave = async {
            match songbird::get(ctx).await {
                Some(manager) => leave_voice(&manager, guild).await,
                None => Ok(()),
            }
        };
        let (mut sessions, left, same) =
            without_sessions(&self.sessions, sessions, guild, leave).await;
        left?;
        let old = if same { sessions.remove(&guild) } else { None };
        drop(sessions);
        if let Some(s) = old {
            player::refresh(&ctx.http, &self.catalog, &s, true).await;
        }
        persistence
    }

    /// One pass of looking after a session's voice connection.
    async fn keep_voice(
        &self,
        ctx: &Context,
        guild: GuildId,
        runtime: &Arc<Runtime>,
        mode: RadioMode,
        members: BTreeSet<u64>,
    ) -> Result<(), Error> {
        let manager = songbird::get(ctx)
            .await
            .ok_or("Voice service unavailable.")?;
        // A call that is still joining looks connected.
        let Some(server) = self.guild_locks.try_lock(guild) else {
            return Ok(());
        };
        let sessions = self.sessions.lock().await;
        // After a newer start, the connection belongs to another runtime.
        let Some(session) = sessions
            .get(&guild)
            .filter(|s| s.runtime.as_ref().is_some_and(|r| Arc::ptr_eq(r, runtime)))
            .cloned()
        else {
            return Ok(());
        };
        let call = match manager.get(guild) {
            Some(call) => Some(call.lock().await.current_channel().is_some()),
            None => None,
        };
        let listed = listed_channel(ctx, guild).is_some();
        let step = runtime
            .recovery
            .lock()
            .map_err(|_| "Voice state unavailable.")?
            .step(mode, call, listed, std::time::Instant::now());
        match step {
            VoiceStep::Connected => {
                if self.entitlements.is_some() {
                    self.refresh_voice_quality(runtime, members);
                }
            }
            VoiceStep::Wait => {}
            VoiceStep::Leave => {
                eprintln!("Music lost its voice connection in guild {guild}. Reconnecting.");
                drop(sessions);
                leave_voice(&manager, guild).await?;
            }
            VoiceStep::Rejoin => {
                drop(sessions);
                // start_session takes it itself.
                drop(server);
                let track = &self.catalog.stations[session.station].tracks
                    [session.current.load(Ordering::SeqCst)]
                .id;
                let deadline = session.sleep_until.load(Ordering::SeqCst);
                self.start_session(
                    ctx,
                    guild,
                    runtime.channel,
                    runtime.text,
                    session.station,
                    rand::random::<u64>().max(1),
                    Some(track),
                    (deadline > 0).then_some(deadline as i64),
                    None,
                    Some(runtime),
                )
                .await?;
            }
            VoiceStep::Removed => self.stop_locked_session(ctx, guild, sessions).await?,
            VoiceStep::GiveUp => {
                eprintln!("Music could not reconnect to voice in guild {guild}. Session stopped.");
                self.stop_locked_session(ctx, guild, sessions).await?;
            }
        }
        Ok(())
    }

    /// `entered` is the channel that a person has just entered, if any.
    pub async fn reconcile(
        &self,
        ctx: &Context,
        guild: GuildId,
        entered: Option<ChannelId>,
    ) -> Result<(), Error> {
        let cfg = self.settings.lock().await.db.settings(guild.get())?;
        let active = self.sessions.lock().await.get(&guild).cloned();
        if let Some(s) = active {
            if let Some(r) = &s.runtime {
                if listed_channel(ctx, guild).is_some_and(|channel| channel != r.channel) {
                    self.stop_checked_session(ctx, guild, &s).await?;
                    return Ok(());
                }
                let deadline = s.sleep_until.load(Ordering::SeqCst);
                let members = humans(&ctx.cache, &ctx.http, guild, r.channel, false).await?;
                if deadline > 0 && deadline <= chrono::Utc::now().timestamp() as usize
                    || cfg.radio_mode != RadioMode::Always && members.is_empty()
                    || !cfg.voice_rules.permits(r.channel.get())
                    || cfg.voice_channel.is_some_and(|c| c != r.channel.get())
                {
                    self.stop_checked_session(ctx, guild, &s).await?;
                } else {
                    self.keep_voice(ctx, guild, r, cfg.radio_mode, members)
                        .await?;
                }
            }
        } else if cfg.radio_mode == RadioMode::AutoJoin
            && auto_join_entry(entered, cfg.voice_channel)
        {
            let channel = ChannelId::new(
                cfg.voice_channel
                    .ok_or("Auto-join needs a voice channel.")?,
            );
            if !humans(&ctx.cache, &ctx.http, guild, channel, false)
                .await?
                .is_empty()
            {
                let text = cfg
                    .announcement_channel
                    .ok_or("Choose an announcement channel before enabling Auto-join.")?;
                let station = self
                    .catalog
                    .stations
                    .iter()
                    .position(|s| s.id == cfg.default_station)
                    .ok_or("Default station unavailable.")?;
                let message = self
                    .start_session(
                        ctx,
                        guild,
                        channel,
                        ChannelId::new(text),
                        station,
                        rand::random::<u64>().max(1),
                        None,
                        None,
                        None,
                        None,
                    )
                    .await?;
                if message != ALREADY_CONNECTED {
                    announce_auto_join(&ctx.http, ChannelId::new(text), message).await?;
                }
            }
        }
        Ok(())
    }

    /// Brings back what was playing before the restart. Discord sends the servers
    /// one by one after Ready, so those that are still loading are tried again.
    async fn recover_playback(&self, ctx: &Context, present: &BTreeSet<u64>) {
        let (intents, servers) = {
            let store = self.settings.lock().await;
            (store.db.intents(), store.db.servers())
        };
        let intents = intents
            .inspect_err(|error| eprintln!("Could not read the saved playbacks: {error}"))
            .unwrap_or_default();
        let servers = servers
            .inspect_err(|error| eprintln!("Could not list the configured servers: {error}"))
            .unwrap_or_default();
        let mut pending = Vec::new();
        for intent in intents.iter().filter(|i| i.active) {
            if present.contains(&intent.guild) {
                pending.push(GuildId::new(intent.guild));
            } else {
                eprintln!(
                    "Music did not resume in guild {}: Music left this server.",
                    intent.guild
                );
            }
        }
        pending.extend(
            servers
                .into_iter()
                .filter(|guild| {
                    present.contains(guild) && !intents.iter().any(|i| i.guild == *guild)
                })
                .map(GuildId::new),
        );
        let deadline = std::time::Instant::now() + RECOVERY_WAIT;
        while !pending.is_empty() {
            // Read before the pass, so each server left gets one try after the wait.
            let last = std::time::Instant::now() >= deadline;
            let mut waiting = Vec::new();
            for guild in pending {
                match self.recover_server(ctx, guild).await {
                    Ok(None) => {}
                    Ok(Some(_)) if !last => waiting.push(guild),
                    Ok(Some(reason)) | Err(reason) => {
                        eprintln!("Music did not resume in guild {guild}: {reason}");
                    }
                }
            }
            pending = waiting;
            if !pending.is_empty() {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }

    /// One try at one server. `Ok(Some(reason))` means it is still loading.
    async fn recover_server(&self, ctx: &Context, guild: GuildId) -> Result<Option<Error>, Error> {
        // The saved playback is read on every try: people may have used /play or
        // /stop while the server was loading.
        if self.sessions.lock().await.contains_key(&guild) {
            return Ok(None);
        }
        let (intent, cfg) = {
            let store = self.settings.lock().await;
            (
                store.db.playback(guild.get())?,
                store.db.settings(guild.get())?,
            )
        };
        let Some(intent) = intent else {
            let configured = cfg
                .voice_channel
                .filter(|_| cfg.radio_mode == RadioMode::AutoJoin)
                .map(ChannelId::new);
            if let Some(channel) = configured {
                if let Err(error) = humans(&ctx.cache, &ctx.http, guild, channel, false).await {
                    return Ok(Some(error));
                }
                // People already in the Auto-join channel count as entering it.
                self.reconcile(ctx, guild, Some(channel)).await?;
            }
            return Ok(None);
        };
        if !intent.active {
            return Ok(None);
        }
        if intent
            .sleep_until
            .is_some_and(|t| t <= chrono::Utc::now().timestamp())
        {
            self.end_saved_playback(guild, intent).await?;
            return Err("The sleep timer has ended.".into());
        }
        let channel = ChannelId::new(intent.channel);
        let listeners = humans(&ctx.cache, &ctx.http, guild, channel, false)
            .await
            .map(|people| people.len());
        let decision = recovery_decision(cfg.radio_mode, listeners.as_ref().copied());
        match decision {
            RecoveryDecision::Resume => {}
            RecoveryDecision::Clear => {
                self.end_saved_playback(guild, intent).await?;
                return Err("Nobody was in the voice channel.".into());
            }
            RecoveryDecision::Keep => return Err("Nobody was in the Auto-join channel.".into()),
            RecoveryDecision::Retry => return Ok(listeners.err()),
        }
        let station = self
            .catalog
            .stations
            .iter()
            .position(|s| s.id == intent.station)
            .ok_or("The saved station is no longer in the catalog.")?;
        for attempt in 1..=3 {
            match self
                .start_session(
                    ctx,
                    guild,
                    channel,
                    ChannelId::new(intent.text_channel),
                    station,
                    rand::random::<u64>().max(1),
                    Some(&intent.track),
                    intent.sleep_until,
                    None,
                    None,
                )
                .await
            {
                Ok(_) => break,
                Err(error) => {
                    eprintln!("Music recovery attempt {attempt} failed for guild {guild}: {error}")
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Ok(None)
    }

    /// Saves that nothing plays in this server, unless somebody has just started
    /// a station: starting one saves it under the same lock.
    async fn end_saved_playback(
        &self,
        guild: GuildId,
        intent: PlaybackIntent,
    ) -> Result<(), Error> {
        let sessions = self.sessions.lock().await;
        if sessions.contains_key(&guild) {
            return Ok(());
        }
        self.settings.lock().await.db.intent(&PlaybackIntent {
            active: false,
            ..intent
        })
    }

    /// `present` holds the servers that Ready listed.
    pub async fn start_background(&self, ctx: Context, present: BTreeSet<u64>) {
        if self.background.swap(true, Ordering::SeqCst) {
            return;
        }
        // Started after Ready, when the cache lists every server Music is in.
        self.start_retention(ctx.cache.clone());
        let (bot, recovery) = (self.clone(), ctx.clone());
        // On its own, because one server in an outage keeps it waiting for a minute.
        tokio::spawn(async move { bot.recover_playback(&recovery, &present).await });
        let bot = self.clone();
        tokio::spawn(async move {
            let mut last = std::time::Instant::now();
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let elapsed = last.elapsed().as_secs();
                if elapsed == 0 {
                    continue;
                }
                // Carry the fraction over so slow passes do not lose listening time.
                last += Duration::from_secs(elapsed);
                let active: Vec<_> = bot
                    .sessions
                    .lock()
                    .await
                    .iter()
                    .map(|(g, s)| (*g, s.clone()))
                    .collect();
                for (guild, s) in active {
                    if let Err(e) = bot.reconcile(&ctx, guild, None).await {
                        eprintln!("Could not reconcile Music: {e}");
                    }
                    if !s.active.load(Ordering::SeqCst) || s.paused.load(Ordering::SeqCst) {
                        continue;
                    }
                    let Some(r) = &s.runtime else {
                        continue;
                    };
                    if r.is_recovering() {
                        continue;
                    }
                    let generation = s.generation.load(Ordering::SeqCst);
                    let index = s.current.load(Ordering::SeqCst);
                    let enabled = bot
                        .settings
                        .lock()
                        .await
                        .db
                        .settings(guild.get())
                        .map(|s| s.statistics)
                        .unwrap_or(false);
                    if enabled
                        && let Ok(people) =
                            humans(&ctx.cache, &ctx.http, guild, r.channel, true).await
                    {
                        let mut store = bot.settings.lock().await;
                        if !s.active.load(Ordering::SeqCst)
                            || s.paused.load(Ordering::SeqCst)
                            || generation != s.generation.load(Ordering::SeqCst)
                            || index != s.current.load(Ordering::SeqCst)
                            || !store
                                .db
                                .settings(guild.get())
                                .is_ok_and(|settings| settings.statistics)
                        {
                            continue;
                        }
                        let track = &bot.catalog.stations[s.station].tracks[index];
                        if let Err(e) =
                            store
                                .db
                                .record_listening(guild.get(), &track.id, &people, elapsed)
                        {
                            eprintln!("Could not save time-in-call: {e}");
                        }
                    }
                }
            }
        });
    }

    pub async fn authorize(
        &self,
        ctx: &Context,
        guild: GuildId,
        member: &Member,
        text: ChannelId,
        control: bool,
    ) -> Result<ServerSettings, Error> {
        let settings = self.settings.lock().await.db.settings(guild.get())?;
        let manager = self.member_flags(ctx, guild, member)?.0;
        if !self.message_channel_allowed(ctx, guild, &settings, text) {
            return Err("Music is not allowed in this channel.".into());
        }
        if control
            && (member.user.bot
                || !settings.permits_control(
                    manager,
                    &member.roles.iter().map(|r| r.get()).collect::<Vec<_>>(),
                ))
        {
            return Err("Only DJs or server managers can use these playback controls.".into());
        }
        Ok(settings)
    }

    fn message_channel_allowed(
        &self,
        ctx: &Context,
        guild: GuildId,
        settings: &ServerSettings,
        channel: ChannelId,
    ) -> bool {
        let voice = ctx
            .cache
            .guild(guild)
            .and_then(|g| {
                g.channels
                    .get(&channel)
                    .map(|c| c.kind == ChannelType::Voice)
            })
            .unwrap_or(false);
        settings.permits_message_channel(channel.get(), voice)
    }

    pub async fn extra_command(
        &self,
        ctx: &Context,
        command: &CommandInteraction,
    ) -> Result<Option<String>, Error> {
        let g = command.guild_id.ok_or("Use Music in a server.")?;
        let u = command.user.id.get();
        let option = |name: &str| {
            command
                .data
                .options
                .iter()
                .find(|o| o.name == name)
                .map(|o| &o.value)
        };
        let name = command.data.name.as_str();

        let simple = match name {
            "help" => Some(
                "Start with /play. Playback: /station, /pause, /resume, /skip, /stop, /volume, /sleep and /panel. Preferences: /like, /dislike and /library. Managers: /settings, /radio-mode, /skip-settings and /premium activate. Privacy: /profile, /leaderboard and /privacy. Listening to curated stations is free. Some features depend on your Vozen plan. Compare Free, Plus and Premium at https://vozen.org/premium.",
            ),
            "support" | "feedback" => Some(
                "Vozen support and feedback: https://discord.gg/4kYw2WUbNN. No feedback was sent by this command.",
            ),
            _ => None,
        };
        if let Some(text) = simple {
            return Ok(Some(text.into()));
        }
        if name == "invite" {
            let application = ctx
                .http
                .application_id()
                .ok_or("Application unavailable.")?;
            return Ok(Some(format!(
                "https://discord.com/oauth2/authorize?client_id={application}&scope=bot%20applications.commands&permissions=3197952"
            )));
        }
        if name == "settings" {
            return Ok(Some(format!(
                "Open Music settings: https://api.vozen.org/music/{g}"
            )));
        }
        if name == "privacy" {
            let store = self.settings.lock().await;
            let (mut privacy, _) = store.db.privacy(g.get(), u)?;
            if let Some(v) = option("enabled").and_then(|v| v.as_bool()) {
                privacy.enabled = v;
            }
            if let Some(v) = option("visible").and_then(|v| v.as_bool()) {
                privacy.visible = v;
            }
            let erase = option("erase").and_then(|v| v.as_bool()).unwrap_or(false);
            if erase {
                privacy = Privacy::default();
            }
            if !command.data.options.is_empty() {
                store.db.set_privacy(g.get(), u, privacy.clone(), erase)?;
            }
            let server_enabled = store.db.settings(g.get())?.statistics;
            return Ok(Some(statistics_reply(&privacy, None, server_enabled)));
        }
        if name == "profile" {
            let store = self.settings.lock().await;
            let (privacy, seconds) = store.db.privacy(g.get(), u)?;
            let server_enabled = store.db.settings(g.get())?.statistics;
            return Ok(Some(statistics_reply(
                &privacy,
                Some(seconds),
                server_enabled,
            )));
        }
        if name == "leaderboard" {
            let store = self.settings.lock().await;
            if !store.db.settings(g.get())?.statistics {
                return Ok(Some("Statistics are disabled for this server.".into()));
            }
            let rows = store.db.leaderboard(g.get())?;
            let lines = rows
                .iter()
                .enumerate()
                .map(|(i, (id, seconds))| format!("{}. <@{}> — {} min", i + 1, id, seconds / 60))
                .collect::<Vec<_>>();
            return Ok(Some(if lines.is_empty() {
                "No visible opted-in profiles yet.".into()
            } else {
                format!(
                    "Time in call while Music was playing (not proof of listening):\n{}",
                    lines.join("\n")
                )
            }));
        }
        if name == "library" {
            let store = self.settings.lock().await;
            if option("clear").and_then(|v| v.as_bool()) == Some(true) {
                store.db.clear_ratings(g.get(), u)?;
            }
            if let Some(id) = option("remove").and_then(|v| v.as_str()) {
                store.db.rate(g.get(), u, id, 0)?;
            }
            let ratings = store.db.ratings(g.get(), &BTreeSet::from([u]))?;
            let page = option("page").and_then(|v| v.as_i64()).unwrap_or(1).max(1) as usize;
            let rows = ratings
                .get(&u)
                .into_iter()
                .flat_map(|r| r.iter())
                .skip((page - 1) * 10)
                .take(10)
                .map(|(id, value)| {
                    let title = self
                        .catalog
                        .stations
                        .iter()
                        .flat_map(|s| &s.tracks)
                        .find(|t| &t.id == id)
                        .map(|t| t.title.as_str())
                        .unwrap_or("Unavailable recording")
                        .chars()
                        .take(65)
                        .collect::<String>();
                    let label = if *value == 1 { "Liked" } else { "Disliked" };
                    format!("{label} {title} · `{id}`")
                })
                .collect::<Vec<_>>();
            return Ok(Some(format!(
                "Your ratings · page {page}\n{}",
                if rows.is_empty() {
                    "No ratings on this page.".into()
                } else {
                    rows.join("\n")
                }
            )));
        }
        if name == "radio-mode" {
            let member = command.member.as_deref().ok_or("Member unavailable.")?;
            if !self.member_flags(ctx, g, member)?.0 {
                return Err("Manage Server is required.".into());
            }
            let mut config = self.settings.lock().await.db.settings(g.get())?;
            if command.data.options.is_empty() {
                return Ok(Some(format!(
                    "Current radio mode: {:?}.",
                    config.radio_mode
                )));
            }
            let previous_mode = config.radio_mode;
            if let Some(mode) = option("mode").and_then(|v| v.as_str()) {
                config.radio_mode = match mode {
                    "session" => RadioMode::Session,
                    "always" => RadioMode::Always,
                    "auto_join" => RadioMode::AutoJoin,
                    _ => return Err("Invalid radio mode.".into()),
                };
            }
            let switching = config.radio_mode != previous_mode;
            let enabling_auto_join = switching && config.radio_mode == RadioMode::AutoJoin;
            let needs_vote = switching && config.radio_mode == RadioMode::Always;
            if needs_vote || enabling_auto_join || option("channel").is_some() {
                let access = self.music_access(u, g.get()).await?;
                if option("channel").is_some() && !access.shared() {
                    return Err(
                        "A fixed voice channel requires Vozen Premium on this server.".into(),
                    );
                }
                if enabling_auto_join && !access.shared() {
                    return Err("Auto-join needs Vozen Premium on this server.".into());
                }
                if needs_vote
                    && !self
                        .radio_vote_allowed(u, access)
                        .await
                        .map_err(|_| crate::access::VOTE_UNAVAILABLE)?
                {
                    return Err(crate::access::VOTE_REQUIRED.into());
                }
            }
            if let Some(channel) = option("channel").and_then(|v| v.as_channel_id()) {
                config.voice_channel = Some(channel.get());
            }
            {
                let server = ctx.cache.guild(g).ok_or("Server unavailable.")?;
                let roles = server.roles.keys().map(|r| r.get()).collect();
                let voice = server
                    .channels
                    .values()
                    .filter(|c| c.kind == ChannelType::Voice)
                    .map(|c| c.id.get())
                    .collect();
                let text = server
                    .channels
                    .values()
                    .filter(|c| c.kind == ChannelType::Text)
                    .map(|c| c.id.get())
                    .collect();
                let stations = self.catalog.stations.iter().map(|s| s.id.clone()).collect();
                config = config
                    .without_missing_resources(&roles, &voice, &text, &stations)
                    .0;
                config.validate_resources(g.get(), &roles, &voice, &text, &stations)?;
            }
            let mode = config.radio_mode;
            let mut store = self.settings.lock().await;
            if store.db.settings(g.get())?.revision != config.revision {
                return Err("Settings changed. Try again.".into());
            }
            store.save(g.get(), config)?;
            return Ok(Some(format!("Radio mode saved: {mode:?}.")));
        }
        Ok(None)
    }

    pub async fn selection(&self, session: &Session) -> Result<Option<usize>, Error> {
        match &session.runtime {
            Some(r) => r.next(&self.catalog, session).await,
            None => Ok(vozen_music::next_track(
                session.current.load(Ordering::SeqCst),
                self.catalog.stations[session.station].tracks.len(),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn auto_join_notice_reaches_selected_text_channel_without_pings_and_reports_denial() {
        use axum::{Json, Router, http::StatusCode, routing::post};
        let received = Arc::new(Mutex::new(Vec::new()));
        let requests = received.clone();
        let app = Router::new().route(
            "/api/v10/channels/{channel}/messages",
            post(move |axum::extract::Path(channel): axum::extract::Path<u64>, Json(body): Json<serde_json::Value>| {
                let requests = requests.clone();
                async move {
                    requests.lock().await.push((channel, body.clone()));
                    if channel == 43 {
                        return (StatusCode::FORBIDDEN, Json(serde_json::json!({"code":50013,"message":"Missing Permissions"})));
                    }
                    let mut message = Message::default();
                    message.id = MessageId::new(1);
                    message.channel_id = ChannelId::new(channel);
                    message.content = body["content"].as_str().unwrap().to_owned();
                    (StatusCode::OK, Json(serde_json::to_value(message).unwrap()))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let http = serenity::http::HttpBuilder::new("synthetic-token")
            .proxy(format!("http://{address}"))
            .ratelimiter_disabled(true)
            .build();
        let message = "Station selected: @everyone <@123>. Player controls are in <#99>.";
        tokio::time::timeout(
            Duration::from_secs(5),
            announce_auto_join(&http, ChannelId::new(42), message.to_owned()),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_secs(5),
                announce_auto_join(&http, ChannelId::new(43), message.to_owned()),
            )
            .await
            .unwrap()
            .is_err()
        );
        let received = received.lock().await;
        assert_eq!(
            received
                .iter()
                .map(|(channel, _)| *channel)
                .collect::<Vec<_>>(),
            vec![42, 43]
        );
        for (_, body) in received.iter() {
            assert_eq!(body["content"], message);
            assert_eq!(body["allowed_mentions"]["parse"], serde_json::json!([]));
        }
        server.abort();
    }

    #[test]
    fn privacy_and_profile_explain_when_server_tracking_is_off() {
        let member = |enabled| Privacy {
            enabled,
            visible: false,
        };
        let note = " Time tracking is off in this server, so nothing is being counted. A server manager can turn on Allow time tracking in /settings.";
        for (seconds, reply) in [
            (
                None,
                "Time-in-call statistics: true. Leaderboard visibility: false. Favorites were not changed.",
            ),
            (
                Some(150),
                "Time in this server's call while Music was playing and you were not deafened: 2 minutes. Collection: true. Leaderboard: false. Use /privacy to opt in, hide or erase.",
            ),
        ] {
            assert_eq!(statistics_reply(&member(true), seconds, true), reply);
            assert_eq!(
                statistics_reply(&member(true), seconds, false),
                format!("{reply}{note}")
            );
            // Nothing to explain to a member who did not opt in.
            assert_eq!(
                statistics_reply(&member(false), seconds, false),
                reply.replacen("true", "false", 1)
            );
        }
    }

    #[test]
    fn a_lost_voice_connection_is_reported_after_the_grace_period() {
        let start = std::time::Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mode = RadioMode::Session;

        // The driver gave up, but songbird and Discord still show the channel.
        let mut voice = VoiceRecovery {
            lost_since: Some(start),
            ..Default::default()
        };
        assert_eq!(
            voice.step(mode, Some(true), true, at(14)),
            VoiceStep::Connected
        );
        assert!(!voice.is_pending());
        assert_eq!(voice.step(mode, Some(true), true, at(15)), VoiceStep::Leave);
        assert!(voice.is_pending());

        // Discord dropped Music from the channel and songbird was not told.
        let mut voice = VoiceRecovery::default();
        for seconds in [0, 14] {
            assert_eq!(
                voice.step(mode, Some(true), false, at(seconds)),
                VoiceStep::Connected
            );
        }
        assert_eq!(
            voice.step(mode, Some(true), false, at(15)),
            VoiceStep::Leave
        );

        // Listed again in time: the next absence starts from zero.
        let mut voice = VoiceRecovery::default();
        for (listed, seconds) in [(false, 0), (true, 10), (false, 20), (false, 34)] {
            assert_eq!(
                voice.step(mode, Some(true), listed, at(seconds)),
                VoiceStep::Connected
            );
        }
    }

    #[test]
    fn a_lost_voice_connection_is_joined_again_only_after_discord_confirms_the_leave() {
        let start = std::time::Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        for confirmed in [true, false] {
            let mut voice = VoiceRecovery {
                lost_since: Some(start),
                ..Default::default()
            };
            let mut step =
                |call, listed, seconds| voice.step(RadioMode::Session, call, listed, at(seconds));
            assert_eq!(step(Some(true), true, 15), VoiceStep::Leave);
            assert_eq!(step(None, false, 16), VoiceStep::Wait);
            // The attempt is due 5 to 6 s after the leave.
            assert_eq!(step(None, true, 22), VoiceStep::Wait);
            if confirmed {
                assert_eq!(step(None, false, 23), VoiceStep::Rejoin);
            } else {
                // A confirmation that never comes must not end the attempts.
                assert_eq!(step(None, true, 37), VoiceStep::Rejoin);
            }
        }
    }

    #[test]
    fn a_requested_disconnect_is_not_a_loss() {
        assert!(!is_voice_loss(Some(DisconnectReason::Requested)));
        for reason in [
            None,
            Some(DisconnectReason::Io),
            Some(DisconnectReason::TimedOut),
            Some(DisconnectReason::WsClosed(None)),
        ] {
            assert!(is_voice_loss(reason), "{reason:?}");
        }
    }

    #[test]
    fn a_moderator_disconnect_stops_session_and_auto_join() {
        let now = std::time::Instant::now();
        for mode in [RadioMode::Session, RadioMode::AutoJoin] {
            // Discord may close the voice connection just before it reports the removal.
            let mut voice = VoiceRecovery {
                lost_since: Some(now),
                ..Default::default()
            };
            // Songbird hears about it a moment before the cache does.
            assert_eq!(voice.step(mode, Some(false), true, now), VoiceStep::Wait);
            assert_eq!(
                voice.step(mode, Some(false), false, now),
                VoiceStep::Removed
            );
        }
    }

    #[test]
    fn always_on_waits_before_returning() {
        let start = std::time::Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut voice = VoiceRecovery {
            lost_since: Some(start),
            ..Default::default()
        };
        for seconds in [0, 20, 59] {
            assert_eq!(
                voice.step(RadioMode::Always, Some(false), false, at(seconds)),
                VoiceStep::Wait
            );
        }
        assert_eq!(
            voice.step(RadioMode::Always, Some(false), false, at(60)),
            VoiceStep::Rejoin
        );
        // A failed return uses the normal waits, not another minute.
        assert_eq!(
            voice.step(RadioMode::Always, None, false, at(60)),
            VoiceStep::Wait
        );
        assert_eq!(
            voice.step(RadioMode::Always, None, false, at(66)),
            VoiceStep::Rejoin
        );
    }

    #[test]
    fn a_lost_driver_still_recovers() {
        let start = std::time::Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        for mode in [RadioMode::Session, RadioMode::AutoJoin, RadioMode::Always] {
            // The call is either gone after the leave, or empty if dropping it failed.
            for call in [None, Some(false)] {
                let mut voice = VoiceRecovery {
                    lost_since: Some(start),
                    ..Default::default()
                };
                assert_eq!(voice.step(mode, Some(true), true, at(15)), VoiceStep::Leave);
                assert_eq!(voice.step(mode, call, false, at(16)), VoiceStep::Wait);
                assert_eq!(voice.step(mode, call, false, at(22)), VoiceStep::Rejoin);
                assert_eq!(voice.step(mode, call, false, at(22)), VoiceStep::Wait);
            }
        }
    }

    #[test]
    fn always_on_recovery_backs_off_and_never_gives_up() {
        for (attempts, low) in [(0, 2), (1, 4), (2, 8), (7, 256), (8, 300), (u32::MAX, 300)] {
            let delay = recovery_delay(RadioMode::Always, attempts).unwrap();
            assert!(
                delay >= Duration::from_secs(low) && delay < Duration::from_secs(low + 1),
                "{attempts}"
            );
        }
        let mut voice = VoiceRecovery::default();
        let mut now = std::time::Instant::now();
        for _ in 0..50 {
            assert_eq!(
                voice.step(RadioMode::Always, None, false, now),
                VoiceStep::Wait
            );
            now += Duration::from_secs(301);
            assert_eq!(
                voice.step(RadioMode::Always, None, false, now),
                VoiceStep::Rejoin
            );
        }
    }

    #[test]
    fn session_recovery_stops_after_three_attempts() {
        for mode in [RadioMode::Session, RadioMode::AutoJoin] {
            let mut voice = VoiceRecovery::default();
            let mut now = std::time::Instant::now();
            for low in [5, 20, 60] {
                assert_eq!(voice.step(mode, None, false, now), VoiceStep::Wait);
                let early = now + Duration::from_secs(low) - Duration::from_millis(1);
                assert_eq!(voice.step(mode, None, false, early), VoiceStep::Wait);
                now += Duration::from_secs(low + 1);
                assert_eq!(voice.step(mode, None, false, now), VoiceStep::Rejoin);
            }
            assert_eq!(voice.step(mode, None, false, now), VoiceStep::GiveUp);
        }
    }

    #[tokio::test]
    async fn a_server_still_loading_is_retried_not_treated_as_empty() {
        let cache = Cache::new();
        let http = Http::new("synthetic-token");
        let (guild, channel) = (GuildId::new(1), ChannelId::new(2));
        let listeners = async || {
            humans(&cache, &http, guild, channel, false)
                .await
                .map(|people| people.len())
        };
        let loading = listeners().await;
        for mode in [RadioMode::Session, RadioMode::AutoJoin, RadioMode::Always] {
            assert_eq!(
                recovery_decision(mode, loading.as_ref().copied()),
                RecoveryDecision::Retry
            );
        }

        let mut server = Guild::default();
        server.id = guild;
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(&server).unwrap()).unwrap();
        cache.update(&mut event);
        let loaded = listeners().await;
        assert_eq!(
            recovery_decision(RadioMode::Session, loaded.as_ref().copied()),
            RecoveryDecision::Clear
        );
    }

    #[test]
    fn recovery_resumes_for_listeners_and_leaves_auto_join_alone() {
        for mode in [RadioMode::Session, RadioMode::AutoJoin, RadioMode::Always] {
            assert_eq!(recovery_decision(mode, Ok(1)), RecoveryDecision::Resume);
        }
        assert_eq!(
            recovery_decision(RadioMode::Always, Ok(0)),
            RecoveryDecision::Resume
        );
        assert_eq!(
            recovery_decision(RadioMode::AutoJoin, Ok(0)),
            RecoveryDecision::Keep
        );
    }

    #[tokio::test]
    async fn an_empty_session_channel_clears_the_saved_playback() {
        assert_eq!(
            recovery_decision(RadioMode::Session, Ok(0)),
            RecoveryDecision::Clear
        );
        let bot = crate::test_bot(None);
        let guild = GuildId::new(5);
        let intent = PlaybackIntent {
            guild: 5,
            channel: 2,
            text_channel: 3,
            station: "lofi".into(),
            track: "recording".into(),
            active: true,
            sleep_until: None,
        };
        let saved = async || {
            let store = bot.settings.lock().await;
            store.db.playback(5).unwrap().unwrap().active
        };
        bot.settings.lock().await.db.intent(&intent).unwrap();

        // Somebody used /play while the server was loading.
        let session = Session::new(0, 0, 1, SkipSettings::default(), None);
        bot.sessions.lock().await.insert(guild, Arc::new(session));
        bot.end_saved_playback(guild, intent.clone()).await.unwrap();
        assert!(saved().await);

        bot.sessions.lock().await.clear();
        bot.end_saved_playback(guild, intent).await.unwrap();
        assert!(!saved().await);
    }

    #[test]
    fn auto_join_only_reacts_to_entries_into_the_configured_channel() {
        let radio = Some(ChannelId::new(7));
        assert!(auto_join_entry(radio, Some(7)));
        assert!(!auto_join_entry(Some(ChannelId::new(8)), Some(7)));
        assert!(!auto_join_entry(None, Some(7)));
        assert!(!auto_join_entry(radio, None));
        assert!(!auto_join_entry(None, None));
    }

    #[test]
    fn a_full_channel_is_refused_unless_the_bot_can_move_members() {
        let none = Permissions::empty();
        assert!(voice_channel_is_full(Some(2), 2, false, none));
        assert!(voice_channel_is_full(Some(2), 3, false, none));
        assert!(!voice_channel_is_full(Some(2), 1, false, none));
        // Discord sends 0, or nothing, for a channel without a limit.
        assert!(!voice_channel_is_full(Some(0), 9, false, none));
        assert!(!voice_channel_is_full(None, 9, false, none));
        assert!(!voice_channel_is_full(Some(2), 2, true, none));
        for allowed in [Permissions::MOVE_MEMBERS, Permissions::ADMINISTRATOR] {
            assert!(!voice_channel_is_full(Some(2), 2, false, allowed));
        }
    }

    #[tokio::test]
    async fn a_failed_join_leaves_no_call_behind() {
        // No gateway is attached, so Discord never answers and the join times out.
        let manager = songbird::Songbird::serenity_from_config(
            songbird::Config::default()
                .scheduler(songbird::driver::Scheduler::default())
                .gateway_timeout(Some(Duration::from_millis(20))),
        );
        manager.initialise_client_data(1, UserId::new(2));
        let (guild, channel) = (GuildId::new(1), ChannelId::new(3));
        assert!(manager.join(guild, channel).await.is_err());
        assert!(manager.get(guild).is_some());

        let error = join_voice(&manager, guild, channel).await.unwrap_err();
        assert_eq!(error.to_string(), VOICE_JOIN_FAILED);
        assert!(manager.get(guild).is_none());
        // Stopping a session whose call is already gone must still work.
        leave_voice(&manager, guild).await.unwrap();
    }

    #[tokio::test]
    async fn a_slow_start_in_one_server_does_not_block_another() {
        let bot = crate::test_bot(None);
        let (slow, other) = (GuildId::new(1), GuildId::new(2));
        let session = |id| Arc::new(Session::new(0, 0, id, SkipSettings::default(), None));
        bot.sessions.lock().await.insert(other, session(1));
        let (joined, joining) = tokio::sync::oneshot::channel::<()>();
        let starting = bot.clone();
        let start = tokio::spawn(async move {
            let _starting = starting.guild_locks.lock(slow).await;
            let sessions = starting.sessions.lock().await;
            let (mut sessions, joined, same) =
                without_sessions(&starting.sessions, sessions, slow, joining).await;
            joined.unwrap();
            assert!(same);
            sessions.insert(slow, session(2));
        });
        while bot.guild_locks.try_lock(slow).is_some() {
            tokio::task::yield_now().await;
        }
        let wait = Duration::from_secs(1);
        {
            // Everything that a command or a start needs in the other server.
            let elsewhere = tokio::time::timeout(wait, async {
                let server = bot.guild_locks.lock(other).await;
                (server, bot.sessions.lock().await.contains_key(&other))
            });
            assert!(elsewhere.await.unwrap().1);
        }
        {
            // A stop in the same server waits for the start, and then sees it.
            let mut stop = std::pin::pin!(bot.guild_locks.lock(slow));
            let early = tokio::time::timeout(Duration::from_millis(20), stop.as_mut());
            assert!(early.await.is_err());
            assert!(!bot.sessions.lock().await.contains_key(&slow));
            joined.send(()).unwrap();
            let _stopping = tokio::time::timeout(wait, stop).await.unwrap();
            assert!(bot.sessions.lock().await.contains_key(&slow));
        }
        start.await.unwrap();
        // Locks that nobody uses are forgotten.
        drop(bot.guild_locks.try_lock(GuildId::new(3)).unwrap());
        assert_eq!(bot.guild_locks.0.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_start_notices_when_its_session_was_replaced_meanwhile() {
        let bot = crate::test_bot(None);
        let guild = GuildId::new(1);
        let new = |id| Session::new(0, 0, id, SkipSettings::default(), None);
        // Puts `next` in the map while the slow step runs.
        let replace = async |next: Option<Session>| {
            let sessions = bot.sessions.lock().await;
            let step = async {
                let mut sessions = bot.sessions.lock().await;
                sessions.remove(&guild);
                sessions.extend(next.map(|session| (guild, Arc::new(session))));
            };
            without_sessions(&bot.sessions, sessions, guild, step)
                .await
                .2
        };
        assert!(replace(None).await);
        assert!(!replace(Some(new(1))).await);
        assert!(!replace(None).await);

        let mut playing = new(2);
        playing.runtime = Some(Arc::new(Runtime {
            guild,
            channel: ChannelId::new(2),
            text: ChannelId::new(2),
            cache: Arc::new(Cache::new()),
            http: Arc::new(Http::new("synthetic-token")),
            settings: bot.settings.clone(),
            voice: Weak::new(),
            quality: Arc::default(),
            quality_retry: Arc::default(),
            recovery: Arc::default(),
        }));
        let skipped = playing
            .for_track_change(0, 3, SkipSettings::default(), false)
            .unwrap();
        assert!(!replace(Some(playing)).await);
        // A skip goes on with the same playback.
        assert!(replace(Some(skipped)).await);
        assert!(!replace(Some(new(4))).await);
    }

    fn runtime_in(cache: Arc<Cache>, settings: Arc<Mutex<SettingsStore>>) -> Runtime {
        Runtime {
            guild: GuildId::new(1),
            channel: ChannelId::new(2),
            text: ChannelId::new(2),
            cache,
            http: Arc::new(Http::new("synthetic-token")),
            settings,
            voice: Weak::new(),
            quality: Arc::default(),
            quality_retry: Arc::default(),
            recovery: Arc::default(),
        }
    }

    #[tokio::test]
    async fn a_stopped_or_replaced_playback_is_not_brought_back() {
        let bot = crate::test_bot(None);
        let guild = GuildId::new(1);
        let runtime = || Arc::new(runtime_in(Arc::default(), bot.settings.clone()));
        let lost = runtime();
        let mut playing = Session::new(0, 0, 1, SkipSettings::default(), None);
        playing.runtime = Some(lost.clone());
        let skipped = playing
            .for_track_change(0, 2, SkipSettings::default(), false)
            .unwrap();

        let mut sessions = bot.sessions.lock().await;
        sessions.insert(guild, Arc::new(playing));
        assert!(still_plays(&sessions, guild, &lost));
        assert!(!still_plays(&sessions, GuildId::new(2), &lost));
        sessions.insert(guild, Arc::new(skipped));
        assert!(still_plays(&sessions, guild, &lost));

        let mut newer = Session::new(0, 0, 3, SkipSettings::default(), None);
        newer.runtime = Some(runtime());
        sessions.insert(guild, Arc::new(newer));
        assert!(!still_plays(&sessions, guild, &lost));
        sessions.remove(&guild);
        assert!(!still_plays(&sessions, guild, &lost));
    }

    #[tokio::test]
    async fn the_next_recording_is_never_one_that_played_recently() {
        let mut guild = Guild::default();
        guild.id = GuildId::new(1);
        let cache = Arc::new(Cache::new());
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(&guild).unwrap()).unwrap();
        cache.update(&mut event);
        let runtime = runtime_in(cache, crate::test_bot(None).settings);
        let catalog: Catalog = serde_json::from_str(include_str!("../catalog.json")).unwrap();
        assert_eq!(catalog.stations[0].tracks.len(), 25);
        let session = Session::new(0, 0, 1, SkipSettings::default(), None);
        let mut played = vec![0];
        for _ in 0..200 {
            let next = runtime.next(&catalog, &session).await.unwrap().unwrap();
            // The current recording, then 16 of the 24 others.
            assert!(!played.iter().rev().take(17).any(|index| *index == next));
            session.set_track(next).unwrap();
            played.push(next);
        }
    }

    #[test]
    fn play_and_station_are_throttled_per_user_and_per_guild() {
        let now = std::time::Instant::now();
        let (a, b) = (GuildId::new(1), GuildId::new(2));
        let (alice, bob) = (UserId::new(10), UserId::new(11));
        let mut cooldowns = PlayCooldowns::default();
        cooldowns.begin(a, alice, now).unwrap();
        // Same user anywhere, or anyone in the same guild, must wait.
        assert!(cooldowns.begin(b, alice, now).is_err());
        assert!(cooldowns.begin(a, bob, now).is_err());
        cooldowns.begin(b, bob, now).unwrap();
        let later = now + GUILD_PLAY_COOLDOWN;
        assert!(cooldowns.begin(a, alice, later).is_err());
        cooldowns.begin(a, UserId::new(12), later).unwrap();
        cooldowns
            .begin(GuildId::new(3), alice, now + USER_PLAY_COOLDOWN)
            .unwrap();
        // Expired entries are pruned so the maps stay small.
        cooldowns
            .begin(
                GuildId::new(4),
                UserId::new(13),
                now + Duration::from_secs(60),
            )
            .unwrap();
        assert_eq!((cooldowns.users.len(), cooldowns.guilds.len()), (1, 1));
    }

    #[tokio::test]
    async fn replay_eligibility_uses_only_the_present_listeners_ratings() {
        let mut guild = Guild::default();
        guild.id = GuildId::new(1);
        guild.voice_states.insert(UserId::new(3), serde_json::from_value(serde_json::json!({
            "guild_id":"1","channel_id":"2","user_id":"3","session_id":"fixture",
                "deaf":false,"mute":false,"self_deaf":false,"self_mute":false,"self_video":false,"suppress":false,
            "member":{"user":{"id":"3","username":"Listener","discriminator":"0","avatar":null,"bot":false},"roles":[],"joined_at":null,"deaf":false,"mute":false,"flags":0}
        })).unwrap());
        let cache = Arc::new(Cache::new());
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(&guild).unwrap()).unwrap();
        cache.update(&mut event);
        let settings = Arc::new(Mutex::new(
            SettingsStore::load(
                std::env::temp_dir().join(format!("vozen-replay-{}.json", rand::random::<u64>())),
            )
            .unwrap(),
        ));
        settings
            .lock()
            .await
            .db
            .rate(1, 3, "recording", -1)
            .unwrap();
        settings.lock().await.db.rate(1, 4, "another", -1).unwrap();
        let runtime = Runtime {
            guild: GuildId::new(1),
            channel: ChannelId::new(2),
            text: ChannelId::new(2),
            cache: cache.clone(),
            http: Arc::new(Http::new("synthetic-token")),
            settings,
            voice: Weak::new(),
            quality: Arc::default(),
            quality_retry: Arc::default(),
            recovery: Arc::default(),
        };
        assert!(!runtime.allows_recording("recording").await.unwrap());
        assert!(runtime.allows_recording("another").await.unwrap());
        guild.voice_states.clear();
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(&guild).unwrap()).unwrap();
        cache.update(&mut event);
        assert!(runtime.allows_recording("recording").await.unwrap());
    }

    #[tokio::test]
    async fn timer_boundaries_cancel_and_replacement_session_are_isolated() {
        let old = Session::new(0, 0, 1, SkipSettings::default(), None);
        let replacement = Session::new(0, 0, 2, SkipSettings::default(), None);
        assert!(set_timer(&old, Some(0), false).await.is_err());
        assert!(set_timer(&old, Some(721), false).await.is_err());
        assert!(set_timer(&old, Some(1), true).await.is_err());
        set_timer(&old, Some(1), false).await.unwrap();
        assert!(old.sleep_until.load(Ordering::SeqCst) > chrono::Utc::now().timestamp() as usize);
        assert_eq!(replacement.sleep_until.load(Ordering::SeqCst), 0);
        set_timer(&old, None, true).await.unwrap();
        assert_eq!(old.sleep_until.load(Ordering::SeqCst), 0);
    }
    #[test]
    fn component_identity_can_be_forwarded_without_changing_actor() {
        let packet = serde_json::json!({"id":"1","application_id":"2","guild_id":"3","channel_id":"4","token":"fixture-only","version":1,"locale":"en-US","entitlements":[],"attachment_size_limit":8388608,"user":{"id":"5","username":"Tester","discriminator":"0","avatar":null},"data":{"id":"1","name":"like","type":1,"options":[{"name":"player-id","type":3,"value":"99"},{"name":"generation","type":4,"value":2}]}});
        let c: CommandInteraction = serde_json::from_value(packet).unwrap();
        assert_eq!(c.user.id.get(), 5);
        assert_eq!(c.guild_id.unwrap().get(), 3);
        assert_eq!(c.data.options[0].value.as_str(), Some("99"));
        assert_eq!(c.data.options[1].value.as_i64(), Some(2));
    }
}
