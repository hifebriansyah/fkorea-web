//! Playing an episode that is still being downloaded, from its unfinished file.

use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use std::{
    fs::File,
    io,
    os::unix::fs::FileExt,
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicI64, Ordering::Relaxed},
    },
    time::Duration,
};

const CHUNK: u64 = 256 * 1024;
const LOOK_AGAIN: Duration = Duration::from_millis(200);

/// One piece of an HLS video: some bytes of one of the source's files.
#[derive(Clone, Debug, PartialEq)]
pub struct Piece {
    pub seconds: f64,
    pub file: usize,
    pub at: u64,
    pub len: u64,
}

/// The file stays open, so what was started can be played to the end after it is removed.
pub struct Live {
    part: File,
    /// Empty for a plain MP4.
    pieces: Vec<Piece>,
    /// Size of a plain MP4.
    total: u64,
    /// Where the finished files of the source end in ours.
    ends: Mutex<Vec<u64>>,
    /// Nothing more will be written.
    over: AtomicBool,
    /// When somebody last asked for it. 0 means never.
    pub used: AtomicI64,
}

impl Live {
    /// None if this source can only be played when it is complete.
    pub fn open(part: &Path, pieces: Vec<Piece>, total: Option<u64>, ends: Vec<u64>) -> Option<Self> {
        if pieces.is_empty() && total.is_none() {
            return None;
        }
        Some(Live {
            part: File::open(part).ok()?,
            pieces,
            total: total.unwrap_or(0),
            ends: Mutex::new(ends),
            over: AtomicBool::new(false),
            used: AtomicI64::new(0),
        })
    }

    fn ends(&self) -> MutexGuard<'_, Vec<u64>> {
        self.ends.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn finished_file(&self, end: u64) {
        self.ends().push(end);
    }

    pub fn finish(&self) {
        self.over.store(true, Relaxed);
    }

    pub fn is_hls(&self) -> bool {
        !self.pieces.is_empty()
    }

    /// Whether there is enough to start with.
    pub fn ready(&self, done: u64) -> bool {
        match self.pieces.first() {
            Some(first) => done >= first.len,
            None => index_end(&self.part).is_some_and(|end| done > end),
        }
    }

    /// All pieces, also those that are not here yet: so the player knows the full length.
    pub fn playlist(&self) -> String {
        let longest = self.pieces.iter().map(|p| p.seconds).fold(1.0, f64::max).ceil();
        let mut out = format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{longest}\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n");
        for (i, p) in self.pieces.iter().enumerate() {
            out.push_str(&format!("#EXTINF:{:.6},\n{i}.ts\n", p.seconds));
        }
        out + "#EXT-X-ENDLIST\n"
    }

    pub fn piece(self: Arc<Self>, i: usize) -> Option<Response> {
        let Piece { file, at, len, .. } = self.pieces.get(i)?.clone();
        Some(([(header::CONTENT_TYPE, "video/mp2t"), (header::CACHE_CONTROL, "no-store")], self.body(file, at, at + len)).into_response())
    }

    /// The MP4, or the part of it that the player asks for.
    pub fn video(self: Arc<Self>, headers: &HeaderMap) -> Response {
        let (total, wanted) = (self.total, headers.get(header::RANGE).and_then(|v| v.to_str().ok()));
        let kind = [(header::CONTENT_TYPE, "video/mp4"), (header::ACCEPT_RANGES, "bytes"), (header::CACHE_CONTROL, "no-store")];
        match wanted.map(|w| range(w, total)) {
            None => (kind, [(header::CONTENT_LENGTH, total.to_string())], self.body(0, 0, total)).into_response(),
            Some(None) => (StatusCode::RANGE_NOT_SATISFIABLE, [(header::CONTENT_RANGE, format!("bytes */{total}"))]).into_response(),
            Some(Some((from, to))) => {
                let size = [(header::CONTENT_LENGTH, (to - from).to_string()), (header::CONTENT_RANGE, format!("bytes {from}-{}/{total}", to - 1))];
                (StatusCode::PARTIAL_CONTENT, kind, size, self.body(0, from, to)).into_response()
            }
        }
    }

    /// Bytes `from..to` of one file of the source. Waits for what is not here yet.
    fn body(self: Arc<Self>, file: usize, from: u64, to: u64) -> Body {
        Body::from_stream(stream::unfold((self, from), move |(live, at)| async move {
            loop {
                if at >= to {
                    return None;
                }
                let over = live.over.load(Relaxed); // before reading, or the last bytes could be missed
                let place = {
                    let ends = live.ends();
                    let start = if file == 0 { Some(0) } else { ends.get(file - 1).copied() };
                    start.map(|s| (s + at, ends.get(file).map_or(s + to, |end| (s + to).min(*end))))
                };
                if let Some((pos, end)) = place {
                    if pos >= end {
                        return None;
                    }
                    let reader = live.clone();
                    let read = tokio::task::spawn_blocking(move || {
                        let mut buf = vec![0; CHUNK.min(end - pos) as usize];
                        let n = reader.part.read_at(&mut buf, pos)?;
                        buf.truncate(n);
                        Ok::<_, io::Error>(buf)
                    });
                    match read.await.map_err(io::Error::other).and_then(|r| r) {
                        Ok(buf) if buf.is_empty() => {}
                        Ok(buf) => {
                            let next = at + buf.len() as u64;
                            return Some((Ok(Bytes::from(buf)), (live, next)));
                        }
                        Err(e) => return Some((Err(e), (live, to))),
                    }
                }
                if over {
                    return Some((Err(io::Error::other("the download stopped")), (live, to)));
                }
                tokio::time::sleep(LOOK_AGAIN).await;
            }
        }))
    }
}

/// "bytes=5-" -> (5, total). None if it asks for something outside of the file.
fn range(header: &str, total: u64) -> Option<(u64, u64)> {
    let (from, to) = header.strip_prefix("bytes=")?.split(',').next()?.trim().split_once('-')?;
    let (from, to) = match (from.parse::<u64>(), to.parse::<u64>()) {
        (Ok(from), Ok(to)) => (from, to.saturating_add(1).min(total)),
        (Ok(from), Err(_)) if to.is_empty() => (from, total),
        (Err(_), Ok(last)) if from.is_empty() => (total.saturating_sub(last), total),
        _ => return None,
    };
    (from < to).then_some((from, to))
}

/// Where the MP4's index ends. None if it is not here yet, or comes after the video: then
/// nothing can be played before the end of the download.
fn index_end(file: &File) -> Option<u64> {
    let mut at = 0;
    loop {
        let mut head = [0; 8];
        file.read_exact_at(&mut head, at).ok()?;
        let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as u64;
        match &head[4..] {
            b"moov" => return Some(at + size),
            b"mdat" => return None,
            _ if size < 8 => return None,
            _ => at += size,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{env, fs, io::Write};

    fn file(name: &str) -> std::path::PathBuf {
        env::temp_dir().join(format!("fkorea-{}-{name}", std::process::id()))
    }

    async fn read(answer: Response) -> Result<Vec<u8>, axum::Error> {
        axum::body::to_bytes(answer.into_body(), usize::MAX).await.map(Vec::from)
    }

    #[test]
    fn reads_ranges() {
        assert_eq!(range("bytes=0-1", 10), Some((0, 2)));
        assert_eq!(range("bytes=4-", 10), Some((4, 10)));
        assert_eq!(range("bytes=4-99", 10), Some((4, 10)));
        assert_eq!(range("bytes=-3", 10), Some((7, 10)));
        assert_eq!(range("bytes=10-", 10), None);
        assert_eq!(range("lines=1-2", 10), None);
    }

    #[test]
    fn finds_the_index() {
        let path = file("index");
        let mut front = b"\0\0\0\x08ftyp\0\0\0\x10moov".to_vec();
        fs::write(&path, &front).unwrap();
        let live = Live::open(&path, vec![], Some(100), vec![]).unwrap();
        assert!(!live.ready(16) && !live.ready(24) && live.ready(25));
        front[12..16].copy_from_slice(b"mdat");
        fs::write(&path, &front).unwrap();
        assert!(!live.ready(99));
        fs::remove_file(path).unwrap();
        assert!(Live::open(&file("none"), vec![], None, vec![]).is_none());
    }

    #[tokio::test]
    async fn waits_for_what_is_missing() {
        let path = file("wait");
        let mut out = File::create(&path).unwrap();
        let pieces = [(0, 0, 3), (1, 0, 2), (1, 2, 9)].map(|(file, at, len)| Piece { seconds: 1.5, file, at, len });
        let live = Arc::new(Live::open(&path, pieces.to_vec(), None, vec![]).unwrap());
        assert!(live.playlist().contains("#EXTINF:1.500000,\n2.ts\n#EXT-X-ENDLIST"));
        let asked = tokio::spawn(read(live.clone().piece(1).unwrap()));
        out.write_all(b"abcd").unwrap();
        assert_eq!(read(live.clone().piece(0).unwrap()).await.unwrap(), b"abc");
        assert!(!asked.is_finished());
        live.finished_file(4);
        out.write_all(b"efgh").unwrap();
        assert_eq!(asked.await.unwrap().unwrap(), b"ef");
        // The list said nine bytes, but the file only had two more.
        live.finished_file(8);
        live.finish();
        fs::remove_file(path).unwrap();
        assert_eq!(read(live.clone().piece(2).unwrap()).await.unwrap(), b"gh");
        assert!(live.piece(3).is_none());
    }

    #[tokio::test]
    async fn says_when_the_download_stopped() {
        let path = file("stop");
        fs::write(&path, b"abc").unwrap();
        let live = Arc::new(Live::open(&path, vec![], Some(10), vec![]).unwrap());
        fs::remove_file(path).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, "bytes=1-2".parse().unwrap());
        let answer = live.clone().video(&headers);
        assert_eq!(answer.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(answer.headers()[header::CONTENT_RANGE], "bytes 1-2/10");
        assert_eq!(read(answer).await.unwrap(), b"bc");
        live.finish();
        assert!(read(live.video(&HeaderMap::new())).await.is_err());
    }
}
