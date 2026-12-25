//! The web page and its API.

use crate::{
    download::{self, Progress},
    kisskh::{Client, Order},
    live::Live,
    remote,
    store::{Job, Store},
    subs,
};
use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    env,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, atomic::Ordering::Relaxed},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{fs, process::Command, sync::Notify};
use tower::ServiceExt;
use tower_http::services::ServeFile;

const DEFAULT_ADDR: &str = "127.0.0.1:3007";
const DETAIL_SECONDS: i64 = 10 * 60;
const AUTO_EVERY: Duration = Duration::from_secs(30 * 60);
const AUTO_NEWEST: usize = 5;
/// How long the unfinished file of an episode somebody watched stays open after the last look.
const KEEP_LIVE_SECONDS: i64 = 60 * 60;
const DEFAULT_LIMIT_KB: u64 = 1024;
const MAX_COVER_BYTES: usize = 15 * 1024 * 1024;

struct Active {
    ep_id: u64,
    progress: Arc<Progress>,
    cancel: Arc<Notify>,
}

impl Active {
    fn live(&self) -> Option<Arc<Live>> {
        self.progress.live.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

struct App {
    client: Client,
    store: Store,
    data: PathBuf,
    active: Mutex<Option<Active>>,
    /// Complete now, but watched from the unfinished file.
    kept: Mutex<HashMap<u64, Arc<Live>>>,
    wake: Notify,
}

type Shared = State<Arc<App>>;

/// Answers with the reason, and a status the page can check.
pub struct Failure(pub StatusCode, pub String);

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}
impl From<rusqlite::Error> for Failure {
    fn from(e: rusqlite::Error) -> Self {
        Failure(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    }
}
impl From<reqwest::Error> for Failure {
    fn from(e: reqwest::Error) -> Self {
        Failure(StatusCode::BAD_GATEWAY, format!("kisskh did not answer: {}", e.without_url()))
    }
}
fn not_found() -> Failure {
    Failure(StatusCode::NOT_FOUND, "Not found".into())
}
type Answer = Result<Json<Value>, Failure>;

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

impl App {
    fn active(&self) -> MutexGuard<'_, Option<Active>> {
        self.active.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn kept(&self) -> MutexGuard<'_, HashMap<u64, Arc<Live>>> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The unfinished file of an episode, to play it from.
    fn live(&self, ep_id: u64) -> Option<Arc<Live>> {
        let active = self.active().as_ref().filter(|a| a.ep_id == ep_id).and_then(Active::live);
        let live = active.or_else(|| self.kept().get(&ep_id).cloned())?;
        live.used.store(now(), Relaxed);
        Some(live)
    }

    fn video(&self, job: &Job) -> PathBuf {
        self.data.join("downloads").join(job.drama_id.to_string()).join(format!("{}.mp4", job.ep_id))
    }

    fn limit_kb(&self) -> u64 {
        self.store.setting("limit_kb").and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_LIMIT_KB)
    }

    fn auto(&self) -> bool {
        self.store.setting("auto").as_deref() != Some("0")
    }

    fn job_json(&self, job: &Job) -> Value {
        let mut out = json!(job);
        if let Some(a) = self.active().as_ref().filter(|a| a.ep_id == job.ep_id) {
            out["done"] = a.progress.done.load(Relaxed).into();
            out["total"] = a.progress.total.load(Relaxed).into();
            out["speed"] = a.progress.speed.load(Relaxed).into();
            // The address to play it from already.
            if let Some(live) = a.live().filter(|l| l.ready(a.progress.done.load(Relaxed))) {
                let id = job.ep_id;
                out["play"] = if live.is_hls() { format!("/live/{id}/index.m3u8") } else { format!("/video/{id}") }.into();
            }
        }
        out
    }

    /// Saves the newest details, unless they were asked for a moment ago.
    async fn refresh(&self, id: u64) -> Result<(), Failure> {
        let known = self.store.drama(id)?;
        if known.as_ref().is_some_and(|d| now() - d.fetched_at < DETAIL_SECONDS) {
            return Ok(());
        }
        match self.client.drama(id).await {
            Ok(d) => Ok(self.store.save_detail(&d, now())?),
            // Offline: what we have is better than nothing.
            Err(_) if known.is_some_and(|d| d.fetched_at > 0) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    tab: String,
}

async fn lists(State(app): Shared, Query(q): Query<ListQuery>) -> Answer {
    let order = match q.tab.as_str() {
        "new" => Order::Newest,
        "popular" => Order::Popular,
        _ => return Ok(Json(json!({ "items": app.store.listed()? }))),
    };
    let key = format!("tab_{}", q.tab);
    let ids: Vec<u64> = match app.client.korean(order).await {
        Ok(found) => {
            app.store.save_found(&found)?;
            let ids = found.iter().map(|f| f.id).collect();
            app.store.set_setting(&key, &json!(ids).to_string())?;
            ids
        }
        Err(e) => match app.store.setting(&key).and_then(|v| serde_json::from_str(&v).ok()) {
            Some(ids) => ids,
            None => return Err(e.into()),
        },
    };
    Ok(Json(json!({ "items": app.store.cards(&ids)? })))
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
}

async fn search(State(app): Shared, Query(q): Query<SearchQuery>) -> Answer {
    let found = app.client.search_dramas(q.q.trim()).await?;
    app.store.save_found(&found)?;
    let ids: Vec<u64> = found.iter().map(|f| f.id).collect();
    Ok(Json(json!({ "items": app.store.cards(&ids)? })))
}

async fn drama(State(app): Shared, Path(id): Path<u64>) -> Answer {
    app.refresh(id).await?;
    let drama = app.store.drama(id)?.ok_or_else(not_found)?;
    let jobs: HashMap<u64, Job> = app.store.jobs_of(id)?.into_iter().map(|j| (j.ep_id, j)).collect();
    let episodes: Vec<Value> = drama
        .episodes
        .iter()
        .map(|e| {
            let job = jobs.get(&e.id).map(|j| app.job_json(j));
            json!({ "id": e.id, "number": e.number, "sub": e.sub, "job": job })
        })
        .collect();
    Ok(Json(json!({ "drama": drama, "episodes": episodes })))
}

#[derive(Deserialize)]
struct ListChange {
    id: u64,
    on: bool,
}

async fn change_list(State(app): Shared, Json(c): Json<ListChange>) -> Answer {
    if !app.store.set_listed(c.id, c.on.then(now))? {
        return Err(not_found());
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Wanted {
    drama_id: u64,
    episodes: Vec<u64>,
}

async fn add_download(State(app): Shared, Json(w): Json<Wanted>) -> Answer {
    let drama = app.store.drama(w.drama_id)?.ok_or_else(not_found)?;
    let episodes: Vec<_> = drama.episodes.into_iter().filter(|e| w.episodes.contains(&e.id)).collect();
    app.store.enqueue(drama.id, &episodes, false)?;
    app.wake.notify_one();
    Ok(Json(json!({ "queued": episodes.len() })))
}

async fn cancel_download(State(app): Shared, Path(ep_id): Path<u64>) -> Answer {
    // The worker takes episodes under this lock, so one cannot slip through in between.
    let active = app.active();
    match active.as_ref().filter(|a| a.ep_id == ep_id) {
        Some(a) => a.cancel.notify_one(),
        None => app.store.cancel_queued(ep_id)?,
    }
    Ok(Json(json!({ "ok": true })))
}

async fn downloads(State(app): Shared) -> Answer {
    let waiting: Vec<Value> = app.store.waiting()?.iter().map(|j| app.job_json(j)).collect();
    Ok(Json(json!({ "waiting": waiting, "history": app.store.history()? })))
}

async fn settings(State(app): Shared) -> Json<Value> {
    Json(json!({ "limitKb": app.limit_kb(), "auto": app.auto() }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewSettings {
    limit_kb: u64,
    auto: bool,
}

async fn save_settings(State(app): Shared, Json(s): Json<NewSettings>) -> Answer {
    app.store.set_setting("limit_kb", &s.limit_kb.to_string())?;
    app.store.set_setting("auto", if s.auto { "1" } else { "0" })?;
    if let Some(a) = app.active().as_ref() {
        a.progress.limit.store(s.limit_kb.saturating_mul(1024), Relaxed);
    }
    Ok(Json(json!({ "ok": true })))
}

async fn disk(State(app): Shared) -> Answer {
    let bad = || Failure(StatusCode::INTERNAL_SERVER_ERROR, "Cannot read the free disk space".into());
    let out = Command::new("df").arg("-Pk").arg(&app.data).output().await.map_err(|_| bad())?;
    let out = String::from_utf8_lossy(&out.stdout);
    // Filesystem 1024-blocks Used Available Capacity Mounted
    let numbers: Vec<u64> = out.lines().nth(1).unwrap_or("").split_whitespace().filter_map(|c| c.parse().ok()).collect();
    let [total, _, free, ..] = numbers[..] else { return Err(bad()) };
    Ok(Json(json!({ "totalBytes": total * 1024, "freeBytes": free * 1024, "freePercent": free * 100 / total.max(1) })))
}

fn done_job(app: &App, ep_id: u64) -> Result<Job, Failure> {
    app.store.job(ep_id)?.filter(|j| j.state == "done").ok_or_else(not_found)
}

/// The job of an episode that can be played: complete, or on its way.
fn playable_job(app: &App, ep_id: u64) -> Result<Job, Failure> {
    match app.live(ep_id) {
        Some(_) => app.store.job(ep_id)?.ok_or_else(not_found),
        None => done_job(app, ep_id),
    }
}

/// `index.m3u8` and its pieces `0.ts`, `1.ts` ...
async fn live(State(app): Shared, Path((ep_id, name)): Path<(u64, String)>) -> Result<Response, Failure> {
    let live = app.live(ep_id).filter(|l| l.is_hls()).ok_or_else(not_found)?;
    if name == "index.m3u8" {
        let kind = [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl"), (header::CACHE_CONTROL, "no-store")];
        return Ok((kind, live.playlist()).into_response());
    }
    let piece = name.strip_suffix(".ts").and_then(|n| n.parse().ok());
    piece.and_then(|i| live.piece(i)).ok_or_else(not_found)
}

async fn video(State(app): Shared, Path(ep_id): Path<u64>, headers: HeaderMap, req: Request) -> Result<Response, Failure> {
    if let Some(live) = app.live(ep_id).filter(|l| !l.is_hls()) {
        return Ok(live.video(&headers));
    }
    let job = done_job(&app, ep_id)?;
    match ServeFile::new(app.video(&job)).oneshot(req).await {
        Ok(r) => Ok(r.into_response()),
        Err(never) => match never {},
    }
}

async fn subtitles(State(app): Shared, Path(ep_id): Path<u64>) -> Answer {
    let video = app.video(&playable_job(&app, ep_id)?);
    let mut langs = subs::saved(&video).await;
    if langs.is_empty() {
        // It may still be on its way, or was downloaded before it had subtitles.
        let _ = subs::save(&app.client, ep_id, &video).await;
        langs = subs::saved(&video).await;
    }
    Ok(Json(json!({ "langs": langs })))
}

async fn subtitle(State(app): Shared, Path((ep_id, lang)): Path<(u64, String)>) -> Result<Response, Failure> {
    if !subs::valid_lang(&lang) {
        return Err(not_found());
    }
    let video = app.video(&playable_job(&app, ep_id)?);
    let vtt = fs::read(subs::file(&video, &lang)).await.map_err(|_| not_found())?;
    Ok(([(header::CONTENT_TYPE, "text/vtt; charset=utf-8")], vtt).into_response())
}

/// Never SVG or HTML: those could run scripts on this page's address.
fn picture_type(raw: &[u8]) -> Option<&'static str> {
    match raw {
        [0xff, 0xd8, 0xff, ..] => Some("image/jpeg"),
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        [_, _, _, _, b'f', b't', b'y', b'p', b'a', b'v', b'i', ..] => Some("image/avif"),
        _ => None,
    }
}

async fn cover(State(app): Shared, Path(id): Path<u64>) -> Result<Response, Failure> {
    let file = app.data.join("covers").join(id.to_string());
    let raw = match fs::read(&file).await {
        Ok(raw) => raw,
        Err(_) => {
            let url = app.store.cover(id)?.filter(|u| !u.is_empty()).ok_or_else(not_found)?;
            let mut resp = app.client.http.get(url).send().await?.error_for_status()?;
            let mut raw = Vec::new();
            while let Some(chunk) = resp.chunk().await? {
                raw.extend_from_slice(&chunk);
                if raw.len() > MAX_COVER_BYTES {
                    return Err(not_found());
                }
            }
            if picture_type(&raw).is_some() {
                let _ = fs::write(&file, &raw).await;
            }
            raw
        }
    };
    let kind = picture_type(&raw).ok_or_else(not_found)?;
    Ok(([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "max-age=86400")], raw).into_response())
}

/// Downloads the queue, one episode at a time.
async fn work(app: Arc<App>) {
    loop {
        let next = {
            let mut active = app.active();
            let next = app.store.next().unwrap_or_else(|e| {
                eprintln!("Cannot read the queue: {e}");
                None
            });
            next.map(|job| {
                let progress = Arc::new(Progress::default());
                progress.limit.store(app.limit_kb().saturating_mul(1024), Relaxed);
                let cancel = Arc::new(Notify::new());
                *active = Some(Active { ep_id: job.ep_id, progress: progress.clone(), cancel: cancel.clone() });
                (job, progress, cancel)
            })
        };
        let Some((job, progress, cancel)) = next else {
            app.wake.notified().await;
            continue;
        };
        let video = app.video(&job);
        let result = tokio::select! {
            r = download::episode(&app.client, job.ep_id, &video, &progress, false) => Some(r),
            _ = cancel.notified() => None,
        };
        let live = progress.live.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(live) = &live {
            live.finish();
        }
        let (state, error) = match &result {
            Some(Ok(())) => {
                if let Err(e) = subs::save(&app.client, job.ep_id, &video).await {
                    eprintln!("No subtitles for episode {}: {e}", job.ep_id);
                }
                ("done", "")
            }
            Some(Err(e)) => ("error", e.as_str()),
            None => {
                download::clean(&video).await;
                for lang in subs::saved(&video).await {
                    let _ = fs::remove_file(subs::file(&video, &lang)).await;
                }
                ("cancelled", "")
            }
        };
        let size = fs::metadata(&video).await.map_or(0, |m| m.len());
        if let Some(live) = live.filter(|l| state == "done" && l.is_hls() && l.used.load(Relaxed) > 0) {
            app.kept().insert(job.ep_id, live.clone());
            tokio::spawn(forget_later(app.clone(), job.ep_id, live));
        }
        let mut active = app.active();
        if let Err(e) = app.store.finish(job.ep_id, state, error, size, now()) {
            eprintln!("Cannot save the download: {e}");
        }
        *active = None;
    }
}

/// Closes the unfinished file when nobody watches it any more. That also frees its disk space.
async fn forget_later(app: Arc<App>, ep_id: u64, live: Arc<Live>) {
    while now() - live.used.load(Relaxed) < KEEP_LIVE_SECONDS {
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
    app.kept().remove(&ep_id);
}

/// Queues new episodes of the titles in the list that are still running.
async fn check_new(app: &App) -> Result<(), Failure> {
    for id in app.store.listed()?.iter().map(|c| c.id) {
        if app.refresh(id).await.is_err() {
            continue;
        }
        let Some(drama) = app.store.drama(id)?.filter(|d| d.status == "Ongoing") else { continue };
        // Without subtitles it is too early.
        let newest: Vec<_> = drama.episodes.into_iter().rev().take(AUTO_NEWEST).filter(|e| e.sub > 0).collect();
        app.store.enqueue(id, &newest, true)?;
        app.wake.notify_one();
    }
    Ok(())
}

async fn watch(app: Arc<App>) {
    tokio::time::sleep(Duration::from_secs(15)).await;
    loop {
        if app.auto()
            && let Err(e) = check_new(&app).await
        {
            eprintln!("The check for new episodes failed: {}", e.1);
        }
        tokio::time::sleep(AUTO_EVERY).await;
    }
}

async fn page() -> Html<&'static str> {
    Html(include_str!("../index.html"))
}

/// https://github.com/video-dev/hls.js, for browsers that cannot play a playlist.
async fn hls_js() -> Response {
    ([(header::CONTENT_TYPE, "text/javascript"), (header::CACHE_CONTROL, "max-age=86400")], include_str!("../vendor/hls.light.min.js")).into_response()
}

async fn logo() -> Response {
    ([(header::CONTENT_TYPE, "image/svg+xml")], include_str!("../logo.svg")).into_response()
}

pub async fn serve() -> Result<(), String> {
    let data = match env::var_os("FKOREA_DATA") {
        Some(dir) => PathBuf::from(dir),
        None => env::home_dir().ok_or("No home folder. Set FKOREA_DATA")?.join(".local/share/fkorea"),
    };
    fs::create_dir_all(data.join("covers")).await.map_err(|e| format!("{}: {e}", data.display()))?;
    let addr = env::var("FKOREA_ADDR").unwrap_or_else(|_| DEFAULT_ADDR.into());
    let listener = tokio::net::TcpListener::bind(&addr).await.map_err(|e| format!("{addr}: {e}"))?;
    let app = Arc::new(App {
        client: Client::new().map_err(|e| e.to_string())?,
        store: Store::open(&data.join("fkorea.db")).map_err(|e| e.to_string())?,
        data,
        active: Mutex::new(None),
        kept: Mutex::default(),
        wake: Notify::new(),
    });
    tokio::spawn(work(app.clone()));
    tokio::spawn(watch(app.clone()));

    let router = Router::new()
        .route("/", get(page))
        .route("/search", get(page))
        .route("/downloads", get(page))
        .route("/drama/{id}", get(page))
        .route("/logo.svg", get(logo))
        .route("/cover/{id}", get(cover))
        .route("/hls.js", get(hls_js))
        .route("/video/{ep}", get(video))
        .route("/live/{ep}/{name}", get(live))
        .route("/sub/{ep}/{lang}", get(subtitle))
        .route("/api/lists", get(lists))
        .route("/api/list", post(change_list))
        .route("/api/search", get(search))
        .route("/api/drama/{id}", get(drama))
        .route("/api/subs/{ep}", get(subtitles))
        .route("/api/download", post(add_download))
        .route("/api/download/{ep}", delete(cancel_download))
        .route("/api/downloads", get(downloads))
        .route("/api/settings", get(settings).post(save_settings))
        .route("/api/disk", get(disk))
        .with_state(app)
        .merge(remote::router());
    println!("fkorea is on http://{addr}");
    axum::serve(listener, router).await.map_err(|e| e.to_string())
}
