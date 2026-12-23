//! Tells the tracker of the private panel how each command and player button ended.
//! Only `interaction_create` counts, because buttons run through `Bot::command` too.
use super::*;
use vozen_music::expansion::Run;

/// The outcome of a run and its reason, which is empty for `ok`.
type Outcome = (&'static str, &'static str);

const OK: Outcome = ("ok", "");

/// Discord did not take the first answer in time, so the command did not run.
pub const NOT_ACKNOWLEDGED: Outcome = ("failed", "timeout");

/// The buttons of the player, by the name in their custom id.
const BUTTONS: [&str; 10] = [
    "volume-down",
    "previous",
    "pause",
    "resume",
    "skip",
    "volume-up",
    "like",
    "dislike",
    "loop",
    "stop",
];

// Replies that refuse although the command returns them as `Ok`.
pub const PAUSED_HERE: &str = " is paused here. Use /resume to continue.";
pub const PLAYING_HERE: &str =
    " is already playing here. Skipping needs Vozen Plus or an active Vozen Premium server.";
pub const STATISTICS_OFF: &str = "Statistics are disabled for this server.";
pub const ALREADY_VOTED: &str = "You already voted for this track.";

type Texts = &'static [(&'static str, &'static [&'static str])];

/// Every error text of a command or button that means a refusal, by reason. A new
/// text that is missing here and below shows up in the panel as `failed`, `other`.
const REFUSED: Texts = &[
    (
        "missing_permission",
        &[
            "Manage Server is required.",
            "Only DJs or server managers can use these playback controls.",
            "Only eligible moderators in the voice channel may skip or vote.",
            "Precisas da permissão Gerir Servidor para ativar o Premium.",
            "You are not eligible to skip this track.",
            "You need Manage Server permission to activate Premium.",
            "You need Manage Server permission to change skip settings.",
        ],
    ),
    (
        "bot_permission",
        &[
            "Check Music's View Channel, Send Messages and Embed Links permissions in the voice channel.",
            "Music needs View Channel, Connect and Speak.",
        ],
    ),
    (
        "not_in_call",
        &[
            "Join a voice channel first.",
            "Join the voice channel before selecting a station.",
        ],
    ),
    (
        "other_call",
        &[
            "Join the same voice channel as Vozen Music to control the station.",
            "Join the same voice channel as Vozen Music to skip or vote.",
        ],
    ),
    (
        "wrong_place",
        &[
            "Choose a standard voice channel.",
            "Music is not allowed in this channel.",
            "This channel is not allowed by the server's Music settings.",
            "This command can only be used in a server.",
            "This control can only be used in a server.",
            "This version is limited to the development server.",
            "Use Music in a server.",
            "Use this in a server.",
        ],
    ),
    (
        "premium",
        &[
            "A fixed voice channel requires Vozen Premium on this server.",
            "Auto-join needs Vozen Premium on this server.",
            "Changing the call volume requires Vozen Premium on this server.",
            "My Station requires Vozen Premium on this server.",
            "Only Vozen Plus members can start a skip vote. You can add your vote once one starts.",
            "Skipping requires Vozen Plus or an active Vozen Premium server.",
        ],
    ),
    ("vote", &[access::VOTE_REQUIRED]),
    (
        "limit",
        &[
            "This server has used its six free station changes today. The limit resets at midnight UTC.",
            "This voice channel is full.",
        ],
    ),
    (
        "cooldown",
        &[
            "Music is already changing stations in this server. Try again shortly.",
            "Please wait a few seconds before changing stations again.",
            "Please wait two seconds before voting again.",
            "Wait a moment before selecting another station.",
        ],
    ),
    (
        "busy",
        &[
            "Music is busy. Try again shortly.",
            "Music plan access changed while waiting. Try again.",
            "Playback changed while Music was connecting. Try again.",
            "Voice membership changed. Please try again.",
        ],
    ),
    (
        "bad_input",
        &[
            "A selected role, channel or station is unavailable.",
            "Choose 1 to 720 minutes.",
            "Choose a duration or cancel, not both.",
            "Choose a text channel for Auto-join controls and errors.",
            "Choose a voice channel for Auto-join.",
            "Choose an existing moderator role other than @everyone.",
            "Choose at most 100 channels in each list.",
            "Choose at most 50 DJ roles.",
            "Choose at most 50 moderator roles.",
            "Choose different roles to add and remove.",
            "Invalid majority scope.",
            "Invalid player control.",
            "Invalid radio mode.",
            "Invalid rating.",
            "Invalid server settings.",
            "Invalid skip access.",
            "Invalid skip mode.",
            "The announcement channel is blocked by your rules.",
            "The selected voice channel is blocked by your rules.",
            "Unknown player control.",
            "Volume must be between 0 and 100.",
        ],
    ),
    (
        "not_found",
        &[
            "No recordings match the listeners' preferences.",
            "No recordings match the listeners' preferences. Change ratings and use /play.",
            "Unknown station.",
        ],
    ),
    (
        "nothing_to_do",
        &[
            "No station is active. Use /play first.",
            "No station is active. Use /play to start one.",
            "No track is currently playing.",
            "Player stopped.",
            "The bot is not in a voice channel.",
            "The station is stopped. Use /play to start again.",
            "There is no previous recording in this session.",
        ],
    ),
    (
        "blocked",
        &["The previous recording is excluded by a listener's preferences."],
    ),
    (
        "outdated",
        &[
            "Settings changed. Reload before saving.",
            "Settings changed. Try again.",
            "Skip settings changed. Please try again.",
            "The previous recording changed. Please try again.",
            "This player is outdated. Use /panel.",
            "This player is outdated. Use the latest player or /nowplaying.",
        ],
    ),
];

/// Every error text that means that Music or a service broke, by reason.
const FAILED: Texts = &[
    (
        "timeout",
        &[
            "Leaving voice timed out.",
            "Listener verification timed out. Please try again.",
            "Music's playback queue timed out. Try again.",
            "Playback stopped, but leaving the voice channel timed out.",
        ],
    ),
    (
        "discord",
        &[
            "Could not post the player in voice chat. Check Music's channel permissions and try /panel.",
            "Could not verify the current listeners. Please try again.",
            "Member information is unavailable.",
            "Member unavailable.",
            "Server member information is unavailable.",
            "Server unavailable.",
            "The server is still loading.",
            "The server is still loading. Please try again.",
            "Voice channel unavailable.",
        ],
    ),
    (
        "voice",
        &[
            "Could not pause playback.",
            "Could not resume playback.",
            "Music could not connect to this voice channel. Try again in a moment.",
            "Playback stopped, but the bot could not leave the voice channel.",
            "The bot is no longer connected. Use /play to start again.",
            "The voice connection service is unavailable.",
            "The voice connection was lost. Use /stop and then /play.",
            "Voice service unavailable.",
            "Voice session unavailable. Use /play again.",
        ],
    ),
    (
        "storage",
        &[
            "Could not save skip settings. Check the bot's data storage.",
            "Playback stopped, but its stop intent could not be saved. Check storage before restarting Music.",
        ],
    ),
    (
        "provider",
        &[access::PLAN_UNAVAILABLE, access::VOTE_UNAVAILABLE],
    ),
    (
        "internal",
        &[
            "Application unavailable.",
            "Audio state is unavailable.",
            "Audio unavailable.",
            "Music is busy. Please try again.",
            "Music queue unavailable.",
            "Panel unavailable.",
            "Playback history is unavailable.",
            "Playback state is unavailable.",
            "Player settings are unavailable.",
            "Recording artwork is unavailable.",
            "Recording text does not fit the player artwork.",
            "Skip votes are unavailable.",
            "Unknown command.",
        ],
    ),
];

fn reason(texts: Texts, text: &str) -> Option<&'static str> {
    texts
        .iter()
        .find(|(_, known)| known.contains(&text))
        .map(|(reason, _)| *reason)
}

/// How a run ended. Errors are told apart by type and then by their exact text, which
/// is never stored. A skip that starts or joins a vote did what was asked, a second
/// vote for the same track did not.
pub fn classify(result: &Result<String, Error>) -> Outcome {
    let error = match result {
        Ok(reply) if reply.ends_with(PAUSED_HERE) => return ("refused", "nothing_to_do"),
        Ok(reply) if reply.ends_with(PLAYING_HERE) => return ("refused", "premium"),
        Ok(reply) if reply == STATISTICS_OFF => return ("refused", "feature_off"),
        Ok(reply) if reply.starts_with(ALREADY_VOTED) => return ("refused", "nothing_to_do"),
        Ok(_) => return OK,
        Err(error) => error,
    };
    if error.is::<rusqlite::Error>() {
        return ("failed", "storage");
    }
    if error.is::<serenity::Error>() {
        return ("failed", "discord");
    }
    if error.is::<songbird::error::JoinError>() || error.is::<songbird::error::ControlError>() {
        return ("failed", "voice");
    }
    if error.is::<serde_json::Error>()
        || error.is::<std::num::ParseIntError>()
        || error.is::<std::io::Error>()
        || error.is::<image::ImageError>()
        || error.is::<tokio::task::JoinError>()
        || error.is::<tokio::sync::oneshot::error::RecvError>()
    {
        return ("failed", "internal");
    }
    let text = error.to_string();
    if let Some(reason) = reason(REFUSED, &text) {
        return ("refused", reason);
    }
    ("failed", reason(FAILED, &text).unwrap_or("other"))
}

/// The name of a slash command with its subcommand, such as `premium activate`.
pub fn label(command: &CommandData) -> String {
    match command.options.first() {
        Some(option) if matches!(option.value, CommandDataOptionValue::SubCommand(_)) => {
            format!("{} {}", command.name, option.name)
        }
        _ => command.name.clone(),
    }
}

/// The name of a player button, from `vozen:action:<name>:...` or `vozen:<name>:...`.
fn button_name(custom_id: &str) -> &str {
    let mut parts = custom_id.split(':').skip(1);
    match parts.next() {
        Some("action") => parts.next(),
        name => name,
    }
    .unwrap_or_default()
}

/// Everything that can be counted, from the commands that Discord receives: the kind,
/// the name and whether it is only for people who manage the server.
fn command_list(commands: &[CreateCommand]) -> Result<Vec<(&'static str, String, bool)>, Error> {
    let mut list: Vec<_> = BUTTONS
        .map(|name| ("button", name.to_owned(), false))
        .into();
    for command in commands {
        let command = serde_json::to_value(command)?;
        let name = command["name"].as_str().ok_or("Command without a name.")?;
        let restricted = !command["default_member_permissions"].is_null();
        let subcommands: Vec<_> = command["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|option| option["type"] == 1)
            .filter_map(|option| option["name"].as_str())
            .map(|option| ("slash", format!("{name} {option}"), restricted))
            .collect();
        if subcommands.is_empty() {
            list.push(("slash", name.to_owned(), restricted));
        }
        list.extend(subcommands);
    }
    Ok(list)
}

/// A manager saved the server settings. /volume saves them too, but only turns the
/// music up or down, so it does not count as setup.
pub fn record_setup(store: &SettingsStore, guild: GuildId) {
    if let Err(error) = store
        .db
        .mark_setup(guild.get(), chrono::Utc::now().timestamp())
    {
        eprintln!("Could not record a server setup: {error}");
    }
}

impl Bot {
    /// Discord accepted these commands, so these are the names that can be counted.
    pub(crate) async fn record_commands(&self, commands: &[CreateCommand]) {
        let saved = match command_list(commands) {
            Ok(list) => self.settings.lock().await.db.replace_command_list(&list),
            Err(error) => Err(error),
        };
        if let Err(error) = saved {
            eprintln!("Could not store the list of commands: {error}");
        }
    }

    /// Counts one run, after the person was answered. A server that Music is not in
    /// gets no row, because no leave would ever delete it.
    pub(crate) async fn count(
        &self,
        cache: &Cache,
        guild: Option<GuildId>,
        kind: &str,
        name: &str,
        (outcome, reason): Outcome,
    ) {
        let guild = guild
            .filter(|guild| cache.guilds().contains(guild))
            .map(GuildId::get);
        let run = Run {
            kind,
            command: name,
            outcome,
            reason,
        };
        let now = chrono::Utc::now().timestamp();
        if let Err(error) = self.settings.lock().await.db.record_run(guild, &run, now) {
            eprintln!("Could not count a command: {error}");
        }
    }

    pub(crate) async fn count_button(
        &self,
        cache: &Cache,
        button: &ComponentInteraction,
        outcome: Outcome,
    ) {
        let name = button_name(&button.data.custom_id);
        self.count(cache, button.guild_id, "button", name, outcome)
            .await;
    }

    /// Discord says when Music joined this server, at each start and after a new join.
    pub(crate) async fn record_join(&self, guild: GuildId, joined_at: i64) {
        if let Err(error) = self
            .settings
            .lock()
            .await
            .db
            .record_join(guild.get(), joined_at)
        {
            eprintln!("Could not record a server join: {error}");
        }
    }

    /// Auto-join started the music because somebody entered the call.
    pub(crate) async fn record_auto_join(&self, guild: GuildId) {
        let now = chrono::Utc::now().timestamp();
        if let Err(error) = self
            .settings
            .lock()
            .await
            .db
            .mark_first_use(guild.get(), now)
        {
            eprintln!("Could not record an Auto-join start: {error}");
        }
    }
}

impl runtime::Runtime {
    /// A recording ended. If people were in the call, the server still uses Music,
    /// also when nobody runs a command.
    pub(crate) async fn record_listening_day(&self) {
        let people =
            runtime::humans(&self.cache, &self.http, self.guild, self.channel, false).await;
        let now = chrono::Utc::now().timestamp();
        if people.is_ok_and(|people| !people.is_empty())
            && let Err(error) = self
                .settings
                .lock()
                .await
                .db
                .mark_still_used(self.guild.get(), now)
        {
            eprintln!("Could not record that a server uses Music: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    /// A bot and a second connection to its database.
    fn stored_bot() -> (Bot, rusqlite::Connection) {
        let path = std::env::temp_dir().join(format!("vozen-usage-{}.json", rand::random::<u64>()));
        let mut bot = crate::test_bot(None);
        bot.settings = Arc::new(Mutex::new(SettingsStore::load(path.clone()).unwrap()));
        let db = rusqlite::Connection::open(path.with_extension("sqlite3")).unwrap();
        (bot, db)
    }

    /// Server 1, with this person in voice channel 2.
    fn cache_with(listener: Option<UserId>) -> Arc<Cache> {
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(Guild::default()).unwrap()).unwrap();
        event.guild.id = GuildId::new(1);
        if let Some(user) = listener {
            let mut member = Member::default();
            member.user.id = user;
            event.guild.members.insert(user, member);
            let state = serde_json::json!({
                "guild_id":"1","channel_id":"2","user_id":user.to_string(),"session_id":"fixture",
                "deaf":false,"mute":false,"self_deaf":false,"self_mute":false,"self_video":false,"suppress":false
            });
            let state = serde_json::from_value(state).unwrap();
            event.guild.voice_states.insert(user, state);
        }
        let cache = Arc::new(Cache::new());
        cache.update(&mut event);
        cache
    }

    /// The first column of every row, which must be text.
    fn rows(db: &rusqlite::Connection, query: &str) -> Vec<String> {
        let mut statement = db.prepare(query).unwrap();
        let rows = statement.query_map([], |row| row.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    /// The code of a source file without its tests.
    fn code(source: &str) -> &str {
        source.split("\nmod tests {").next().unwrap_or_default()
    }

    fn failure(error: impl Into<Error>) -> Outcome {
        classify(&Err(error.into()))
    }

    #[test]
    fn every_reason_is_in_the_list_that_the_panel_knows() {
        let refusals = [
            "missing_permission",
            "bot_permission",
            "not_in_call",
            "other_call",
            "wrong_place",
            "premium",
            "vote",
            "limit",
            "cooldown",
            "busy",
            "feature_off",
            "unavailable",
            "bad_input",
            "not_found",
            "nothing_to_do",
            "blocked",
            "outdated",
        ];
        let failures = [
            "timeout", "discord", "voice", "storage", "provider", "internal", "other",
        ];
        for (reason, _) in REFUSED {
            assert!(refusals.contains(reason), "{reason}");
        }
        for (reason, _) in FAILED {
            assert!(failures.contains(reason), "{reason}");
        }
        let mut seen = BTreeSet::new();
        for (_, texts) in REFUSED.iter().chain(FAILED) {
            for text in *texts {
                assert!(seen.insert(*text), "Two reasons for: {text}");
            }
        }
    }

    #[test]
    fn every_classified_text_is_still_in_the_code() {
        let code = [
            include_str!("access.rs"),
            include_str!("controls.rs"),
            include_str!("expansion.rs"),
            include_str!("main.rs"),
            include_str!("player.rs"),
            include_str!("player_artwork.rs"),
            include_str!("runtime.rs"),
            include_str!("skip.rs"),
        ]
        .map(code)
        .concat();
        for (_, texts) in REFUSED.iter().chain(FAILED) {
            for text in *texts {
                assert!(code.contains(*text), "No longer in the code: {text}");
            }
        }
    }

    #[test]
    fn every_error_text_of_a_command_has_a_reason() {
        // No command returns these: they end up in the log of the background work.
        let background = [
            "Auto-join needs a voice channel.",
            "Choose an announcement channel before enabling Auto-join.",
            "Default station unavailable.",
            "Nobody was in the Auto-join channel.",
            "Nobody was in the voice channel.",
            "The saved station is no longer in the catalog.",
            "The sleep timer has ended.",
            "Voice state unavailable.",
        ];
        let commands = code(include_str!("main.rs"))
            .split("\n#[tokio::main]")
            .next()
            .unwrap_or_default();
        for source in [
            commands,
            code(include_str!("controls.rs")),
            code(include_str!("player.rs")),
            code(include_str!("runtime.rs")),
            code(include_str!("skip.rs")),
        ] {
            for start in ["Err(", "ok_or(", "map_err(|_|"] {
                for rest in source.split(start).skip(1) {
                    // Long texts are on a line of their own.
                    let Some(text) = rest.trim_start().strip_prefix('"') else {
                        continue;
                    };
                    let text = text.split('"').next().unwrap_or_default();
                    assert!(
                        failure(text) != ("failed", "other") || background.contains(&text),
                        "No reason for: {text}"
                    );
                }
            }
        }
    }

    #[test]
    fn errors_are_told_apart_by_type_and_exact_text() {
        for (outcome, expected) in [
            (
                failure(rusqlite::Error::InvalidQuery),
                ("failed", "storage"),
            ),
            (
                failure(serenity::Error::Other("synthetic")),
                ("failed", "discord"),
            ),
            (
                failure(songbird::error::JoinError::NoCall),
                ("failed", "voice"),
            ),
            (
                failure(songbird::error::ControlError::Finished),
                ("failed", "voice"),
            ),
            (
                failure("x".parse::<u64>().unwrap_err()),
                ("failed", "internal"),
            ),
            (
                failure(serde_json::from_str::<u64>("x").unwrap_err()),
                ("failed", "internal"),
            ),
            (
                failure("Join a voice channel first."),
                ("refused", "not_in_call"),
            ),
            (failure(access::VOTE_REQUIRED), ("refused", "vote")),
            (failure(access::VOTE_UNAVAILABLE), ("failed", "provider")),
            (failure("join a voice channel first."), ("failed", "other")),
            (failure("A text that nobody knows."), ("failed", "other")),
        ] {
            assert_eq!(outcome, expected);
        }
    }

    #[test]
    fn a_reply_that_refuses_is_not_a_success() {
        for (reply, expected) in [
            (format!("Lofi{PAUSED_HERE}"), ("refused", "nothing_to_do")),
            (format!("Lofi{PLAYING_HERE}"), ("refused", "premium")),
            (STATISTICS_OFF.into(), ("refused", "feature_off")),
            (
                format!("{ALREADY_VOTED} Votes: 1/2."),
                ("refused", "nothing_to_do"),
            ),
            ("Vote recorded. Votes: 1/2.".into(), OK),
            ("No visible opted-in profiles yet.".into(), OK),
        ] {
            assert_eq!(classify(&Ok(reply)), expected);
        }
    }

    #[test]
    fn names_come_from_the_subcommand_and_the_custom_id() {
        let data = |options: serde_json::Value| -> CommandData {
            serde_json::from_value(serde_json::json!({
                "id":"1","name":"premium","type":1,"options":options
            }))
            .unwrap()
        };
        let activate = serde_json::json!([{"name":"activate","type":1,"options":[]}]);
        assert_eq!(label(&data(activate)), "premium activate");
        // What somebody typed never becomes part of the name.
        let typed = serde_json::json!([{"name":"note","type":3,"value":"secret"}]);
        assert_eq!(label(&data(typed)), "premium");
        for (custom_id, name) in [
            ("vozen:action:volume-down:12:3", "volume-down"),
            ("vozen:skip:12:3", "skip"),
            ("vozen:previous:12:3", "previous"),
            ("vozen:action", ""),
            ("vozen", ""),
        ] {
            assert_eq!(button_name(custom_id), name, "{custom_id}");
        }
    }

    #[test]
    fn the_counted_buttons_are_the_ones_that_the_player_shows() {
        let session = Session::new(0, 0, 1, SkipSettings::default(), None);
        let mut names = BTreeSet::new();
        for paused in [false, true] {
            session.paused.store(paused, Ordering::SeqCst);
            let controls = player::controls(&session, 1, false).unwrap();
            for row in serde_json::to_value(controls).unwrap().as_array().unwrap() {
                for button in row["components"].as_array().unwrap() {
                    let custom_id = button["custom_id"].as_str().unwrap();
                    names.insert(button_name(custom_id).to_owned());
                }
            }
        }
        assert_eq!(names, BTreeSet::from(BUTTONS.map(str::to_owned)));
    }

    #[test]
    fn the_list_has_the_registered_commands_with_subcommands_and_restrictions() {
        let commands = crate::test_bot(None).commands();
        let list = command_list(&commands).unwrap();
        let slash: BTreeMap<_, _> = list
            .iter()
            .filter(|(kind, ..)| *kind == "slash")
            .map(|(_, name, restricted)| (name.as_str(), *restricted))
            .collect();
        // One entry per command, because /premium has a single subcommand.
        assert_eq!(slash.len(), commands.len());
        assert_eq!(list.len(), commands.len() + BUTTONS.len());
        assert!(slash.contains_key("play") && !slash.contains_key("premium"));
        let restricted: Vec<_> = slash
            .iter()
            .filter(|(_, restricted)| **restricted)
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(
            restricted,
            ["premium activate", "radio-mode", "skip-settings"]
        );
    }

    #[tokio::test]
    async fn a_run_where_music_is_not_a_member_changes_only_the_totals() {
        let (bot, db) = stored_bot();
        bot.record_commands(&bot.commands()).await;
        let cache = cache_with(None);
        let here = Some(GuildId::new(1));
        for guild in [here, Some(GuildId::new(2)), None] {
            bot.count(&cache, guild, "slash", "play", OK).await;
        }
        bot.count(&cache, here, "button", "stop", NOT_ACKNOWLEDGED)
            .await;
        bot.count(&cache, here, "slash", "typed text", OK).await;
        assert_eq!(
            rows(
                &db,
                "SELECT kind||'/'||command||'/'||outcome||'/'||reason||'/'||runs
                 FROM command_daily ORDER BY 1"
            ),
            [
                "button/stop/failed/timeout/1",
                "slash/play/ok//3",
                "slash/unknown/ok//1"
            ]
        );
        assert_eq!(
            rows(
                &db,
                "SELECT guild||'/'||kind||'/'||command FROM command_server_last ORDER BY 1"
            ),
            ["1/button/stop", "1/slash/play", "1/slash/unknown"]
        );
    }

    #[tokio::test]
    async fn a_return_after_a_leave_starts_a_new_journey() {
        const JOURNEY: &str = "SELECT (setup_on IS NOT NULL)||(first_use_on IS NOT NULL)||
            (left_on IS NOT NULL) FROM command_journey";
        let (bot, db) = stored_bot();
        let guild = GuildId::new(1);
        let now = chrono::Utc::now().timestamp();
        bot.record_join(guild, now).await;
        bot.record_presence(guild).await;
        bot.record_auto_join(guild).await;
        {
            let store = bot.settings.lock().await;
            record_setup(&store, guild);
        }
        assert_eq!(rows(&db, JOURNEY), ["110"]);
        bot.record_departure(guild, false, now + 1).await;
        assert_eq!(rows(&db, JOURNEY), ["111"]);
        bot.record_join(guild, now + 2).await;
        bot.record_presence(guild).await;
        assert_eq!(rows(&db, JOURNEY), ["000"]);
    }

    #[tokio::test]
    async fn a_recording_that_ends_counts_only_while_somebody_is_in_the_call() {
        const LATER: &str = "SELECT CAST(week_later_on IS NOT NULL AS TEXT) FROM command_journey";
        let (bot, db) = stored_bot();
        db.execute(
            "INSERT INTO command_journey(guild,joined_on) VALUES('1',date('now','-8 days'))",
            [],
        )
        .unwrap();
        let radio = |cache: Arc<Cache>| runtime::Runtime {
            guild: GuildId::new(1),
            channel: ChannelId::new(2),
            text: ChannelId::new(2),
            cache,
            http: Arc::new(Http::new("synthetic-test-token")),
            settings: bot.settings.clone(),
            voice: Weak::new(),
            quality: Arc::default(),
            quality_retry: Arc::default(),
            recovery: Arc::default(),
        };
        radio(cache_with(None)).record_listening_day().await;
        assert_eq!(rows(&db, LATER), ["0"]);
        let listener = Some(UserId::new(3));
        radio(cache_with(listener)).record_listening_day().await;
        assert_eq!(rows(&db, LATER), ["1"]);
    }
}
