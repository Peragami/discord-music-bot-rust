# discord-music-bot-rust

Rust (serenity + songbird) port of the Python `discord-music-bot`.
Commands, reply messages, and environment variables match the Python
version so the two can be swapped per instance.

## Commands

Prefix is `<letter>!` (see `COMMAND_PREFIX_LETTER`).

| Command | Alias | Description |
| --- | --- | --- |
| `play <url>` | `p` | Play a video / playlist URL, or add it to the queue |
| `stop` | `s` | Clear the queue and disconnect |
| `next` | `n` | Skip to the next track (also cancels loop) |
| `loop` | `l` | Loop the currently playing track |
| `loopplay <url>` | `lp` | Play a single track on loop (playlists not supported) |
| `queue` | `q` | Show the queue (first 10) |
| `delete <n>` | `d` | Remove queue entry `n` (1-based) |

Behaviour notes (same as the Python version):

- Playlists are expanded with yt-dlp (flat), capped by `MAX_PLAYLIST_ITEMS`.
- When the queue runs out, the bot disconnects after 5 minutes idle.
- When everyone leaves the voice channel, the bot clears state and disconnects.
- A queued track marked as loop (via `loopplay` while busy) becomes the
  loop track when its turn comes.

## Environment

| Variable | Required | Default | Notes |
| --- | --- | --- | --- |
| `DISCORD_TOKEN` | yes | - | Bot token |
| `COMMAND_PREFIX_LETTER` | no | `t` | Single ASCII letter; prefix becomes `<letter>!` |
| `MAX_PLAYLIST_ITEMS` | no | `100` | Playlist expansion cap, must be >= 1 |

## Runtime requirements

- `yt-dlp` in `PATH` (used both for playlist expansion and, via songbird,
  for stream resolution)
- `ffmpeg` in `PATH` (decode, via songbird)

## Build & run

```sh
cargo build --release
DISCORD_TOKEN=... COMMAND_PREFIX_LETTER=t ./target/release/discord-music-bot-rust
```

## Differences from the Python version

- The Python version passed `-reconnect` options to ffmpeg itself; songbird
  manages its own ffmpeg invocation, so those flags are not forwarded.
- Track titles come from the flat playlist extraction; the Python version
  re-read the title when resolving the stream (same value in practice).

## Deployment (CT106)

Runs as `bot-music-rust.service`, sharing `/opt/bots/music1/.env`
(token + prefix `t`) with the original Python unit `bot-music1.service`,
which stays installed (stopped/disabled) for instant rollback.
