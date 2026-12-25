# fkorea

Browse Korean dramas from kisskh, download episodes as MP4 and watch them in the
browser with subtitles. It is one Rust program: a command line tool and a small web
app that looks like `../fanime-web` and `../fmanga-web`. There are also two native apps for
it: [Android](https://github.com/hifebriansyah/fkorea-android) (`../fkorea-android`) and
[iOS](https://github.com/hifebriansyah/fkorea-ios) (`../fkorea-ios`).

There is no login. By default only this computer can open the web app. The phone apps need
`FKOREA_ADDR=0.0.0.0:3007`: then everyone on the network can use it, so keep it on a
trusted one.

## Start

```sh
cargo run --release -- serve
```

Then open <http://127.0.0.1:3007>. It needs `ffmpeg`.

| Variable | Default | What it is |
|---|---|---|
| `FKOREA_ADDR` | `127.0.0.1:3007` | Address. Use `0.0.0.0:3007` for the whole home network |
| `FKOREA_DATA` | `~/.local/share/fkorea` | Folder for the database, covers and episodes |

## Web app

- Three tabs: List (titles you added), New and Popular (Korean series). Search finds
  Asian series and films, also from other countries.
- Downloads episodes one at a time. The queue is kept in the database, so a download
  goes on after a restart. The speed is limited to 1 MB/s until you change it.
- Every 30 minutes it queues the newest 5 episodes of ongoing titles in the list, once
  they have subtitles. It leaves failed and cancelled episodes alone. Turn it off on
  the downloads page.
- Plays an episode while it is still downloading, with subtitles. You can jump as far as
  the downloaded part goes; when the player catches up, it waits for more.
- Saves all subtitle languages with the episode. Press the subtitle button (or `c`) to
  change the language or turn them off. An episode without subtitles asks for them
  again when you play it. Encrypted subtitle files are skipped.
- Player keys: space or `k` play, arrows 5 seconds, `m` mute, `f` full screen, `c` subtitles.
- A phone can be the remote control: press the cast button and scan the code with the
  fkorea app, or type its six digits there. The phone chooses an episode, and has buttons
  for play, position, next, subtitles, volume, speed and full screen. The code works until
  you stop the remote on the page, also after a reload. If the browser does not let the
  page play by itself, click on it once.
- Shows saved lists and details when kisskh cannot be reached.

kisskh allows only a few video and subtitle requests a minute. fkorea waits and tries
again, so a download may show "Finding the video…" for up to a minute.

fanime can also skip the intro; fkorea cannot, because nobody lists those times for dramas.

## On mf-asus

It runs there as a user service, open to the home network: <https://fkorea.mf.situs.id>
(Caddy, see `~/caddy/Caddyfile` there) or <http://192.168.0.42:3007>. The names work only at
home. Push to `main`, then run:

```sh
ssh mf@192.168.0.42 '~/fkorea/deploy.sh'
```

It pulls the latest commit, builds it there and restarts the service. If the new build does
not answer, it puts the previous one back. `~/fkorea` is only the code. The database and the
episodes are in `~/.local/share/fkorea`. ffmpeg is not installed on that machine, so fkorea
has its own copy in `~/.local/lib/fkorea/`.

Logs: `journalctl --user -u fkorea -n 50`

## Command line

```sh
fkorea search <query>
fkorea info <drama_id>
fkorea download <ep_id|url> [-o out.mp4] [--sample]
fkorea serve
```

## Files

| File | What it is |
|---|---|
| `src/main.rs` | The command line |
| `src/server.rs` | Web server, API, download queue and automatic downloads |
| `src/remote.rs` | The connection between the web page and the phones |
| `src/download.rs` | Downloads one episode, goes on where it stopped, makes the MP4 |
| `src/live.rs` | Sends an episode that is still downloading: a growing MP4, or the pieces of an HLS video |
| `src/subs.rs` | Subtitles, from SRT to WebVTT |
| `src/store.rs` | The SQLite database `fkorea.db` |
| `src/kisskh.rs` | The kisskh API |
| `deploy.sh`, `fkorea.service` | Build and run it on mf-asus |
| `index.html`, `logo.svg` | The web page, built into the program |
| `vendor/` | [hls.js](https://github.com/video-dev/hls.js) (Apache License 2.0), plays the pieces in the browser |

`cargo test` runs the tests. They do not need the internet.
