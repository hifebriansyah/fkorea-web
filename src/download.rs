//! Downloads one episode as MP4. Used by the command line and by the web server.

use crate::{
    kisskh::Client,
    live::{Live, Piece},
};
use reqwest::{StatusCode, header::{CONTENT_RANGE, RANGE}};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::{
    fs::{self, File, OpenOptions},
    io::AsyncWriteExt,
    process::Command,
};

const MAX_SIZE_REQUESTS: usize = 20;
const SAMPLE_BYTES: u64 = 2 * 1024 * 1024;

/// Shared with whoever shows the download. 0 means unknown, or no limit.
#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub speed: AtomicU64,
    pub limit: AtomicU64,
    /// For playing it before it is complete.
    pub live: Mutex<Option<Arc<Live>>>,
}

/// The files of one video, put one after another.
#[derive(Debug, PartialEq)]
struct Source {
    urls: Vec<String>,
    hls: bool,
    /// Empty if the playlist does not say where they are in the files.
    pieces: Vec<Piece>,
}

/// Kept next to the unfinished file, so that a download can go on after a restart.
#[derive(Default, Deserialize, Serialize)]
struct Resume {
    /// Without the query: signed addresses are new every time.
    urls: Vec<String>,
    /// Where each finished file ends in ours.
    ends: Vec<u64>,
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn resolve(base: &str, line: &str) -> Result<String, String> {
    let base = reqwest::Url::parse(base).map_err(text)?;
    Ok(base.join(line).map_err(text)?.to_string())
}

/// The best quality, if this playlist only lists other playlists.
fn best_variant(playlist: &str) -> Option<&str> {
    let mut best: Option<(u64, &str)> = None;
    let mut lines = playlist.lines().map(str::trim);
    while let Some(line) = lines.next() {
        let Some(info) = line.strip_prefix("#EXT-X-STREAM-INF:") else { continue };
        let bandwidth = info
            .split(',')
            .find_map(|p| p.trim().strip_prefix("BANDWIDTH="))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let url = lines.by_ref().find(|l| !l.is_empty() && !l.starts_with('#'))?;
        if best.is_none_or(|(b, _)| bandwidth > b) {
            best = Some((bandwidth, url));
        }
    }
    best.map(|(_, url)| url)
}

fn read_playlist(base: &str, playlist: &str) -> Result<Source, String> {
    if playlist.lines().any(|l| l.starts_with("#EXT-X-KEY") && !l.contains("METHOD=NONE")) {
        return Err("Encrypted HLS stream is not supported".into());
    }
    if playlist.contains("#EXT-X-MAP") {
        return Err("Fragmented MP4 stream is not supported".into());
    }
    let (mut urls, mut pieces) = (Vec::<String>::new(), Vec::<Piece>::new());
    let (mut seconds, mut bytes, mut count) = (0.0, None, 0);
    for line in playlist.lines().map(str::trim) {
        if let Some(info) = line.strip_prefix("#EXTINF:") {
            seconds = info.split(',').next().and_then(|n| n.parse().ok()).unwrap_or(0.0);
        } else if let Some(info) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            let (len, at) = info.split_once('@').unwrap_or((info, ""));
            bytes = len.parse::<u64>().ok().map(|len| (len, at.parse::<u64>().ok()));
        } else if !line.is_empty() && !line.starts_with('#') {
            let url = resolve(base, line)?;
            if urls.last() != Some(&url) {
                urls.push(url);
            }
            count += 1;
            let file = urls.len() - 1;
            if let Some((len, at)) = bytes.take() {
                // Without a place, it follows the piece before.
                let after = pieces.last().filter(|p| p.file == file).map_or(0, |p| p.at + p.len);
                pieces.push(Piece { seconds, file, at: at.unwrap_or(after), len });
            }
        }
    }
    if pieces.len() != count {
        pieces.clear();
    }
    if urls.is_empty() {
        return Err("No media segments found in playlist".into());
    }
    Ok(Source { urls, hls: true, pieces })
}

async fn find_source(client: &Client, ep_id: u64) -> Result<Source, String> {
    let stream = client.episode_stream(ep_id).await.map_err(|e| text(e.without_url()))?;
    let mut url = [stream.video, stream.video_tmp]
        .into_iter()
        .flatten()
        .find(|s| !s.is_empty())
        .ok_or("No video URL returned by kisskh")?;
    if url.starts_with("//") {
        url = format!("https:{url}");
    }
    if !url.contains(".m3u8") {
        return Ok(Source { urls: vec![url], hls: false, pieces: vec![] });
    }
    let get = async |url: &str| {
        let resp = client.http.get(url).send().await.and_then(|r| r.error_for_status());
        resp.map_err(text)?.text().await.map_err(text)
    };
    let mut playlist = get(&url).await?;
    if let Some(variant) = best_variant(&playlist) {
        url = resolve(&url, variant)?;
        playlist = get(&url).await?;
    }
    read_playlist(&url, &playlist)
}

/// The size of all files together. The sizes in the playlists are not always right.
async fn total_size(client: &Client, urls: &[String]) -> Option<u64> {
    if urls.len() > MAX_SIZE_REQUESTS {
        return None;
    }
    let mut total = 0;
    for url in urls {
        // Not HEAD: signed addresses only allow GET.
        let resp = client.http.get(url).header(RANGE, "bytes=0-0").send().await.ok()?;
        let range = resp.headers().get(CONTENT_RANGE)?.to_str().ok()?;
        total += range.rsplit('/').next()?.parse::<u64>().ok()?;
    }
    Some(total)
}

/// Fetches the rest of one file, from `offset` on, to the end of `file`.
async fn fetch(
    client: &Client,
    url: &str,
    file: &mut File,
    start: u64,
    offset: u64,
    max: Option<u64>,
    progress: &Progress,
) -> Result<(), String> {
    let mut req = client.http.get(url);
    if let Some(max) = max {
        req = req.header(RANGE, format!("bytes=0-{}", max - 1));
    } else if offset > 0 {
        req = req.header(RANGE, format!("bytes={offset}-"));
    }
    let mut resp = req.send().await.map_err(|e| text(e.without_url()))?;
    let status = resp.status();
    let mut written = start + offset;
    if status == StatusCode::RANGE_NOT_SATISFIABLE && offset > 0 {
        let size = resp.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok());
        if size == Some(&format!("bytes */{offset}")) {
            return Ok(()); // it was complete already
        }
        file.set_len(start).await.map_err(text)?;
        return Err("The unfinished file did not match, starting it again".into());
    }
    if !status.is_success() {
        return Err(format!("The video server answered {status}"));
    }
    if offset > 0 && status != StatusCode::PARTIAL_CONTENT {
        file.set_len(start).await.map_err(text)?; // it sends everything again
        written = start;
    }

    let end = max.map(|m| start + m);
    let (mut since, mut since_bytes) = (Instant::now(), 0u64);
    while let Some(chunk) = resp.chunk().await.map_err(|e| text(e.without_url()))? {
        file.write_all(&chunk).await.map_err(text)?;
        written += chunk.len() as u64;
        since_bytes += chunk.len() as u64;
        progress.done.store(written, Relaxed);
        let limit = progress.limit.load(Relaxed);
        if limit > 0 {
            let due = Duration::from_secs_f64(since_bytes as f64 / limit as f64);
            tokio::time::sleep(due.saturating_sub(since.elapsed())).await;
        }
        if since.elapsed() >= Duration::from_secs(1) {
            progress.speed.store((since_bytes as f64 / since.elapsed().as_secs_f64()) as u64, Relaxed);
            (since, since_bytes) = (Instant::now(), 0);
        }
        if end.is_some_and(|end| written >= end) {
            break;
        }
    }
    file.flush().await.map_err(text)
}

async fn fetch_all(client: &Client, source: &Source, out: &Path, progress: &Progress, sample: bool) -> Result<(), String> {
    let (part, note) = (out.with_extension("part"), out.with_extension("part.json"));
    let names: Vec<String> = source.urls.iter().map(|u| u.split('?').next().unwrap_or(u).to_string()).collect();
    let mut resume: Resume = match fs::read(&note).await {
        Ok(raw) if !sample => serde_json::from_slice(&raw).unwrap_or_default(),
        _ => Resume::default(),
    };
    let size = fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
    let fresh = sample || resume.urls != names || size < resume.ends.last().copied().unwrap_or(0);
    if fresh {
        resume = Resume { urls: names, ..Default::default() };
        fs::write(&note, serde_json::to_vec(&resume).map_err(text)?).await.map_err(text)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(&part).await.map_err(text)?;
    if fresh {
        file.set_len(0).await.map_err(text)?;
    }
    let total = if sample { None } else { total_size(client, &source.urls).await };
    progress.total.store(total.unwrap_or(0), Relaxed);

    let live = if sample { None } else { Live::open(&part, source.pieces.clone(), total.filter(|_| !source.hls), resume.ends.clone()) };
    let live = live.map(Arc::new);
    *progress.live.lock().unwrap_or_else(|e| e.into_inner()) = live.clone();

    let count = if sample { 1 } else { source.urls.len() };
    while resume.ends.len() < count {
        let start = resume.ends.last().copied().unwrap_or(0);
        let mut failed = 0;
        loop {
            let size = file.metadata().await.map_err(text)?.len();
            progress.done.store(size, Relaxed);
            let url = &source.urls[resume.ends.len()];
            let max = sample.then_some(SAMPLE_BYTES);
            let Err(e) = fetch(client, url, &mut file, start, size - start, max, progress).await else { break };
            // Tokio finishes writes in the background: wait, so the size is right.
            file.flush().await.map_err(text)?;
            failed += 1;
            if failed == 3 {
                return Err(e);
            }
            tokio::time::sleep(Duration::from_secs(3 * failed)).await;
        }
        let end = file.metadata().await.map_err(text)?.len();
        resume.ends.push(end);
        if let Some(live) = &live {
            live.finished_file(end);
        }
        fs::write(&note, serde_json::to_vec(&resume).map_err(text)?).await.map_err(text)?;
    }
    progress.speed.store(0, Relaxed);
    Ok(())
}

/// Removes what an unfinished download left behind.
pub async fn clean(out: &Path) {
    for ext in ["part", "part.json", "tmp.mp4"] {
        let _ = fs::remove_file(out.with_extension(ext)).await;
    }
}

pub async fn episode(client: &Client, ep_id: u64, out: &Path, progress: &Progress, sample: bool) -> Result<(), String> {
    let source = find_source(client, ep_id).await?;
    if let Some(dir) = out.parent() {
        fs::create_dir_all(dir).await.map_err(text)?;
    }
    fetch_all(client, &source, out, progress, sample).await?;
    let part = out.with_extension("part");
    if source.hls {
        // Same picture and sound, only in an MP4 that browsers can play.
        let tmp = out.with_extension("tmp.mp4");
        let result = Command::new("ffmpeg")
            .args(["-nostdin", "-y", "-v", "error", "-i"])
            .arg(&part)
            .args(["-map", "0:v:0", "-map", "0:a:0?", "-c", "copy", "-movflags", "+faststart"])
            .arg(&tmp)
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| format!("Failed to run ffmpeg: {e}"))?;
        if !result.status.success() {
            let err = String::from_utf8_lossy(&result.stderr);
            return Err(format!("ffmpeg failed: {}", err.lines().last().unwrap_or("no message")));
        }
        fs::rename(&tmp, out).await.map_err(text)?;
    } else {
        fs::rename(&part, out).await.map_err(text)?;
    }
    clean(out).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_ranges_of_the_same_file() {
        let list = "#EXTM3U\n#EXTINF:1,\n#EXT-X-BYTERANGE:100@0\nhttps://b.test/x0.ts\n#EXTINF:1,\n#EXT-X-BYTERANGE:50@100\nhttps://b.test/x0.ts\n#EXTINF:1,\n#EXT-X-BYTERANGE:70@0\nx1.ts\n";
        let got = read_playlist("https://a.test/dir/list.m3u8", list).unwrap();
        assert_eq!(got.urls, ["https://b.test/x0.ts", "https://a.test/dir/x1.ts"]);
    }

    #[test]
    fn knows_where_the_pieces_are() {
        let list = "#EXTM3U\n#EXTINF:10.5,\n#EXT-X-BYTERANGE:100@0\nx0.ts\n#EXTINF:1,\n#EXT-X-BYTERANGE:50\nx0.ts\n#EXTINF:2,\n#EXT-X-BYTERANGE:70@0\nx1.ts\n";
        let got = read_playlist("https://a.test/list.m3u8", list).unwrap();
        let want = [(10.5, 0, 0, 100), (1.0, 0, 100, 50), (2.0, 1, 0, 70)];
        assert_eq!(got.pieces, want.map(|(seconds, file, at, len)| Piece { seconds, file, at, len }));
        let whole = read_playlist("https://a.test/list.m3u8", "#EXTINF:1,\nx0.ts\n#EXTINF:1,\n#EXT-X-BYTERANGE:5@0\nx1.ts\n").unwrap();
        assert!(whole.pieces.is_empty());
    }

    #[test]
    fn refuses_encrypted_and_empty_lists() {
        assert!(read_playlist("https://a.test/l", "#EXTM3U\n").is_err());
        assert!(read_playlist("https://a.test/l", "#EXT-X-KEY:METHOD=AES-128\na.ts").is_err());
    }

    #[test]
    fn picks_the_best_variant() {
        let list = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=5\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=9,RESOLUTION=1x1\nhigh.m3u8\n";
        assert_eq!(best_variant(list), Some("high.m3u8"));
        assert_eq!(best_variant("#EXTINF:1,\na.ts"), None);
    }
}
