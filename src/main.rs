//! discord-music-bot-rust
//!
//! Rust (serenity + songbird) port of the Python discord-music-bot.
//! Behaviour mirrors the Python version: same commands, same messages,
//! same environment variables.
//!
//! Env:
//!   DISCORD_TOKEN          (required)
//!   COMMAND_PREFIX_LETTER  single ASCII letter, default "t" -> prefix "t!"
//!   MAX_PLAYLIST_ITEMS     default 100, must be >= 1

use std::collections::{HashMap, VecDeque};
use std::env;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use serenity::async_trait;
use serenity::framework::standard::macros::{command, group};
use serenity::framework::standard::{Args, CommandResult, Configuration, StandardFramework};
use serenity::model::prelude::*;
use serenity::http::Http;
use serenity::prelude::*;
use songbird::SerenityInit;
use songbird::events::{Event, EventContext, EventHandler as VoiceEventHandler, TrackEvent};
use songbird::input::YoutubeDl;
use songbird::tracks::TrackHandle;
use songbird::Songbird;
use tokio::task::JoinHandle;

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

static PREFIX_LETTER: LazyLock<String> = LazyLock::new(|| {
    let v = env::var("COMMAND_PREFIX_LETTER").unwrap_or_else(|_| "t".to_string());
    if v.len() != 1 || !v.chars().all(|c| c.is_ascii_alphabetic()) {
        panic!("COMMAND_PREFIX_LETTER must be one alphabet letter.");
    }
    v
});

static MAX_PLAYLIST_ITEMS: LazyLock<usize> = LazyLock::new(|| {
    let raw = env::var("MAX_PLAYLIST_ITEMS").unwrap_or_else(|_| "100".to_string());
    let v: usize = raw.parse().expect("MAX_PLAYLIST_ITEMS must be an integer.");
    if v < 1 {
        panic!("MAX_PLAYLIST_ITEMS must be 1 or greater.");
    }
    v
});

fn prefix() -> String {
    format!("{}!", *PREFIX_LETTER)
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Item {
    url: String,
    title: String,
    is_loop: bool,
}

#[derive(Default)]
struct GuildState {
    queue: VecDeque<Item>,
    current: Option<Item>,
    current_handle: Option<TrackHandle>,
    loop_item: Option<Item>,
    idle: Option<JoinHandle<()>>,
    text_channel: Option<ChannelId>,
}

struct AppState {
    guilds: Mutex<HashMap<GuildId, GuildState>>,
    http_client: reqwest::Client,
}

struct AppStateKey;

impl TypeMapKey for AppStateKey {
    type Value = Arc<AppState>;
}

async fn app_state(ctx: &Context) -> Arc<AppState> {
    ctx.data
        .read()
        .await
        .get::<AppStateKey>()
        .expect("AppState missing")
        .clone()
}

async fn cancel_idle(state: &Arc<AppState>, guild_id: GuildId) {
    let mut guilds = state.guilds.lock().await;
    if let Some(gs) = guilds.get_mut(&guild_id) {
        if let Some(handle) = gs.idle.take() {
            handle.abort();
        }
    }
}

async fn set_text_channel(state: &Arc<AppState>, guild_id: GuildId, channel: ChannelId) {
    let mut guilds = state.guilds.lock().await;
    guilds.entry(guild_id).or_default().text_channel = Some(channel);
}

async fn get_text_channel(state: &Arc<AppState>, guild_id: GuildId) -> Option<ChannelId> {
    let guilds = state.guilds.lock().await;
    guilds.get(&guild_id).and_then(|gs| gs.text_channel)
}

async fn say(http: &Arc<Http>, state: &Arc<AppState>, guild_id: GuildId, text: &str) {
    if let Some(channel) = get_text_channel(state, guild_id).await {
        let _ = channel.say(http, text).await;
    }
}

// ---------------------------------------------------------------------------
// yt-dlp extraction (mirrors extract_audio_items in the Python version)
// ---------------------------------------------------------------------------

#[derive(serde::Deserialize)]
struct YdlEntry {
    title: Option<String>,
    webpage_url: Option<String>,
    url: Option<String>,
    id: Option<String>,
}

#[derive(serde::Deserialize)]
struct YdlInfo {
    title: Option<String>,
    webpage_url: Option<String>,
    url: Option<String>,
    entries: Option<Vec<Option<YdlEntry>>>,
}

fn normalize_youtube_url(entry: &YdlEntry) -> Option<String> {
    if let Some(u) = entry.webpage_url.clone().or_else(|| entry.url.clone()) {
        if u.starts_with("http://") || u.starts_with("https://") {
            return Some(u);
        }
        return Some(format!("https://www.youtube.com/watch?v={u}"));
    }
    entry
        .id
        .as_ref()
        .map(|id| format!("https://www.youtube.com/watch?v={id}"))
}

/// Returns (items, is_playlist).
async fn extract_items(url: &str) -> Result<(Vec<Item>, bool), String> {
    let output = tokio::process::Command::new("yt-dlp")
        .args([
            "--flat-playlist",
            "--dump-single-json",
            "--ignore-errors",
            "--no-warnings",
            "--quiet",
            url,
        ])
        .output()
        .await
        .map_err(|e| e.to_string())?;

    if !output.status.success() && output.stdout.is_empty() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            "yt-dlp failed".to_string()
        } else {
            stderr
        });
    }

    let info: YdlInfo =
        serde_json::from_slice(&output.stdout).map_err(|e| e.to_string())?;

    match info.entries {
        None => {
            let item_url = info
                .webpage_url
                .clone()
                .or_else(|| info.url.clone())
                .unwrap_or_else(|| url.to_string());
            let title = info.title.unwrap_or_else(|| "Unknown title".to_string());
            Ok((
                vec![Item {
                    url: item_url,
                    title,
                    is_loop: false,
                }],
                false,
            ))
        }
        Some(entries) => {
            let mut items = Vec::new();
            for entry in entries.into_iter().flatten() {
                let Some(item_url) = normalize_youtube_url(&entry) else {
                    continue;
                };
                let title = entry.title.unwrap_or_else(|| "Unknown title".to_string());
                items.push(Item {
                    url: item_url,
                    title,
                    is_loop: false,
                });
                if items.len() >= *MAX_PLAYLIST_ITEMS {
                    break;
                }
            }
            Ok((items, true))
        }
    }
}

// ---------------------------------------------------------------------------
// Playback engine (mirrors start_item / play_next / auto_disconnect)
// ---------------------------------------------------------------------------

async fn start_item(
    songbird: &Arc<Songbird>,
    state: &Arc<AppState>,
    http: &Arc<Http>,
    guild_id: GuildId,
    item: Item,
) -> Result<String, String> {
    let call = songbird
        .get(guild_id)
        .ok_or_else(|| "not in a voice channel".to_string())?;

    let source = YoutubeDl::new(state.http_client.clone(), item.url.clone());
    let handle = {
        let mut call = call.lock().await;
        call.play_input(source.into())
    };

    let notifier = EndNotifier {
        songbird: songbird.clone(),
        state: state.clone(),
        http: http.clone(),
        guild_id,
    };
    let _ = handle.add_event(Event::Track(TrackEvent::End), notifier);

    let title = item.title.clone();
    {
        let mut guilds = state.guilds.lock().await;
        let gs = guilds.entry(guild_id).or_default();
        gs.current = Some(item);
        gs.current_handle = Some(handle);
    }
    Ok(title)
}

/// Advance to the next track. Mirrors play_next().
async fn advance(
    songbird: Arc<Songbird>,
    state: Arc<AppState>,
    http: Arc<Http>,
    guild_id: GuildId,
) {
    // Not connected anymore (e.g. stop was pressed): do nothing.
    if songbird.get(guild_id).is_none() {
        let mut guilds = state.guilds.lock().await;
        if let Some(gs) = guilds.get_mut(&guild_id) {
            gs.current = None;
            gs.current_handle = None;
        }
        return;
    }

    let next: Option<Item> = {
        let mut guilds = state.guilds.lock().await;
        let gs = guilds.entry(guild_id).or_default();
        if let Some(handle) = gs.idle.take() {
            handle.abort();
        }
        if let Some(loop_item) = gs.loop_item.clone() {
            Some(loop_item)
        } else if let Some(item) = gs.queue.pop_front() {
            if item.is_loop {
                gs.loop_item = Some(item.clone());
            }
            Some(item)
        } else {
            gs.current = None;
            gs.current_handle = None;
            None
        }
    };

    let Some(item) = next else {
        schedule_idle(songbird, state, http, guild_id).await;
        return;
    };

    match start_item(&songbird, &state, &http, guild_id, item).await {
        Ok(title) => {
            let looping = {
                let guilds = state.guilds.lock().await;
                guilds
                    .get(&guild_id)
                    .map(|gs| gs.loop_item.is_some())
                    .unwrap_or(false)
            };
            if looping {
                say(&http, &state, guild_id, &format!("Looping: **{title}**")).await;
            } else {
                say(&http, &state, guild_id, &format!("Now playing: **{title}**")).await;
            }
        }
        Err(e) => {
            say(
                &http,
                &state,
                guild_id,
                &format!("Failed to prepare next track: {e}"),
            )
            .await;
            {
                let mut guilds = state.guilds.lock().await;
                if let Some(gs) = guilds.get_mut(&guild_id) {
                    gs.loop_item = None;
                }
            }
            Box::pin(advance(songbird, state, http, guild_id)).await;
        }
    }
}

/// Mirrors auto_disconnect(): leave after 300 s of nothing playing.
async fn schedule_idle(
    songbird: Arc<Songbird>,
    state: Arc<AppState>,
    http: Arc<Http>,
    guild_id: GuildId,
) {
    let task_state = state.clone();
    let task_http = http.clone();
    let task_songbird = songbird.clone();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(300)).await;

        let idle = {
            let guilds = task_state.guilds.lock().await;
            guilds
                .get(&guild_id)
                .map(|gs| gs.current.is_none())
                .unwrap_or(true)
        };
        if !idle || task_songbird.get(guild_id).is_none() {
            return;
        }

        {
            let mut guilds = task_state.guilds.lock().await;
            if let Some(gs) = guilds.get_mut(&guild_id) {
                gs.current = None;
                gs.current_handle = None;
                gs.loop_item = None;
                gs.idle = None;
            }
        }
        let _ = task_songbird.leave(guild_id).await;
        say(
            &task_http,
            &task_state,
            guild_id,
            "Disconnected after 5 minutes of inactivity.",
        )
        .await;
    });

    let mut guilds = state.guilds.lock().await;
    let gs = guilds.entry(guild_id).or_default();
    if let Some(old) = gs.idle.replace(handle) {
        old.abort();
    }
}

struct EndNotifier {
    songbird: Arc<Songbird>,
    state: Arc<AppState>,
    http: Arc<Http>,
    guild_id: GuildId,
}

#[async_trait]
impl VoiceEventHandler for EndNotifier {
    async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
        advance(
            self.songbird.clone(),
            self.state.clone(),
            self.http.clone(),
            self.guild_id,
        )
        .await;
        None
    }
}

// ---------------------------------------------------------------------------
// Command helpers
// ---------------------------------------------------------------------------

fn author_voice_channel(ctx: &Context, msg: &Message) -> Option<ChannelId> {
    let guild = msg.guild(&ctx.cache)?;
    guild
        .voice_states
        .get(&msg.author.id)
        .and_then(|vs| vs.channel_id)
}

/// Joins the author's voice channel if not already connected.
/// Returns the guild id, or None after telling the user why not.
async fn ensure_joined(ctx: &Context, msg: &Message) -> Option<GuildId> {
    let guild_id = msg.guild_id?;

    let Some(channel_id) = author_voice_channel(ctx, msg) else {
        let _ = msg.channel_id.say(&ctx.http, "Join a voice channel first.").await;
        return None;
    };

    let manager = songbird::get(ctx).await.expect("Songbird not registered");
    if manager.get(guild_id).is_none() {
        if manager.join(guild_id, channel_id).await.is_err() {
            let _ = msg
                .channel_id
                .say(&ctx.http, "Failed to join the voice channel.")
                .await;
            return None;
        }
    }
    Some(guild_id)
}

async fn is_busy(state: &Arc<AppState>, guild_id: GuildId) -> bool {
    let guilds = state.guilds.lock().await;
    guilds
        .get(&guild_id)
        .map(|gs| gs.current.is_some())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[command]
#[aliases("p")]
async fn play(ctx: &Context, msg: &Message, mut args: Args) -> CommandResult {
    let url = match args.single::<String>() {
        Ok(u) => u,
        Err(_) => {
            let _ = msg.channel_id.say(&ctx.http, "Missing argument: url").await;
            return Ok(());
        }
    };

    let Some(guild_id) = ensure_joined(ctx, msg).await else {
        return Ok(());
    };
    let state = app_state(ctx).await;
    let manager = songbird::get(ctx).await.expect("Songbird not registered");

    cancel_idle(&state, guild_id).await;
    set_text_channel(&state, guild_id, msg.channel_id).await;
    let _ = msg.channel_id.broadcast_typing(&ctx.http).await;

    match extract_items(&url).await {
        Err(e) => {
            let _ = msg.channel_id.say(&ctx.http, format!("Error: {e}")).await;
        }
        Ok((mut items, is_playlist)) => {
            if items.is_empty() {
                let _ = msg
                    .channel_id
                    .say(&ctx.http, "No playable tracks were found.")
                    .await;
                return Ok(());
            }

            if is_busy(&state, guild_id).await {
                let first_title = items[0].title.clone();
                let count = items.len();
                {
                    let mut guilds = state.guilds.lock().await;
                    guilds
                        .entry(guild_id)
                        .or_default()
                        .queue
                        .extend(items);
                }
                if is_playlist {
                    let _ = msg
                        .channel_id
                        .say(
                            &ctx.http,
                            format!("Added playlist to queue: {count} tracks."),
                        )
                        .await;
                } else {
                    let _ = msg
                        .channel_id
                        .say(&ctx.http, format!("Added to queue: **{first_title}**"))
                        .await;
                }
                return Ok(());
            }

            let first = items.remove(0);
            let rest = items;
            match start_item(&manager, &state, &ctx.http, guild_id, first).await {
                Ok(title) => {
                    if rest.is_empty() {
                        let _ = msg
                            .channel_id
                            .say(&ctx.http, format!("Now playing: **{title}**"))
                            .await;
                    } else {
                        let n = rest.len();
                        {
                            let mut guilds = state.guilds.lock().await;
                            guilds.entry(guild_id).or_default().queue.extend(rest);
                        }
                        let _ = msg
                            .channel_id
                            .say(
                                &ctx.http,
                                format!(
                                    "Now playing: **{title}**\nAdded {n} more tracks to queue."
                                ),
                            )
                            .await;
                    }
                }
                Err(e) => {
                    let _ = msg.channel_id.say(&ctx.http, format!("Error: {e}")).await;
                }
            }
        }
    }
    Ok(())
}

#[command]
#[aliases("s")]
async fn stop(ctx: &Context, msg: &Message) -> CommandResult {
    let Some(guild_id) = msg.guild_id else {
        return Ok(());
    };
    let state = app_state(ctx).await;
    let manager = songbird::get(ctx).await.expect("Songbird not registered");

    {
        let mut guilds = state.guilds.lock().await;
        let gs = guilds.entry(guild_id).or_default();
        gs.queue.clear();
        gs.current = None;
        gs.current_handle = None;
        gs.loop_item = None;
    }
    cancel_idle(&state, guild_id).await;

    if manager.get(guild_id).is_some() {
        let _ = manager.leave(guild_id).await;
        let _ = msg.channel_id.say(&ctx.http, "Stopped and disconnected.").await;
    } else {
        let _ = msg
            .channel_id
            .say(&ctx.http, "I am not connected to a voice channel.")
            .await;
    }
    Ok(())
}

#[command]
#[aliases("n")]
async fn next(ctx: &Context, msg: &Message) -> CommandResult {
    let Some(guild_id) = msg.guild_id else {
        return Ok(());
    };
    let state = app_state(ctx).await;

    let (was_looping, handle) = {
        let mut guilds = state.guilds.lock().await;
        let gs = guilds.entry(guild_id).or_default();
        let was_looping = gs.loop_item.take().is_some();
        (was_looping, gs.current_handle.clone())
    };

    if let Some(handle) = handle {
        let _ = handle.stop();
        if was_looping {
            let _ = msg
                .channel_id
                .say(&ctx.http, "Loop disabled. Skipping to the next track.")
                .await;
        } else {
            let _ = msg.channel_id.say(&ctx.http, "Skipped.").await;
        }
    } else {
        let _ = msg
            .channel_id
            .say(&ctx.http, "Nothing is currently playing.")
            .await;
    }
    Ok(())
}

#[command("loop")]
#[aliases("l")]
async fn loop_current(ctx: &Context, msg: &Message) -> CommandResult {
    let Some(guild_id) = msg.guild_id else {
        return Ok(());
    };
    let state = app_state(ctx).await;

    let current = {
        let guilds = state.guilds.lock().await;
        guilds.get(&guild_id).and_then(|gs| gs.current.clone())
    };

    let Some(current) = current else {
        let _ = msg
            .channel_id
            .say(&ctx.http, "Nothing is currently playing.")
            .await;
        return Ok(());
    };

    let title = current.title.clone();
    {
        let mut guilds = state.guilds.lock().await;
        guilds.entry(guild_id).or_default().loop_item = Some(current);
    }
    let _ = msg
        .channel_id
        .say(&ctx.http, format!("Loop enabled: **{title}**"))
        .await;
    Ok(())
}

#[command("loopplay")]
#[aliases("lp")]
async fn loop_play(ctx: &Context, msg: &Message, mut args: Args) -> CommandResult {
    let url = match args.single::<String>() {
        Ok(u) => u,
        Err(_) => {
            let _ = msg.channel_id.say(&ctx.http, "Missing argument: url").await;
            return Ok(());
        }
    };

    let Some(guild_id) = ensure_joined(ctx, msg).await else {
        return Ok(());
    };
    let state = app_state(ctx).await;
    let manager = songbird::get(ctx).await.expect("Songbird not registered");

    cancel_idle(&state, guild_id).await;
    set_text_channel(&state, guild_id, msg.channel_id).await;
    let _ = msg.channel_id.broadcast_typing(&ctx.http).await;

    match extract_items(&url).await {
        Err(e) => {
            let _ = msg.channel_id.say(&ctx.http, format!("Error: {e}")).await;
        }
        Ok((items, is_playlist)) => {
            if items.is_empty() {
                let _ = msg
                    .channel_id
                    .say(&ctx.http, "No playable tracks were found.")
                    .await;
                return Ok(());
            }
            if is_playlist {
                let _ = msg
                    .channel_id
                    .say(&ctx.http, "Playlist loop is not supported.")
                    .await;
                return Ok(());
            }

            let mut item = items.into_iter().next().expect("checked non-empty");
            if is_busy(&state, guild_id).await {
                item.is_loop = true;
                let title = item.title.clone();
                {
                    let mut guilds = state.guilds.lock().await;
                    guilds.entry(guild_id).or_default().queue.push_back(item);
                }
                let _ = msg
                    .channel_id
                    .say(&ctx.http, format!("Added loop track to queue: **{title}**"))
                    .await;
            } else {
                {
                    let mut guilds = state.guilds.lock().await;
                    guilds.entry(guild_id).or_default().loop_item = Some(item.clone());
                }
                match start_item(&manager, &state, &ctx.http, guild_id, item).await {
                    Ok(title) => {
                        let _ = msg
                            .channel_id
                            .say(&ctx.http, format!("Looping: **{title}**"))
                            .await;
                    }
                    Err(e) => {
                        let _ = msg.channel_id.say(&ctx.http, format!("Error: {e}")).await;
                    }
                }
            }
        }
    }
    Ok(())
}

#[command]
#[aliases("q")]
async fn queue(ctx: &Context, msg: &Message) -> CommandResult {
    let Some(guild_id) = msg.guild_id else {
        return Ok(());
    };
    let state = app_state(ctx).await;

    let text = {
        let guilds = state.guilds.lock().await;
        let items: Vec<&Item> = guilds
            .get(&guild_id)
            .map(|gs| gs.queue.iter().collect())
            .unwrap_or_default();
        if items.is_empty() {
            None
        } else {
            let mut out = String::from("Queue:\n");
            for (i, item) in items.iter().take(10).enumerate() {
                let loop_label = if item.is_loop { " (loop)" } else { "" };
                out.push_str(&format!("{}. {}{}\n", i + 1, item.title, loop_label));
            }
            if items.len() > 10 {
                out.push_str(&format!("...and {} more tracks", items.len() - 10));
            }
            Some(out)
        }
    };

    match text {
        None => {
            let _ = msg.channel_id.say(&ctx.http, "The queue is empty.").await;
        }
        Some(text) => {
            let _ = msg.channel_id.say(&ctx.http, text).await;
        }
    }
    Ok(())
}

#[command("delete")]
#[aliases("d")]
async fn delete_from_queue(ctx: &Context, msg: &Message, mut args: Args) -> CommandResult {
    let Some(guild_id) = msg.guild_id else {
        return Ok(());
    };
    let state = app_state(ctx).await;

    if args.is_empty() {
        let _ = msg
            .channel_id
            .say(
                &ctx.http,
                format!("Usage: {}d <queue number>", prefix()),
            )
            .await;
        return Ok(());
    }

    let position: usize = match args.single::<usize>() {
        Ok(p) => p,
        Err(_) => {
            let _ = msg.channel_id.say(&ctx.http, "Invalid argument.").await;
            return Ok(());
        }
    };

    let mut guilds = state.guilds.lock().await;
    let gs = guilds.entry(guild_id).or_default();
    if gs.queue.is_empty() {
        let _ = msg.channel_id.say(&ctx.http, "The queue is empty.").await;
        return Ok(());
    }
    if position < 1 || position > gs.queue.len() {
        let _ = msg
            .channel_id
            .say(
                &ctx.http,
                format!(
                    "Queue number must be between 1 and {}.",
                    gs.queue.len()
                ),
            )
            .await;
        return Ok(());
    }
    let removed = gs.queue.remove(position - 1).expect("bounds checked");
    let _ = msg
        .channel_id
        .say(&ctx.http, format!("Removed from queue: **{}**", removed.title))
        .await;
    Ok(())
}

#[group]
#[commands(play, stop, next, loop_current, loop_play, queue, delete_from_queue)]
struct General;

// ---------------------------------------------------------------------------
// Event handler
// ---------------------------------------------------------------------------

struct Handler;

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, _: Context, ready: Ready) {
        println!("{} is connected!", ready.user.name);
    }

    /// Mirrors on_voice_state_update: when the bot is left alone in its
    /// channel, clear everything and disconnect.
    async fn voice_state_update(
        &self,
        ctx: Context,
        old: Option<VoiceState>,
        new: VoiceState,
    ) {
        let Some(guild_id) = new.guild_id else { return };
        let Some(old) = old else { return };
        let Some(old_channel) = old.channel_id else {
            return;
        };
        if new.channel_id == Some(old_channel) {
            return; // mute / deafen / etc.
        }

        let manager = songbird::get(&ctx).await.expect("Songbird not registered");
        let Some(call) = manager.get(guild_id) else {
            return;
        };
        let bot_channel = call.lock().await.current_channel();
        if bot_channel.map(|c| c.0.get()) != Some(old_channel.get()) {
            return;
        }

        // Count humans still in the bot's channel (cache reflects the new state).
        let humans = ctx
            .cache
            .guild(guild_id)
            .map(|guild| {
                guild
                    .voice_states
                    .values()
                    .filter(|vs| vs.channel_id == Some(old_channel))
                    .filter(|vs| {
                        if let Some(member) = &vs.member {
                            return !member.user.bot;
                        }
                        guild
                            .members
                            .get(&vs.user_id)
                            .map(|m| !m.user.bot)
                            .unwrap_or(true)
                    })
                    .count()
            })
            .unwrap_or(0);

        if humans > 0 {
            return;
        }

        {
            let data = ctx.data.read().await;
            if let Some(state) = data.get::<AppStateKey>() {
                let state = state.clone();
                drop(data);
                cancel_idle(&state, guild_id).await;
                let mut guilds = state.guilds.lock().await;
                if let Some(gs) = guilds.get_mut(&guild_id) {
                    gs.queue.clear();
                    gs.current = None;
                    gs.current_handle = None;
                    gs.loop_item = None;
                }
            }
        }
        let _ = manager.leave(guild_id).await;
    }
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() {
    // Force config validation up front (panics like the Python RuntimeErrors).
    let _ = &*PREFIX_LETTER;
    let _ = &*MAX_PLAYLIST_ITEMS;

    let token = env::var("DISCORD_TOKEN").expect("DISCORD_TOKEN is not set.");

    let framework = StandardFramework::new().group(&GENERAL_GROUP);
    framework.configure(Configuration::new().dynamic_prefix(|_ctx, _msg| {
        Box::pin(async move { Some(prefix()) })
    }));

    let intents = GatewayIntents::non_privileged()
        | GatewayIntents::MESSAGE_CONTENT
        | GatewayIntents::GUILD_VOICE_STATES;

    let mut client = Client::builder(&token, intents)
        .framework(framework)
        .event_handler(Handler)
        .register_songbird()
        .type_map_insert::<AppStateKey>(Arc::new(AppState {
            guilds: Mutex::new(HashMap::new()),
            http_client: reqwest::Client::new(),
        }))
        .await
        .expect("Err creating client");

    if let Err(why) = client.start().await {
        eprintln!("Client error: {why:?}");
    }
}
