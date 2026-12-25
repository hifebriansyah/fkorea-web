//! The remote control: an open web page (the "screen") shows a code, a phone joins with it and
//! sends commands. The screen listens on one long response (server-sent events); a phone asks for
//! the screen's state and gets the answer when it changes. Everything is in memory only.
//! It works like ../fanime-web/remote.go.

use crate::server::Failure;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::stream;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, watch};

/// How long a phone's question for news stays open.
const WAIT: Duration = Duration::from_secs(10);
/// A phone that has not asked for so long has left.
const PHONE_LEFT: Duration = Duration::from_secs(15);
/// A screen that went away may come back with its code.
const SCREEN_LEFT: Duration = Duration::from_secs(120);
const BEAT: Duration = Duration::from_secs(5);
const MAX_SCREENS: usize = 100;
const MAX_PHONES: usize = 20;

const COMMANDS: [&str; 12] =
    ["open", "toggle", "seek", "jump", "prev", "next", "subs", "volume", "mute", "rate", "full", "close"];

struct Phone {
    name: String,
    seen: Instant,
}

struct Screen {
    key: String,
    state: Option<Value>,
    state_at: Instant,
    /// Never repeats, also not after a restart of the server or with a new screen.
    version: watch::Sender<i64>,
    /// Events to the open page, and the number of that page.
    stream: Option<(u64, mpsc::Sender<String>)>,
    lost_at: Instant,
    phones: HashMap<String, Phone>,
    /// The phone names the page was told last.
    shown: Vec<String>,
}

fn millis() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn random<const N: usize>() -> [u8; N] {
    let mut raw = [0; N];
    getrandom::fill(&mut raw).expect("the system gives random numbers");
    raw
}

fn new_key() -> String {
    random::<16>().iter().map(|b| format!("{b:02x}")).collect()
}

fn valid_code(code: &str) -> bool {
    code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit())
}

impl Screen {
    fn new(key: String) -> Self {
        Self {
            key,
            state: None,
            state_at: Instant::now(),
            version: watch::Sender::new(millis()),
            stream: None,
            lost_at: Instant::now(),
            phones: HashMap::new(),
            shown: Vec::new(),
        }
    }

    /// False if no page is listening.
    fn send(&self, event: &str, data: &Value) -> bool {
        let message = format!("event: {event}\ndata: {data}\n\n");
        self.stream.as_ref().is_some_and(|(_, s)| s.try_send(message).is_ok())
    }

    fn touch(&self) {
        self.version.send_modify(|v| *v = millis().max(*v + 1));
    }

    /// Drops the phones that left and tells the page which ones are here, if that changed.
    fn tell_phones(&mut self) {
        self.phones.retain(|_, p| p.seen.elapsed() <= PHONE_LEFT);
        let mut names: Vec<String> = self.phones.values().map(|p| p.name.clone()).collect();
        names.sort();
        if names != self.shown && self.send("phones", &json!(names)) {
            self.shown = names;
        }
    }
}

#[derive(Default)]
struct Screens {
    all: HashMap<String, Screen>,
    pages: u64,
}

impl Screens {
    fn drop_old(&mut self) {
        self.all.retain(|_, s| s.stream.is_some() || s.lost_at.elapsed() <= SCREEN_LEFT);
    }

    /// Gives a page its old screen back, or a new one. None when there are too many.
    fn open(&mut self, code: &str, key: &str) -> Option<String> {
        self.drop_old();
        if let Some(s) = self.all.get_mut(code).filter(|s| s.key == key) {
            s.send("replaced", &Value::Null); // to a copied tab, or the page before a reload
            s.stream = None;
            return Some(code.into());
        }
        if self.all.len() >= MAX_SCREENS {
            return None;
        }
        // A page that comes back after a restart of the server keeps its code, so phones find it again.
        let (code, key) = if valid_code(code) && key.len() == 32 && !self.all.contains_key(code) {
            (code.to_string(), key.to_string())
        } else {
            let mut code;
            loop {
                code = format!("{:06}", u32::from_le_bytes(random()) % 1_000_000);
                if !self.all.contains_key(&code) {
                    break (code, new_key());
                }
            }
        };
        self.all.insert(code.clone(), Screen::new(key));
        Some(code)
    }
}

#[derive(Clone, Default)]
struct Remote(Arc<Mutex<Screens>>);

impl Remote {
    fn lock(&self) -> MutexGuard<'_, Screens> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Lives as long as the page's long response.
struct Page {
    remote: Remote,
    code: String,
    number: u64,
    events: mpsc::Receiver<String>,
    beat: tokio::time::Interval,
}

impl Page {
    fn screen<T>(&self, work: impl FnOnce(&mut Screen) -> T) -> Option<T> {
        let mut screens = self.remote.lock();
        let screen = screens.all.get_mut(&self.code)?;
        (screen.stream.as_ref()?.0 == self.number).then(|| work(screen))
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        self.screen(|s| {
            s.stream = None;
            s.lost_at = Instant::now();
            s.touch();
        });
    }
}

fn no_screen() -> Failure {
    Failure(StatusCode::NOT_FOUND, "There is no such web page".into())
}

#[derive(Deserialize)]
struct PageQuery {
    #[serde(default)]
    code: String,
    #[serde(default)]
    key: String,
}

async fn listen(State(remote): State<Remote>, Query(q): Query<PageQuery>) -> Result<Response, Failure> {
    let page = {
        let mut screens = remote.lock();
        let code = screens
            .open(&q.code, &q.key)
            .ok_or_else(|| Failure(StatusCode::SERVICE_UNAVAILABLE, "Too many web pages use a remote".into()))?;
        screens.pages += 1;
        let number = screens.pages;
        let (sender, events) = mpsc::channel(32);
        let screen = screens.all.get_mut(&code).ok_or_else(no_screen)?;
        screen.stream = Some((number, sender));
        screen.shown.clear();
        screen.send("hello", &json!({ "code": code, "key": screen.key }));
        screen.tell_phones();
        screen.touch();
        drop(screens);
        Page { remote, code, number, events, beat: tokio::time::interval(BEAT) }
    };
    let body = Body::from_stream(stream::unfold(page, |mut page| async move {
        let message = tokio::select! {
            biased;
            event = page.events.recv() => event?,
            _ = page.beat.tick() => {
                page.screen(Screen::tell_phones);
                ": still here\n\n".into()
            }
        };
        Some((Ok::<_, Infallible>(Bytes::from(message)), page))
    }));
    Ok(([(header::CONTENT_TYPE, "text/event-stream"), (header::CACHE_CONTROL, "no-store")], body).into_response())
}

#[derive(Deserialize)]
struct Report {
    code: String,
    key: String,
    #[serde(default)]
    state: Option<Value>,
    #[serde(default)]
    bye: bool,
}

/// What the page is doing now, or that it wants no remote any more.
async fn report(State(remote): State<Remote>, Json(r): Json<Report>) -> Result<Json<Value>, Failure> {
    let mut screens = remote.lock();
    let screen = screens.all.get_mut(&r.code).filter(|s| s.key == r.key).ok_or_else(no_screen)?;
    if r.bye {
        screens.all.remove(&r.code);
    } else {
        screen.state = r.state;
        screen.state_at = Instant::now();
        screen.touch();
    }
    Ok(Json(json!({ "ok": true })))
}

fn clean_name(name: &str) -> String {
    let name: String = name.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(40).collect();
    if name.is_empty() { "Phone".into() } else { name }
}

#[derive(Deserialize)]
struct PhoneQuery {
    code: String,
    phone: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    v: i64,
}

/// Tells a phone what the screen is doing. With the version the phone already has, the answer
/// waits until there is a newer one.
async fn state(State(remote): State<Remote>, Query(q): Query<PhoneQuery>) -> Result<Json<Value>, Failure> {
    if q.phone.is_empty() || q.phone.len() > 64 {
        return Err(Failure(StatusCode::BAD_REQUEST, "The phone has no valid name".into()));
    }
    let mut version = {
        let mut screens = remote.lock();
        screens.drop_old();
        let screen = screens.all.get_mut(&q.code).ok_or_else(no_screen)?;
        if !screen.phones.contains_key(&q.phone) && screen.phones.len() >= MAX_PHONES {
            return Err(Failure(StatusCode::SERVICE_UNAVAILABLE, "Too many phones are connected".into()));
        }
        screen.phones.insert(q.phone, Phone { name: clean_name(&q.name), seen: Instant::now() });
        screen.tell_phones();
        screen.version.subscribe()
    };
    // Ends early when the screen is gone, which the lookup below then finds out.
    let _ = tokio::time::timeout(WAIT, version.wait_for(|v| *v != q.v)).await;
    let screens = remote.lock();
    let screen = screens.all.get(&q.code).ok_or_else(no_screen)?;
    let age = if screen.state.is_some() { screen.state_at.elapsed().as_millis() as u64 } else { 0 };
    let version = *screen.version.borrow();
    Ok(Json(json!({ "version": version, "online": screen.stream.is_some(), "state": screen.state, "ageMs": age })))
}

#[derive(Deserialize)]
struct Command {
    code: String,
    r#do: String,
    /// Seconds for seek and jump, 0 to 1 for volume.
    #[serde(default)]
    value: f64,
    /// open: the drama
    #[serde(default)]
    id: u64,
    /// open: the episode's id, not its number
    #[serde(default)]
    ep: u64,
}

/// Passes a phone's command on to the page.
async fn command(State(remote): State<Remote>, Json(c): Json<Command>) -> Result<Json<Value>, Failure> {
    if !COMMANDS.contains(&c.r#do.as_str()) || (c.r#do == "open" && (c.id == 0 || c.ep == 0)) {
        return Err(Failure(StatusCode::BAD_REQUEST, "Unknown command".into()));
    }
    let screens = remote.lock();
    let screen = screens.all.get(&c.code).ok_or_else(no_screen)?;
    if !screen.send("command", &json!({ "do": c.r#do, "value": c.value, "id": c.id, "ep": c.ep })) {
        return Err(Failure(StatusCode::CONFLICT, "The web page does not answer".into()));
    }
    Ok(Json(json!({ "ok": true })))
}

#[derive(Deserialize)]
struct Leave {
    code: String,
    phone: String,
}

async fn leave(State(remote): State<Remote>, Json(l): Json<Leave>) -> Json<Value> {
    if let Some(screen) = remote.lock().all.get_mut(&l.code) {
        screen.phones.remove(&l.phone);
        screen.tell_phones();
    }
    Json(json!({ "ok": true }))
}

pub fn router() -> Router {
    Router::new()
        .route("/api/remote/screen", get(listen).post(report))
        .route("/api/remote/state", get(state))
        .route("/api/remote/command", post(command))
        .route("/api/remote/leave", post(leave))
        .with_state(Remote::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(remote: &Remote, code: &str, key: &str) -> (String, String, mpsc::Receiver<String>) {
        let mut screens = remote.lock();
        let code = screens.open(code, key).unwrap();
        let (sender, events) = mpsc::channel(8);
        let screen = screens.all.get_mut(&code).unwrap();
        screen.stream = Some((1, sender));
        (code, screen.key.clone(), events)
    }

    fn phone(code: &str, v: i64) -> Query<PhoneQuery> {
        Query(PhoneQuery { code: code.into(), phone: "p1".into(), name: " My   phone ".into(), v })
    }

    fn order(code: &str, what: &str, id: u64) -> Json<Command> {
        Json(Command { code: code.into(), r#do: what.into(), value: 0.0, id, ep: id })
    }

    #[tokio::test]
    async fn phone_sees_the_page_and_controls_it() {
        let remote = Remote::default();
        let (code, key, mut events) = page(&remote, "", "");
        assert!(valid_code(&code) && key.len() == 32);
        let news = state(State(remote.clone()), phone(&code, 0)).await.ok().unwrap().0;
        assert_eq!(news["online"], true);
        assert_eq!(events.recv().await.unwrap(), "event: phones\ndata: [\"My phone\"]\n\n");

        // A question with the known version waits for the next report.
        let version = news["version"].as_i64().unwrap();
        let waiting = tokio::spawn(state(State(remote.clone()), phone(&code, version)));
        tokio::task::yield_now().await;
        let said = Report { code: code.clone(), key: key.clone(), state: Some(json!({ "id": 7 })), bye: false };
        assert!(report(State(remote.clone()), Json(said)).await.is_ok());
        assert_eq!(waiting.await.unwrap().ok().unwrap().0["state"]["id"], 7);

        assert!(command(State(remote.clone()), order(&code, "toggle", 0)).await.is_ok());
        assert!(events.recv().await.unwrap().contains("\"do\":\"toggle\""));
        assert_eq!(command(State(remote.clone()), order(&code, "format", 0)).await.err().unwrap().0, StatusCode::BAD_REQUEST);
        assert_eq!(command(State(remote.clone()), order(&code, "open", 0)).await.err().unwrap().0, StatusCode::BAD_REQUEST);
        drop(events);
        assert_eq!(command(State(remote.clone()), order(&code, "open", 3)).await.err().unwrap().0, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn codes_need_their_key_and_end_with_bye() {
        let remote = Remote::default();
        let (code, key, _events) = page(&remote, "", "");
        let wrong = Report { code: code.clone(), key: "x".into(), state: None, bye: true };
        assert!(report(State(remote.clone()), Json(wrong)).await.is_err());
        assert_ne!(remote.lock().open(&code, "x").unwrap(), code);
        assert_eq!(remote.lock().open(&code, &key).unwrap(), code);

        let version = *remote.lock().all[&code].version.borrow();
        let waiting = tokio::spawn(state(State(remote.clone()), phone(&code, version)));
        tokio::task::yield_now().await;
        let bye = Report { code: code.clone(), key: key.clone(), state: None, bye: true };
        assert!(report(State(remote.clone()), Json(bye)).await.is_ok());
        assert_eq!(waiting.await.unwrap().err().unwrap().0, StatusCode::NOT_FOUND);
        // After a restart of the server the page keeps its code.
        assert_eq!(remote.lock().open(&code, &key).unwrap(), code);
    }
}
