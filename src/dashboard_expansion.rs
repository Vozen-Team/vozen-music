use vozen_music::expansion::{Privacy, RadioMode, ServerSettings};
static PROFILE_UPLOADS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// Checks the session and CSRF token of a write before its JSON body is parsed,
/// so signed-out callers get 401 rather than a body-parsing error.
async fn login_before_body(
    State(state): State<Arc<Dashboard>>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    if request.method() == axum::http::Method::PUT
        && let Err(error) = state.login(request.headers(), true).await
    {
        return error.into_response();
    }
    next.run(request).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TimerEdit {
    minutes: Option<i64>,
    cancel: bool,
}
async fn playback_timer(
    State(state): State<Arc<Dashboard>>,
    headers: HeaderMap,
    RoutePath(value): RoutePath<String>,
    Json(edit): Json<TimerEdit>,
) -> WebResult<Json<serde_json::Value>> {
    let login = state.login(&headers, true).await?;
    let guild = GuildId::new(parse_id(&value)?);
    let session = state.bot.sessions.lock().await.get(&guild).cloned();
    state.manager(guild, &login).await?;
    let session = session.ok_or(WebError(
        StatusCode::CONFLICT,
        "Start Music in a voice channel first.",
    ))?;
    apply_playback_timer(&state, guild, &session, UserId::new(parse_id(&login.user.id)?), edit).await
}

async fn apply_playback_timer(
    state: &Dashboard,
    guild: GuildId,
    session: &Arc<Session>,
    actor: UserId,
    edit: TimerEdit,
) -> WebResult<Json<serde_json::Value>> {
    let sessions = state.bot.sessions.lock().await;
    let stopped = || WebError(StatusCode::CONFLICT, "Playback has stopped or changed. Try again.");
    if !sessions.get(&guild).is_some_and(|active| Arc::ptr_eq(active, session))
        || !session.active.load(Ordering::SeqCst)
    {
        return Err(stopped());
    }
    let runtime = session.runtime.as_ref().ok_or_else(unavailable)?;
    let same_channel = state
        .cache
        .guild(guild)
        .and_then(|g| g.voice_states.get(&actor).and_then(|s| s.channel_id))
        .is_some_and(|c| c == runtime.channel);
    if !same_channel {
        return Err(WebError(
            StatusCode::FORBIDDEN,
            "Join the same voice channel as Music to control its timer.",
        ));
    }
    if edit.minutes.is_some_and(|m| !(1..=720).contains(&m))
        || edit.cancel && edit.minutes.is_some()
    {
        return Err(WebError(
            StatusCode::BAD_REQUEST,
            "Choose 1–720 minutes or cancel.",
        ));
    }
    let deadline = runtime::set_timer(session, edit.minutes, edit.cancel)
        .await
        .map_err(storage_error)?
        .ok_or_else(stopped)?;
    drop(sessions);
    Ok(Json(serde_json::json!({"sleep_until":deadline})))
}

/// What plays in a server right now, as the dashboard shows it.
async fn playing_now(bot: &Bot, guild: GuildId) -> Option<serde_json::Value> {
    let session = bot.sessions.lock().await.get(&guild).cloned()?;
    let station = &bot.catalog.stations[session.station];
    Some(serde_json::json!({
        "station": station.id,
        "track": station.tracks[session.current.load(Ordering::SeqCst)].title,
        "active": session.active.load(Ordering::SeqCst),
        "paused": session.paused.load(Ordering::SeqCst),
        "volume": session.volume.load(Ordering::SeqCst),
        "sleep_until": session.sleep_until.load(Ordering::SeqCst),
    }))
}

/// Read often by an open dashboard, so it skips the channels and the plan that
/// `expanded_settings` asks for.
async fn current_session(
    State(state): State<Arc<Dashboard>>,
    headers: HeaderMap,
    RoutePath(value): RoutePath<String>,
) -> WebResult<Json<serde_json::Value>> {
    let login = state.login(&headers, false).await?;
    let guild = GuildId::new(parse_id(&value)?);
    state.manager(guild, &login).await?;
    let session = playing_now(&state.bot, guild).await;
    Ok(Json(serde_json::json!({"session":session})))
}

fn storage_error(_: Error) -> WebError {
    WebError(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Music data could not be saved. Try again.",
    )
}

/// Voice and text channels the member can view, after role and member overwrites.
fn visible_channels<'a>(
    channels: impl IntoIterator<Item = &'a GuildChannel>,
    member: &Member,
    permissions_in: impl Fn(&GuildChannel, &Member) -> Permissions,
) -> Vec<&'a GuildChannel> {
    channels
        .into_iter()
        .filter(|c| matches!(c.kind, ChannelType::Voice | ChannelType::Text))
        .filter(|c| permissions_in(c, member).contains(Permissions::VIEW_CHANNEL))
        .collect()
}

/// New Auto-join and announcement choices must be visible to the saving manager;
/// an unchanged channel chosen earlier by someone else stays valid.
fn chosen_channels_visible(
    new: &ServerSettings,
    stored: &ServerSettings,
    visible: &std::collections::BTreeSet<u64>,
) -> bool {
    [
        (new.voice_channel, stored.voice_channel),
        (new.announcement_channel, stored.announcement_channel),
    ]
    .into_iter()
    .all(|(chosen, before)| chosen.is_none_or(|id| visible.contains(&id) || Some(id) == before))
}

/// Changing shared controls needs Premium. Taking a restriction off never does,
/// not even while the plan is unknown.
fn check_shared_controls(
    settings: &ServerSettings,
    stored: &ServerSettings,
    access: Option<crate::access::Access>,
) -> WebResult<()> {
    if access.is_some_and(|a| a.shared())
        || !settings.changes_shared_music_controls(stored)
        || settings.only_removes_restrictions(stored)
    {
        return Ok(());
    }
    Err(if access.is_none() {
        WebError(
            StatusCode::SERVICE_UNAVAILABLE,
            "Music plan access could not be checked. Try again.",
        )
    } else {
        WebError(
            StatusCode::FORBIDDEN,
            "These server controls require Vozen Premium.",
        )
    })
}

async fn expanded_settings(
    State(state): State<Arc<Dashboard>>,
    headers: HeaderMap,
    RoutePath(value): RoutePath<String>,
) -> WebResult<Json<serde_json::Value>> {
    let login = state.login(&headers, false).await?;
    let guild = GuildId::new(parse_id(&value)?);
    let (server, member) = state.manager_member(guild, &login).await?;
    let access = state.music_access(guild, &login).await.ok();
    let music_access = match access {
        Some(access) => serde_json::json!({"plan":access.name(),"personal":access.personal(),
            "shared":access.shared(),"radio_vote":state.bot.radio_vote_applies(access)}),
        // The resolver did not answer: show the page, keep Premium controls locked.
        None => serde_json::json!({"plan":"unknown","personal":false,"shared":false,"radio_vote":false}),
    };
    let settings = state
        .bot
        .settings
        .lock()
        .await
        .db
        .settings(guild.get())
        .map_err(storage_error)?;
    let roles: Vec<_> = server
        .roles
        .values()
        .filter(|r| r.id.get() != guild.get())
        .map(|r| serde_json::json!({"id":r.id.to_string(),"name":r.name}))
        .collect();
    let all = guild.channels(&state.http).await.map_err(|_| unavailable())?;
    let channels = visible_channels(all.values(), &member, |c, m| server.user_permissions_in(c, m))
        .into_iter()
        .map(|c| serde_json::json!({"id":c.id.to_string(),"name":c.name,"voice":c.kind==ChannelType::Voice}))
        .collect::<Vec<_>>();
    let session = playing_now(&state.bot, guild).await;
    Ok(Json(
        serde_json::json!({"settings":settings,"roles":roles,"channels":channels,"session":session,
            "music_access":music_access}),
    ))
}

async fn save_expanded(
    State(state): State<Arc<Dashboard>>,
    headers: HeaderMap,
    RoutePath(value): RoutePath<String>,
    Json(settings): Json<ServerSettings>,
) -> WebResult<Json<serde_json::Value>> {
    let login = state.login(&headers, true).await?;
    let guild = GuildId::new(parse_id(&value)?);
    let (server, member) = state.manager_member(guild, &login).await?;
    // A failed plan lookup only blocks the changes that need a known plan.
    let access = state.music_access(guild, &login).await.ok();
    let shared = access.is_some_and(|a| a.shared());
    let channels = guild
        .channels(&state.http)
        .await
        .map_err(|_| unavailable())?;
    let roles: std::collections::BTreeSet<u64> = server.roles.keys().map(|r| r.get()).collect();
    let voice: std::collections::BTreeSet<u64> = channels
        .values()
        .filter(|c| c.kind == ChannelType::Voice)
        .map(|c| c.id.get())
        .collect();
    let text: std::collections::BTreeSet<u64> = channels
        .values()
        .filter(|c| c.kind == ChannelType::Text)
        .map(|c| c.id.get())
        .collect();
    let stations: std::collections::BTreeSet<String> =
        state.bot.catalog.stations.iter().map(|s| s.id.clone()).collect();
    // Roles and channels deleted in Discord are dropped, so a stale id in a
    // locked Premium field cannot block every other save.
    let (settings, auto_join_off) =
        settings.without_missing_resources(&roles, &voice, &text, &stations);
    settings
        .validate(guild.get())
        .map_err(|message| WebError(StatusCode::BAD_REQUEST, message))?;
    if !state
        .bot
        .catalog
        .stations
        .iter()
        .any(|s| s.id == settings.default_station)
    {
        return Err(WebError(
            StatusCode::BAD_REQUEST,
            "Choose an available station.",
        ));
    }
    settings.validate_resources(guild.get(),&roles,&voice,&text,&stations).map_err(|_|WebError(StatusCode::BAD_REQUEST,"A selected channel, role or station is unavailable. Auto-join needs both a voice and text channel."))?;
    let visible = visible_channels(channels.values(), &member, |c, m| {
        server.user_permissions_in(c, m)
    })
    .into_iter()
    .map(|c| c.id.get())
    .collect();
    let stored = state
        .bot
        .settings
        .lock()
        .await
        .db
        .settings(guild.get())
        .map_err(storage_error)?;
    if !chosen_channels_visible(&settings, &stored, &visible) {
        return Err(WebError(
            StatusCode::BAD_REQUEST,
            "Choose Auto-join and announcement channels you can view.",
        ));
    }
    if stored.revision != settings.revision {
        return Err(WebError(
            StatusCode::CONFLICT,
            "Settings changed. Reload before saving.",
        ));
    }
    let (stored_live, _) = stored.without_missing_resources(&roles, &voice, &text, &stations);
    check_shared_controls(&settings, &stored_live, access)?;
    if settings.radio_mode == RadioMode::AutoJoin
        && stored.radio_mode != RadioMode::AutoJoin
        && !shared
    {
        return Err(if access.is_none() {
            WebError(
                StatusCode::SERVICE_UNAVAILABLE,
                "Music plan access could not be checked. Try again.",
            )
        } else {
            WebError(
                StatusCode::FORBIDDEN,
                "Auto-join needs Vozen Premium on this server.",
            )
        });
    }
    // The Top.gg vote only gates switching to 24/7; Auto-join is a Premium setting.
    if settings.radio_mode == RadioMode::Always && stored.radio_mode != RadioMode::Always {
        let Some(access) = access else {
            return Err(WebError(
                StatusCode::SERVICE_UNAVAILABLE,
                crate::access::VOTE_UNAVAILABLE,
            ));
        };
        if !state
            .bot
            .radio_vote_allowed(parse_id(&login.user.id)?, access)
            .await
            .map_err(|_| {
                WebError(
                    StatusCode::SERVICE_UNAVAILABLE,
                    crate::access::VOTE_UNAVAILABLE,
                )
            })?
        {
            return Err(WebError(
                StatusCode::FORBIDDEN,
                crate::access::VOTE_REQUIRED,
            ));
        }
    }
    // Match command lock order: session map, voice call, then settings storage.
    let sessions = state.bot.sessions.lock().await;
    let active = sessions.get(&guild).cloned();
    let call = active
        .as_ref()
        .and_then(|s| s.runtime.as_ref())
        .and_then(|r| r.voice.upgrade())
        .and_then(|v| v.get(guild));
    let voice_guard = if let Some(call) = &call {
        Some(call.lock().await)
    } else {
        None
    };
    let mut store = state.bot.settings.lock().await;
    let previous = store.db.settings(guild.get()).map_err(storage_error)?;
    if previous.revision != settings.revision {
        return Err(WebError(
            StatusCode::CONFLICT,
            "Settings changed. Reload before saving.",
        ));
    }
    let saved = store.save(guild.get(), settings).map_err(storage_error)?;
    crate::usage::record_setup(&store, guild);
    let mut warning = None;
    if let Some(s) = &active {
        *s.policy.lock().map_err(|_| unavailable())? = saved.skip.clone();
        s.reset_votes(s.generation.load(Ordering::SeqCst)).map_err(|_| unavailable())?;
        if shared && voice_guard.is_some() && s.active.load(Ordering::SeqCst) {
            let track =
                &state.bot.catalog.stations[s.station].tracks[s.current.load(Ordering::SeqCst)];
            if let Some(h) = s.handle.lock().map_err(|_| unavailable())?.as_ref()
                && h.set_volume(10.0_f32.powf(track.gain_db / 20.0) * saved.volume as f32 / 100.0)
                    .is_err()
            {
                warning = Some(
                    "The current recording could not update its volume. The saved volume applies to future recordings.",
                );
            }
        }
        // Without Premium the session keeps the fixed volume it started with.
        if shared {
            s.volume.store(saved.volume as usize, Ordering::SeqCst);
        }
        s.tips.store(saved.tips, Ordering::SeqCst);
    }
    if auto_join_off {
        warning = Some("Auto-join was turned off because its voice or text channel no longer exists.");
    }
    drop(store);
    drop(voice_guard);
    drop(sessions);
    if let Some(s) = active {
        player::refresh(&state.http, &state.bot.catalog, &s, false).await;
    }
    let session = playing_now(&state.bot, guild).await;
    Ok(Json(
        serde_json::json!({"settings":saved,"warning":warning,"session":session}),
    ))
}

async fn station_catalog(
    State(state): State<Arc<Dashboard>>,
    headers: HeaderMap,
) -> WebResult<Json<serde_json::Value>> {
    state.login(&headers, false).await?;
    let durations: HashMap<String, f64> = serde_json::from_str(include_str!("../web/track-durations.json"))
        .expect("Bundled track durations are valid JSON");
    let mut proposals: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("../web/station-proposals.json"))
            .expect("Bundled station proposals are valid JSON");
    proposals.retain(|p| !state.bot.catalog.stations.iter().any(|s| Some(s.id.as_str()) == p["id"].as_str()));
    Ok(Json(
        serde_json::json!({"stations":state.bot.catalog.stations.iter().map(|s|serde_json::json!({"id":s.id,"name":s.name,"cover":format!("/music/albums/{}-v1.webp",s.id),"tracks":s.tracks.iter().map(|t|serde_json::json!({"id":t.id,"title":t.title,"artist":t.artist,"source":t.source_url,"license":t.license,"duration_seconds":durations.get(&t.id),"thumbnail":t.cover.as_ref().and_then(|p| p.file_stem()).and_then(|n|n.to_str()).map(|n|format!("/music/thumbnails/{n}.webp"))})).collect::<Vec<_>>()})).collect::<Vec<_>>(),"pending":(["night","rain","sleep"].into_iter().filter(|id| !state.bot.catalog.stations.iter().any(|s| s.id == *id)).collect::<Vec<_>>()),"proposals":proposals}),
    ))
}

async fn track_listening(
    State(state): State<Arc<Dashboard>>,
    headers: HeaderMap,
    RoutePath(value): RoutePath<String>,
) -> WebResult<Json<serde_json::Value>> {
    let login = state.login(&headers, false).await?;
    let guild = GuildId::new(parse_id(&value)?);
    state.manager(guild, &login).await?;
    let store = state.bot.settings.lock().await;
    let enabled = store
        .db
        .settings(guild.get())
        .map_err(storage_error)?
        .statistics;
    let top = if enabled {
        store.db.top_track(guild.get()).map_err(storage_error)?
    } else {
        None
    };
    drop(store);
    let top = top.map(|(id, seconds, total_seconds)| {
        let recording = state.bot.catalog.stations.iter().find_map(|station| {
            station.tracks.iter().find(|track| track.id == id).map(|track| (station, track))
        });
        let (title, artist, cover) = recording.map_or_else(
            || ("Unavailable track", None, None),
            |(station, track)| {
                let cover = track.cover.as_ref().and_then(|path| path.file_name())
                    .and_then(|name| name.to_str())
                    .map(|name| format!("/music/covers/{name}"))
                    .unwrap_or_else(|| format!("/music/albums/{}-v1.webp", station.id));
                (track.title.as_str(), Some(track.artist.as_str()), Some(cover))
            },
        );
        serde_json::json!({"title":title,"artist":artist,"cover":cover,"seconds":seconds,"total_seconds":total_seconds})
    });
    Ok(Json(serde_json::json!({"enabled":enabled,"top":top})))
}

async fn personal_member(
    state: &Dashboard,
    headers: &HeaderMap,
    guild: GuildId,
    write: bool,
) -> WebResult<Login> {
    let login = state.login(headers, write).await?;
    if state.bot.guild.is_some_and(|g| g != guild) || state.cache.guild(guild).is_none() {
        return Err(WebError(
            StatusCode::NOT_FOUND,
            "Music is not installed in this server.",
        ));
    }
    guild
        .member(&state.http, UserId::new(parse_id(&login.user.id)?))
        .await
        .map_err(|_| {
            WebError(
                StatusCode::FORBIDDEN,
                "Server membership could not be verified.",
            )
        })?;
    Ok(login)
}

async fn personal(
    State(state): State<Arc<Dashboard>>,
    headers: HeaderMap,
    RoutePath(value): RoutePath<String>,
) -> WebResult<Json<serde_json::Value>> {
    let g = GuildId::new(parse_id(&value)?);
    let login = personal_member(&state, &headers, g, false).await?;
    let u = parse_id(&login.user.id)?;
    let store = state.bot.settings.lock().await;
    let (privacy, seconds) = store.db.privacy(g.get(), u).map_err(storage_error)?;
    let ratings = store
        .db
        .ratings(g.get(), &std::collections::BTreeSet::from([u]))
        .map_err(storage_error)?;
    Ok(Json(
        serde_json::json!({"privacy":privacy,"seconds":seconds,"ratings":ratings.get(&u)}),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PersonalEdit {
    privacy: Option<Privacy>,
    erase_statistics: Option<bool>,
    clear_ratings: Option<bool>,
    track: Option<String>,
    rating: Option<i8>,
}
async fn save_personal(
    State(state): State<Arc<Dashboard>>,
    headers: HeaderMap,
    RoutePath(value): RoutePath<String>,
    Json(edit): Json<PersonalEdit>,
) -> WebResult<Json<serde_json::Value>> {
    let g = GuildId::new(parse_id(&value)?);
    let login = personal_member(&state, &headers, g, true).await?;
    let u = parse_id(&login.user.id)?;
    if let Some(id) = &edit.track
        && (!state
            .bot
            .catalog
            .stations
            .iter()
            .flat_map(|s| &s.tracks)
            .any(|t| &t.id == id)
            || !edit.rating.is_some_and(|r| (-1..=1).contains(&r)))
    {
        return Err(WebError(
            StatusCode::BAD_REQUEST,
            "Choose a valid recording and rating.",
        ));
    }
    let store = state.bot.settings.lock().await;
    if let Some(id) = &edit.track {
        store
            .db
            .rate(g.get(), u, id, edit.rating.unwrap_or(0))
            .map_err(storage_error)?;
    }
    if edit.clear_ratings == Some(true) {
        store.db.clear_ratings(g.get(), u).map_err(storage_error)?;
    }
    let erase = edit.erase_statistics == Some(true);
    if edit.privacy.is_some() || erase {
        store
            .db
            .set_privacy(
                g.get(),
                u,
                if erase {
                    Privacy::default()
                } else {
                    edit.privacy.unwrap_or_default()
                },
                erase,
            )
            .map_err(storage_error)?;
    }
    Ok(Json(serde_json::json!({"saved":true})))
}

/// Deletes what Music stores about the signed-in person in every server. It
/// asks for no membership, so it also covers servers the person has left.
async fn erase_everywhere(
    State(state): State<Arc<Dashboard>>,
    headers: HeaderMap,
) -> WebResult<StatusCode> {
    let login = state.login(&headers, true).await?;
    let user = parse_id(&login.user.id)?;
    state
        .bot
        .settings
        .lock()
        .await
        .db
        .delete_member_data(user)
        .map_err(storage_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn community(
    State(state): State<Arc<Dashboard>>,
    headers: HeaderMap,
    RoutePath(value): RoutePath<String>,
) -> WebResult<Json<serde_json::Value>> {
    let guild = GuildId::new(parse_id(&value)?);
    personal_member(&state, &headers, guild, false).await?;
    let store = state.bot.settings.lock().await;
    let rows = if store
        .db
        .settings(guild.get())
        .map_err(storage_error)?
        .statistics
    {
        store.db.leaderboard(guild.get()).map_err(storage_error)?
    } else {
        vec![]
    };
    // Every command needs this lock, so Discord is asked without it.
    drop(store);
    let users = rows.iter().filter_map(|(user, _)| parse_id(user).ok());
    let names = member_names(&state, guild, users.collect()).await;
    Ok(Json(serde_json::json!({"rows":rows,"names":names})))
}

const NAME_LOOKUPS: usize = 4;
/// For all the lookups of one leaderboard together.
const NAME_WAIT: Duration = Duration::from_secs(4);
const NAME_KEPT: Duration = Duration::from_secs(600);
const NAME_RETRY: Duration = Duration::from_secs(60);
const MAX_NAMES: usize = 2000;

/// The name each member shows in this server, or `None` if Discord did not tell.
/// Music connects without the members intent, so the gateway cache lacks them.
/// They are kept in memory only, and used again for at most ten minutes.
async fn member_names(
    state: &Dashboard,
    guild: GuildId,
    users: Vec<u64>,
) -> HashMap<u64, Option<String>> {
    let now = Instant::now();
    let mut names = HashMap::new();
    {
        let kept = state.names.lock().await;
        for user in &users {
            if let Some((name, _)) = kept.get(&(guild, *user)).filter(|(_, until)| *until > now) {
                names.insert(*user, name.clone());
            }
        }
    }
    let missing: Vec<_> = users
        .into_iter()
        .filter(|user| !names.contains_key(user))
        .collect();
    if missing.is_empty() {
        return names;
    }
    let mut found = HashMap::new();
    let mut waiting = missing.iter().copied();
    // Names that arrived before the time is up are kept.
    let _ = tokio::time::timeout(NAME_WAIT, async {
        let mut lookups = tokio::task::JoinSet::new();
        loop {
            while lookups.len() < NAME_LOOKUPS
                && let Some(user) = waiting.next()
            {
                let http = state.http.clone();
                lookups.spawn(async move { (user, guild.member(&http, UserId::new(user)).await) });
            }
            match lookups.join_next().await {
                Some(Ok((user, Ok(member)))) => {
                    found.insert(user, member.display_name().to_owned());
                }
                Some(_) => {}
                None => break,
            }
        }
    })
    .await;
    let mut kept = state.names.lock().await;
    kept.retain(|_, (_, until)| *until > now);
    if kept.len() + missing.len() > MAX_NAMES {
        kept.clear();
    }
    for user in missing {
        let name = found.remove(&user);
        let time = if name.is_some() {
            NAME_KEPT
        } else {
            NAME_RETRY
        };
        kept.insert((guild, user), (name.clone(), now + time));
        names.insert(user, name);
    }
    names
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileEdit {
    nick: Option<String>,
    avatar: Option<String>,
    banner: Option<String>,
    reset: Option<bool>,
}
const PROFILE_POLICY: &str = include_str!("../web/profile-policy.json");

fn normalized_profile_text(value: &str) -> String {
    value
        .chars()
        .flat_map(char::to_lowercase)
        .filter_map(|c| {
            let c = match c {
                '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap(),
                other => other,
            };
            Some(match c {
                '0' | 'ο' | 'о' | 'ò' | 'ó' | 'ô' | 'õ' | 'ö' => 'o',
                '1' | '!' | 'і' | 'í' | 'ì' | 'î' | 'ï' => 'i',
                '3' | 'е' | 'é' | 'è' | 'ê' | 'ë' => 'e',
                '4' | '@' | 'а' | 'à' | 'á' | 'â' | 'ã' | 'ä' => 'a',
                '5' | '$' => 's',
                '7' | 'τ' | 'т' => 't',
                'ç' | 'с' => 'c',
                'ù' | 'ú' | 'û' | 'ü' => 'u',
                'ñ' => 'n',
                'ɡ' => 'g',
                c if c.is_ascii_alphanumeric() => c,
                _ => return None,
            })
        })
        .collect()
}

fn validate_profile_text(edit: &ProfileEdit) -> WebResult<()> {
    if edit.reset == Some(true) {
        return Ok(());
    }
    if edit.nick.as_ref().is_some_and(|v| {
        v.chars().count() > 32
            || (!v.is_empty() && v.trim().is_empty())
            || v.chars().any(|c| c.is_control())
    }) {
        return Err(WebError(
            StatusCode::BAD_REQUEST,
            "Use a display name up to 32 characters without line breaks. Leave the name empty to use Vozen Music.",
        ));
    }
    let policy: serde_json::Value =
        serde_json::from_str(PROFILE_POLICY).expect("Bundled profile policy is valid JSON");
    if let Some(text) = edit.nick.as_deref() {
        let compact = normalized_profile_text(text);
        let words: Vec<_> = text
            .split(|c: char| !c.is_alphanumeric())
            .map(normalized_profile_text)
            .collect();
        if policy["blocked_terms"]
            .as_array()
            .unwrap()
            .iter()
            .any(|term| compact.contains(term.as_str().unwrap()))
            || policy["blocked_words"]
                .as_array()
                .unwrap()
                .iter()
                .any(|term| {
                    words.iter().any(|word| word == term.as_str().unwrap())
                        || compact == term.as_str().unwrap()
                })
        {
            return Err(WebError(
                StatusCode::BAD_REQUEST,
                "Choose a different name or description. Discriminatory slurs and hate slogans are not allowed.",
            ));
        }
    }
    Ok(())
}
fn animated_image(bytes: &[u8]) -> bool {
    let png = bytes.starts_with(b"\x89PNG\r\n\x1a\n");
    let webp = bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP";
    if !png && !webp {
        return false;
    }
    let mut offset = if png { 8 } else { 12 };
    while offset + 12 <= bytes.len() {
        let (kind, length) = if png {
            (
                &bytes[offset + 4..offset + 8],
                u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize,
            )
        } else {
            (
                &bytes[offset..offset + 4],
                u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize,
            )
        };
        if png && kind == b"acTL" || webp && (kind == b"ANIM" || kind == b"ANMF") {
            return true;
        }
        let overhead = if png { 12 } else { 8 + (length % 2) };
        let Some(next) = offset
            .checked_add(length)
            .and_then(|n| n.checked_add(overhead))
        else {
            return false;
        };
        offset = next;
    }
    false
}

fn profile_image(data: &str, max_side: u32) -> Result<String, Error> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use image::ImageDecoder;
    if data.len() > 2_800_000 {
        return Err("Image exceeds 2 MB.".into());
    }
    let encoded = data
        .split_once(",")
        .filter(|(p, _)| {
            matches!(
                *p,
                "data:image/png;base64" | "data:image/jpeg;base64" | "data:image/webp;base64"
            )
        })
        .ok_or("Upload a PNG, JPEG or WebP image.")?
        .1;
    let bytes = STANDARD.decode(encoded)?;
    if bytes.len() > 2 * 1024 * 1024 || animated_image(&bytes) {
        return Err("Choose a static image up to 2 MB.".into());
    }
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    // `ImageReader::decode` counts the pixels against `max_alloc`; a decoder
    // taken out of it does not.
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    // The upload is encoded again without its metadata, so a rotation that is
    // only noted there has to be applied to the pixels.
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let decoded = image::DynamicImage::from_decoder(decoder)?;
    // Discord shows avatars and banners well below 4096 px: fit large uploads
    // instead of rejecting photos whose lossless PNG would exceed 2 MB.
    let mut decoded = if decoded.width() > max_side || decoded.height() > max_side {
        decoded.resize(max_side, max_side, image::imageops::FilterType::Lanczos3)
    } else {
        decoded
    };
    decoded.apply_orientation(orientation);
    let mut png = std::io::Cursor::new(Vec::new());
    decoded.write_to(&mut png, image::ImageFormat::Png)?;
    if png.get_ref().len() <= 2 * 1024 * 1024 {
        return Ok(format!(
            "data:image/png;base64,{}",
            STANDARD.encode(png.into_inner())
        ));
    }
    // Photos without transparency still fit as a high-quality JPEG.
    let mut jpeg = std::io::Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode_image(&decoded.to_rgb8())?;
    if jpeg.get_ref().len() > 2 * 1024 * 1024 {
        return Err("The processed image exceeds 2 MB. Use a smaller image.".into());
    }
    Ok(format!(
        "data:image/jpeg;base64,{}",
        STANDARD.encode(jpeg.into_inner())
    ))
}
async fn bot_profile(
    State(state): State<Arc<Dashboard>>,
    headers: HeaderMap,
    RoutePath(value): RoutePath<String>,
) -> WebResult<Json<serde_json::Value>> {
    let login = state.login(&headers, false).await?;
    let g = GuildId::new(parse_id(&value)?);
    state.manager(g, &login).await?;
    let bot_id = state.cache.current_user().id;
    let response = state
        .client
        .get(format!("{API}/guilds/{g}/members/{bot_id}"))
        .header("Authorization", state.http.token())
        .send()
        .await
        .map_err(|_| unavailable())?;
    if !response.status().is_success() {
        return Err(unavailable());
    }
    let member: serde_json::Value = response.json().await.map_err(|_| unavailable())?;
    Ok(Json(
        serde_json::json!({"nick":member["nick"],"bio":member["bio"],"avatar":member["avatar"],"banner":member["banner"],"bot_id":bot_id.to_string(),"default_name":state.cache.current_user().name,"default_avatar_url":state.cache.current_user().avatar_url().unwrap_or_else(||"/music/avatar.png".into()),"policy":serde_json::from_str::<serde_json::Value>(PROFILE_POLICY).map_err(|_|unavailable())?}),
    ))
}
/// Says why Discord refused a profile change, as far as its status tells.
fn profile_refusal(status: StatusCode, nick_sent: bool) -> WebError {
    match status {
        StatusCode::FORBIDDEN if nick_sent => WebError(
            StatusCode::FORBIDDEN,
            "Music needs the Change Nickname permission to change its name in this server.",
        ),
        StatusCode::TOO_MANY_REQUESTS => WebError(
            StatusCode::TOO_MANY_REQUESTS,
            "Discord is limiting profile changes. Try again in a few minutes.",
        ),
        _ => WebError(
            StatusCode::BAD_GATEWAY,
            "Discord did not apply the profile. Check permissions and try again later.",
        ),
    }
}
/// The fields that restore the original profile. Removing a name needs a permission
/// that the images do not, so it is asked for only when there is a name.
async fn profile_reset(
    http: &Http,
    guild: GuildId,
    bot_id: UserId,
) -> serde_json::Map<String, serde_json::Value> {
    let unnamed = http
        .get_member(guild, bot_id)
        .await
        .is_ok_and(|member| member.nick.is_none());
    ["nick", "avatar", "banner"]
        .into_iter()
        .filter(|field| !unnamed || *field != "nick")
        .map(|field| (field.to_owned(), serde_json::Value::Null))
        .collect()
}
async fn save_bot_profile(
    State(state): State<Arc<Dashboard>>,
    headers: HeaderMap,
    RoutePath(value): RoutePath<String>,
    Json(edit): Json<ProfileEdit>,
) -> WebResult<Json<serde_json::Value>> {
    let login = state.login(&headers, true).await?;
    let g = GuildId::new(parse_id(&value)?);
    state.manager(g, &login).await?;
    if edit.reset != Some(true)
        && (edit.avatar.is_some() || edit.banner.is_some())
        && !state.music_access(g, &login).await?.shared()
    {
        return Err(WebError(StatusCode::FORBIDDEN, "Custom bot artwork requires Vozen Premium."));
    }
    validate_profile_text(&edit)?;
    let mut body = serde_json::Map::new();
    if edit.reset == Some(true) {
        let bot_id = state.cache.current_user().id;
        body = profile_reset(&state.http, g, bot_id).await;
    } else {
        if let Some(v) = edit.nick {
            body.insert(
                "nick".into(),
                if v.is_empty() {
                    serde_json::Value::Null
                } else {
                    v.into()
                },
            );
        }
        // The shared upload slot only covers decoding, after the manager and plan
        // checks, and is released before the Discord request.
        let permit = if edit.avatar.is_some() || edit.banner.is_some() {
            Some(PROFILE_UPLOADS.try_acquire().map_err(|_| {
                WebError(
                    StatusCode::TOO_MANY_REQUESTS,
                    "Profile uploads are busy. Try again shortly.",
                )
            })?)
        } else {
            None
        };
        for (field, data, max_side) in [("avatar", edit.avatar, 1024), ("banner", edit.banner, 2048)] {
            if let Some(data) = data {
                let image=tokio::task::spawn_blocking(move||profile_image(&data, max_side)).await.map_err(|_|unavailable())?.map_err(|_|WebError(StatusCode::BAD_REQUEST,"Choose a valid static PNG, JPEG or WebP image up to 2 MB and 4096 pixels."))?;
                body.insert(field.into(), image.into());
            }
        }
        drop(permit);
    }
    let response = state
        .client
        .patch(format!("{API}/guilds/{g}/members/@me"))
        .header("Authorization", state.http.token())
        .json(&body)
        .send()
        .await
        .map_err(|_| unavailable())?;
    if !response.status().is_success() {
        return Err(profile_refusal(response.status(), body.contains_key("nick")));
    }
    Ok(Json(serde_json::json!({"saved":true})))
}

#[cfg(test)]
mod expansion_web_tests {
    use super::*;
    #[test]
    fn a_refused_profile_names_the_reason_the_status_gives() {
        let denied = profile_refusal(StatusCode::FORBIDDEN, true);
        assert_eq!(denied.0, StatusCode::FORBIDDEN);
        assert!(denied.1.contains("Change Nickname"));
        // New images do not need that permission.
        let image = profile_refusal(StatusCode::FORBIDDEN, false);
        assert_eq!(image.0, StatusCode::BAD_GATEWAY);
        assert!(!image.1.contains("Change Nickname"));
        let limited = profile_refusal(StatusCode::TOO_MANY_REQUESTS, false);
        assert_eq!(limited.0, StatusCode::TOO_MANY_REQUESTS);
        assert!(limited.1.contains("Try again in a few minutes"));
        assert_eq!(
            profile_refusal(StatusCode::INTERNAL_SERVER_ERROR, true).0,
            StatusCode::BAD_GATEWAY
        );
    }
    #[tokio::test]
    async fn dashboard_timer_rejects_stopped_and_replaced_sessions() {
        let state = tests::fixture();
        let guild = GuildId::new(1);
        let actor = UserId::new(123);
        let channel = ChannelId::new(2);
        let mut cached_guild = Guild::default();
        cached_guild.id = guild;
        cached_guild.voice_states.insert(actor, serde_json::from_value(serde_json::json!({
            "guild_id":"1","channel_id":"2","user_id":"123","session_id":"fixture",
            "deaf":false,"mute":false,"self_deaf":false,"self_mute":false,"self_video":false,"suppress":false
        })).unwrap());
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(cached_guild).unwrap()).unwrap();
        state.cache.update(&mut event);
        let legacy = std::env::temp_dir().join(format!("music-timer-{}.json", nonce()));
        let settings = Arc::new(Mutex::new(SettingsStore::load(legacy.clone()).unwrap()));
        let mut session = Session::new(0, 0, 1, SkipSettings::default(), None);
        session.runtime = Some(Arc::new(runtime::Runtime {
            guild,
            channel,
            text: channel,
            cache: state.cache.clone(),
            http: state.http.clone(),
            settings: settings.clone(),
            voice: Weak::new(),
            quality: Arc::default(),
            quality_retry: Arc::default(),
            recovery: Arc::default(),
        }));
        let session = Arc::new(session);
        let mut intent = vozen_music::expansion::PlaybackIntent {
            guild: guild.get(),
            channel: channel.get(),
            text_channel: channel.get(),
            station: "lofi".into(),
            track: "first".into(),
            active: true,
            sleep_until: None,
        };
        settings.lock().await.db.intent(&intent).unwrap();
        state.bot.sessions.lock().await.insert(guild, session.clone());
        let update = || TimerEdit { minutes: Some(1), cancel: false };
        let response = apply_playback_timer(&state, guild, &session, actor, update())
            .await
            .ok()
            .unwrap();
        let deadline = response.0["sleep_until"].as_u64().unwrap();
        assert_eq!(settings.lock().await.db.intents().unwrap()[0].sleep_until, Some(deadline as i64));
        assert_eq!(settings.lock().await.db.intents().unwrap()[0].track, "first");

        let connection = rusqlite::Connection::open(legacy.with_extension("sqlite3")).unwrap();
        connection.execute_batch("CREATE TRIGGER reject_timer BEFORE UPDATE ON playback
            BEGIN SELECT RAISE(ABORT, 'test write failure'); END;").unwrap();
        assert_eq!(runtime::set_timer(&session, None, false).await.unwrap(), Some(deadline as usize));
        assert!(runtime::set_timer(&session, None, true).await.is_err());
        assert_eq!(session.sleep_until.load(Ordering::SeqCst), deadline as usize);
        assert_eq!(settings.lock().await.db.intents().unwrap()[0].sleep_until, Some(deadline as i64));
        connection.execute_batch("DROP TRIGGER reject_timer").unwrap();

        for replace in [false, true] {
            let mut sessions = state.bot.sessions.lock().await;
            sessions.insert(guild, session.clone());
            session.active.store(true, Ordering::SeqCst);
            let request = apply_playback_timer(&state, guild, &session, actor, update());
            tokio::pin!(request);
            tokio::select! {
                biased;
                _ = &mut request => panic!("Timer completed while the session lock was held"),
                _ = std::future::ready(()) => {}
            }
            session.active.store(false, Ordering::SeqCst);
            intent.active = replace;
            intent.track = if replace { "replacement" } else { "stopped" }.into();
            settings.lock().await.db.intent(&intent).unwrap();
            if replace {
                sessions.insert(guild, Arc::new(Session::new(0, 0, 2, SkipSettings::default(), None)));
            } else {
                sessions.remove(&guild);
            }
            drop(sessions);
            assert_eq!(request.await.err().unwrap().0, StatusCode::CONFLICT);
            let stored = &settings.lock().await.db.intents().unwrap()[0];
            assert_eq!(stored.active, replace);
            assert_eq!(stored.track, intent.track);
            assert_eq!(stored.sleep_until, None);
        }
    }

    #[test]
    fn profile_text_rejects_slurs_before_discord_and_preserves_normal_names() {
        for name in [
            "nigger",
            "NIGGER",
            "n1gg3r",
            "n.i.g.g.e.r",
            "n i g g e r",
            "ｎｉｇｇｅｒ",
            "n\u{200b}igger",
            "nіggеr",
            "faggot",
            "white power",
            "   ",
            "Music\nBot",
            &"x".repeat(33),
        ] {
            let edit: ProfileEdit =
                serde_json::from_value(serde_json::json!({"nick":name})).unwrap();
            assert!(
                validate_profile_text(&edit).is_err(),
                "Invalid profile text was accepted"
            );
        }
        for name in [
            "",
            "Vozen Music",
            "Night Radio",
            "Nigel",
            "Niger Music",
            "Pakistan Radio",
            "Scunthorpe",
            "Música da chuva",
            "音楽",
            "DJ 🌧️",
        ] {
            let edit: ProfileEdit =
                serde_json::from_value(serde_json::json!({"nick":name})).unwrap();
            assert!(
                validate_profile_text(&edit).is_ok(),
                "Ordinary profile text was rejected"
            );
        }
        let reset: ProfileEdit =
            serde_json::from_value(serde_json::json!({"reset":true,"nick":"nigger"})).unwrap();
        assert!(validate_profile_text(&reset).is_ok());
    }
    #[test]
    fn profile_description_cannot_be_changed_or_reset() {
        for payload in [
            serde_json::json!({"bio":"A new description"}),
            serde_json::json!({"bio":null}),
            serde_json::json!({"reset":true,"bio":""}),
        ] {
            assert!(serde_json::from_value::<ProfileEdit>(payload).is_err());
        }
    }
    use tower::ServiceExt;
    #[tokio::test]
    async fn every_new_resource_requires_a_session_and_csrf() {
        use axum::{body::Body, http::Request};
        let app = router(super::tests::fixture());
        for suffix in [
            "server-settings",
            "personal",
            "community",
            "session",
            "profile",
        ] {
            let path = format!("/music/api/guilds/1524199248248176751/{suffix}");
            let r = app
                .clone()
                .oneshot(Request::builder().uri(&path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{suffix}");
            if !matches!(suffix, "community" | "session") {
                let r = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(&path)
                            .method("PUT")
                            .header("content-type", "application/json")
                            .header("cookie", "__Secure-vozen_music=test-session")
                            .body(Body::from("{}"))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(r.status(), StatusCode::FORBIDDEN, "{suffix}");
            }
        }
        let r = app
            .oneshot(
                Request::builder()
                    .uri("/music/api/guilds/1524199248248176751/playback")
                    .method("PUT")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"cancel":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }
    #[tokio::test]
    async fn a_person_can_delete_their_data_in_servers_they_left() {
        use axum::{body::Body, http::Request};
        let state = super::tests::fixture();
        // Neither server is in the cache, so Music and the person may have left them.
        for guild in [41, 42] {
            for user in [123, 456] {
                let store = state.bot.settings.lock().await;
                store.db.rate(guild, user, "a", 1).unwrap();
                let shown = Privacy {
                    enabled: true,
                    visible: true,
                };
                store.db.set_privacy(guild, user, shown, false).unwrap();
            }
        }
        let app = router(state.clone());
        let erase = |cookie: &'static str, csrf: &'static str| {
            app.clone().oneshot(
                Request::builder()
                    .uri("/music/api/me/erase")
                    .method("POST")
                    .header("cookie", cookie)
                    .header("origin", "https://api.vozen.org")
                    .header("x-csrf-token", csrf)
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let session = "__Secure-vozen_music=test-session";
        let response = erase("other=1", "test-csrf").await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = erase(session, "wrong").await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let store = state.bot.settings.lock().await;
        assert!(store.db.privacy(41, 123).unwrap().0.enabled);
        drop(store);

        let response = erase(session, "test-csrf").await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let store = state.bot.settings.lock().await;
        for guild in [41, 42] {
            assert!(!store.db.privacy(guild, 123).unwrap().0.enabled);
            assert!(store.db.privacy(guild, 456).unwrap().0.enabled);
            let ratings = store.db.ratings(guild, &[123, 456].into()).unwrap();
            assert!(ratings.get(&123).is_none_or(|tracks| tracks.is_empty()));
            assert_eq!(ratings[&456].len(), 1);
        }
    }
    #[tokio::test]
    async fn write_routes_check_the_session_before_parsing_json() {
        use axum::{body::Body, http::Request};
        for route in ["settings", "playback", "server-settings", "personal"] {
            let response = router(super::tests::fixture())
                .oneshot(
                    Request::builder()
                        .uri(format!("/music/api/guilds/1524199248248176751/{route}"))
                        .method("PUT")
                        .header("content-type", "application/json")
                        .body(Body::from("not JSON"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{route}");
        }
    }
    #[test]
    fn shared_controls_need_premium_unless_a_restriction_is_removed() {
        use crate::access::Access;
        let stored = ServerSettings {
            voice_channel: Some(4),
            ..ServerSettings::default()
        };
        let removed = ServerSettings {
            voice_channel: None,
            ..stored.clone()
        };
        let moved = ServerSettings {
            voice_channel: Some(6),
            ..stored.clone()
        };
        let refusal = |settings: &ServerSettings, access| {
            check_shared_controls(settings, &stored, access)
                .err()
                .map(|error| error.0)
        };
        for access in [
            None,
            Some(Access::Free),
            Some(Access::Plus),
            Some(Access::Premium),
        ] {
            assert_eq!(refusal(&stored, access), None);
            assert_eq!(refusal(&removed, access), None);
        }
        assert_eq!(refusal(&moved, None), Some(StatusCode::SERVICE_UNAVAILABLE));
        assert_eq!(
            refusal(&moved, Some(Access::Free)),
            Some(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            refusal(&moved, Some(Access::Plus)),
            Some(StatusCode::FORBIDDEN)
        );
        assert_eq!(refusal(&moved, Some(Access::Premium)), None);
    }
    /// A server that the signed-in person owns, with local answers for Discord's.
    async fn owned_server() -> (Arc<Dashboard>, tokio::task::JoinHandle<()>) {
        use axum::{body::Body, http::Request};
        let mut guild = Guild::default();
        guild.id = GuildId::new(1);
        guild.owner_id = UserId::new(123);
        let mut event: GuildCreateEvent =
            serde_json::from_value(serde_json::to_value(guild.clone()).unwrap()).unwrap();
        let server = serde_json::to_value(PartialGuild::from(guild)).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let replies = Router::new().fallback(move |request: Request<Body>| {
            let path = request.uri().path();
            let known = path.ends_with("/members/123") || path.ends_with("/members/456");
            let status = if path.contains("/members/") && !known {
                StatusCode::INTERNAL_SERVER_ERROR
            } else {
                StatusCode::OK
            };
            let reply = if path.ends_with("/members/456") {
                serde_json::json!({
                    "user":{"id":"456","username":"owl","discriminator":"0","avatar":null,"bot":false},
                    "nick":"Night owl",
                    "roles":[],"joined_at":null,"deaf":false,"mute":false,"flags":0
                })
            } else if path.ends_with("/members/123") {
                serde_json::json!({
                    "user":{"id":"123","username":"Owner","discriminator":"0","avatar":null,"bot":false},
                    "roles":[],"joined_at":null,"deaf":false,"mute":false,"flags":0
                })
            } else if path.ends_with("/channels") {
                serde_json::json!([
                    {"id":"4","guild_id":"1","type":2,"name":"Lounge"},
                    {"id":"5","guild_id":"1","type":0,"name":"music"}
                ])
            } else {
                server.clone()
            };
            async move { (status, Json(reply)) }
        });
        let discord = tokio::spawn(async move { axum::serve(listener, replies).await.unwrap() });

        let mut state = super::tests::fixture();
        state.cache.update(&mut event);
        let dashboard = Arc::get_mut(&mut state).unwrap();
        dashboard.http = Arc::new(
            serenity::http::HttpBuilder::new("synthetic-token")
                .proxy(format!("http://{address}"))
                .ratelimiter_disabled(true)
                .build(),
        );
        let catalog = serde_json::from_value(serde_json::json!({"stations":[{
            "id":"lofi","name":"Lofi","tracks":[{
                "id":"first","title":"First light","artist":"a","file":"first.ogg",
                "source_url":"","license":"","license_evidence":"",
                "instrumental":true,"instrumental_evidence":"","approved":true}]}]}))
        .unwrap();
        Arc::get_mut(&mut dashboard.bot).unwrap().catalog = Arc::new(catalog);
        (state, discord)
    }
    #[tokio::test]
    async fn the_dashboard_reads_what_plays_now_after_a_save_and_on_its_own() {
        use axum::{body::Body, http::Request};
        let (state, discord) = owned_server().await;
        let app = router(state.clone());
        let send = async |method: &str, suffix: &str, body: String| {
            let request = Request::builder()
                .uri(format!("/music/api/guilds/1/{suffix}"))
                .method(method)
                .header("content-type", "application/json")
                .header("cookie", "__Secure-vozen_music=test-session")
                .header("origin", "https://api.vozen.org")
                .header("x-csrf-token", "test-csrf")
                .body(Body::from(body))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{method} {suffix}");
            let body = axum::body::to_bytes(response.into_body(), 100_000)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["session"].take()
        };
        let settings = ServerSettings {
            volume: 30,
            ..ServerSettings::default()
        };
        let settings = serde_json::to_string(&settings).unwrap();
        assert!(send("GET", "session", String::new()).await.is_null());

        let session = Arc::new(Session::new(0, 0, 1, SkipSettings::default(), None));
        session.sleep_until.store(1_900_000_000, Ordering::SeqCst);
        state
            .bot
            .sessions
            .lock()
            .await
            .insert(GuildId::new(1), session.clone());
        let playing = |volume: u8, paused: bool| {
            serde_json::json!({"station":"lofi","track":"First light","active":true,
                "paused":paused,"volume":volume,"sleep_until":1_900_000_000})
        };
        assert_eq!(
            send("GET", "session", String::new()).await,
            playing(100, false)
        );
        assert_eq!(
            send("PUT", "server-settings", settings).await,
            playing(30, false)
        );
        session.paused.store(true, Ordering::SeqCst);
        assert_eq!(
            send("GET", "session", String::new()).await,
            playing(30, true)
        );
        assert_eq!(
            send("GET", "server-settings", String::new()).await,
            playing(30, true)
        );
        discord.abort();
    }
    #[tokio::test]
    async fn the_leaderboard_names_members_and_still_answers_without_a_name() {
        use axum::{body::Body, http::Request};
        let (state, discord) = owned_server().await;
        {
            let mut store = state.bot.settings.lock().await;
            let settings = ServerSettings {
                statistics: true,
                ..ServerSettings::default()
            };
            store.save(1, settings).unwrap();
            let shown = Privacy {
                enabled: true,
                visible: true,
            };
            for user in [123, 456, 789] {
                store.db.set_privacy(1, user, shown.clone(), false).unwrap();
            }
        }
        let response = router(state.clone())
            .oneshot(
                Request::builder()
                    .uri("/music/api/guilds/1/community")
                    .header("cookie", "__Secure-vozen_music=test-session")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 100_000)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({
                "rows":[["123",0],["456",0],["789",0]],
                "names":{"123":"Owner","456":"Night owl","789":null}
            })
        );
        // Discord is asked again only once the time of a kept name is up.
        let now = Instant::now();
        for (until, expected) in [(now + NAME_KEPT, "Kept"), (now, "Night owl")] {
            let kept = (Some("Kept".to_owned()), until);
            state
                .names
                .lock()
                .await
                .insert((GuildId::new(1), 456), kept);
            let names = member_names(&state, GuildId::new(1), vec![456]).await;
            assert_eq!(names[&456].as_deref(), Some(expected));
        }
        discord.abort();
    }
    #[tokio::test]
    async fn restoring_the_profile_removes_a_name_only_when_there_is_one() {
        let (state, discord) = owned_server().await;
        let images = serde_json::json!({"avatar":null,"banner":null});
        let everything = serde_json::json!({"nick":null,"avatar":null,"banner":null});
        // The last one gets no answer from Discord, so the name may be there.
        for (bot_id, expected) in [(123, &images), (456, &everything), (789, &everything)] {
            let body = profile_reset(&state.http, GuildId::new(1), UserId::new(bot_id)).await;
            assert_eq!(serde_json::Value::Object(body), *expected, "{bot_id}");
        }
        discord.abort();
    }
    #[tokio::test]
    async fn a_server_without_premium_can_save_the_removal_of_its_restrictions() {
        use axum::{body::Body, http::Request};
        use vozen_music::expansion::ChannelRule;
        let (mut state, discord) = owned_server().await;
        let dashboard = Arc::get_mut(&mut state).unwrap();
        Arc::get_mut(&mut dashboard.bot).unwrap().entitlements =
            Some(crate::access::Entitlements::unreachable());
        let saved = state
            .bot
            .settings
            .lock()
            .await
            .save(
                1,
                ServerSettings {
                    voice_channel: Some(4),
                    text_rules: ChannelRule {
                        allow: true,
                        channels: [5].into(),
                    },
                    djs_only: true,
                    ..ServerSettings::default()
                },
            )
            .unwrap();
        let app = router(state.clone());
        let put = |settings: &ServerSettings| {
            app.clone().oneshot(
                Request::builder()
                    .uri("/music/api/guilds/1/server-settings")
                    .method("PUT")
                    .header("content-type", "application/json")
                    .header("cookie", "__Secure-vozen_music=test-session")
                    .header("origin", "https://api.vozen.org")
                    .header("x-csrf-token", "test-csrf")
                    .body(Body::from(serde_json::to_vec(settings).unwrap()))
                    .unwrap(),
            )
        };
        let louder = ServerSettings {
            volume: 50,
            ..saved.clone()
        };
        let response = put(&louder).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let removed = ServerSettings {
            voice_channel: None,
            text_rules: ChannelRule::default(),
            djs_only: false,
            ..saved
        };
        let response = put(&removed).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let stored = state.bot.settings.lock().await.db.settings(1).unwrap();
        assert_eq!(stored.voice_channel, None);
        assert_eq!(stored.text_rules, ChannelRule::default());
        assert!(!stored.djs_only);
        discord.abort();
    }
    #[test]
    fn large_photos_within_the_upload_limit_are_fitted_not_rejected() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        // Smooth gradients with light sensor-like noise, like a photo: small as a
        // JPEG, several MB as a lossless PNG.
        let photo = image::RgbImage::from_fn(2000, 2000, |x, y| {
            let noise = (x.wrapping_mul(7919) ^ y.wrapping_mul(104729)).wrapping_mul(2654435761) >> 28;
            let channel = |v: u32| (v.min(243) + noise) as u8;
            image::Rgb([channel(x * 255 / 2000), channel(y * 255 / 2000), channel((x + y) * 255 / 4000)])
        });
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 70)
            .encode_image(&photo)
            .unwrap();
        let bytes = jpeg.into_inner();
        assert!(bytes.len() <= 2 * 1024 * 1024, "fixture must be within the upload limit");
        let mut lossless = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(photo)
            .write_to(&mut lossless, image::ImageFormat::Png)
            .unwrap();
        assert!(
            lossless.get_ref().len() > 2 * 1024 * 1024,
            "fixture must reproduce the old rejection"
        );
        let input = format!("data:image/jpeg;base64,{}", STANDARD.encode(bytes));
        let output = profile_image(&input, 1024).unwrap();
        let encoded = output.split_once(",").unwrap().1;
        let decoded = image::load_from_memory(&STANDARD.decode(encoded).unwrap()).unwrap();
        assert!(decoded.width() <= 1024 && decoded.height() <= 1024);
    }
    #[tokio::test]
    async fn profile_authentication_precedes_json_parsing() {
        use axum::{body::Body, http::Request};
        let app = router(super::tests::fixture());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/music/api/guilds/1524199248248176751/profile")
                    .method("PUT")
                    .header("content-type", "application/json")
                    .body(Body::from("not JSON"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    #[test]
    fn static_jpeg_comments_are_not_mistaken_for_animation() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let image = image::DynamicImage::new_rgb8(2, 2);
        let mut output = std::io::Cursor::new(Vec::new());
        image
            .write_to(&mut output, image::ImageFormat::Jpeg)
            .unwrap();
        let bytes = output.into_inner();
        let mut commented = bytes[..2].to_vec();
        commented.extend_from_slice(b"\xff\xfe\x00\x06ANIM");
        commented.extend_from_slice(&bytes[2..]);
        let input = format!("data:image/jpeg;base64,{}", STANDARD.encode(commented));
        assert!(profile_image(&input, 1024).is_ok());
    }
    #[test]
    fn profile_image_applies_exif_orientation() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        // A phone held upright: stored on its side, "rotate 90 degrees clockwise".
        let stored = image::RgbImage::from_fn(40, 20, |x, y| {
            image::Rgb(if x < 16 && y < 8 {
                [255, 0, 0]
            } else {
                [0, 0, 255]
            })
        });
        let mut output = std::io::Cursor::new(Vec::new());
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, 95)
            .encode_image(&stored)
            .unwrap();
        let bytes = output.into_inner();
        let mut photo = bytes[..2].to_vec();
        photo.extend_from_slice(b"\xff\xe1\x00\x22Exif\0\0MM\0\x2a\0\0\0\x08");
        photo.extend_from_slice(b"\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0");
        photo.extend_from_slice(&bytes[2..]);
        let input = format!("data:image/jpeg;base64,{}", STANDARD.encode(photo));
        for (max_side, size) in [(1024, (20, 40)), (20, (10, 20))] {
            let output = profile_image(&input, max_side).unwrap();
            let bytes = STANDARD.decode(output.split_once(',').unwrap().1).unwrap();
            let shown = image::load_from_memory(&bytes).unwrap().to_rgb8();
            assert_eq!(shown.dimensions(), size);
            // The red corner moves from the top left to the top right.
            let (width, height) = size;
            let red = |x, y| {
                let [r, _, b] = shown.get_pixel(x, y).0;
                r > 150 && b < 100
            };
            assert!(red(width - 2, 1));
            assert!(!red(1, 1) && !red(1, height - 2) && !red(width - 2, height - 2));
        }
    }
    #[test]
    fn image_processing_limits_the_decoded_size() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use image::codecs::png::{CompressionType, FilterType, PngEncoder};
        // One flat color packs well: these are far below the 2 MB of an upload.
        let png = |image: image::DynamicImage| {
            let mut output = Vec::new();
            image
                .write_with_encoder(PngEncoder::new_with_quality(
                    &mut output,
                    CompressionType::Fast,
                    FilterType::NoFilter,
                ))
                .unwrap();
            assert!(output.len() < 2 * 1024 * 1024);
            format!("data:image/png;base64,{}", STANDARD.encode(output))
        };
        let wide = image::DynamicImage::new_luma8(4097, 1);
        assert!(profile_image(&png(wide), 1024).is_err());
        // Allowed in pixels, but 72 MB once it is decoded.
        let heavy = image::DynamicImage::new_rgba16(3000, 3000);
        assert!(profile_image(&png(heavy), 1024).is_err());
    }
    #[test]
    fn image_processing_rejects_urls_corrupt_and_oversized_data() {
        assert!(profile_image("https://example.com/image.png", 1024).is_err());
        assert!(profile_image("data:image/png;base64,YmFk", 1024).is_err());
        assert!(profile_image(&"a".repeat(2_800_001), 1024).is_err());
        use base64::{Engine, engine::general_purpose::STANDARD};
        let image = image::DynamicImage::new_rgb8(2, 2);
        let mut png = std::io::Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let data = format!(
            "data:image/png;base64,{}",
            STANDARD.encode(png.into_inner())
        );
        assert!(
            profile_image(&data, 1024)
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
    }
}
