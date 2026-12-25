//! What the web server remembers, in one SQLite file.

use crate::kisskh::{DramaDetail, EpisodeItem, SearchResult};
use rusqlite::{Connection, OptionalExtension, Result, Row, params};
use serde::Serialize;
use std::{
    path::Path,
    sync::{Mutex, MutexGuard},
};

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
CREATE TABLE IF NOT EXISTS drama (
    id INTEGER PRIMARY KEY,
    title TEXT NOT NULL,
    cover TEXT NOT NULL DEFAULT '',
    episode_count INTEGER NOT NULL DEFAULT 0,
    description TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT '',
    country TEXT NOT NULL DEFAULT '',
    released TEXT NOT NULL DEFAULT '',
    episodes TEXT NOT NULL DEFAULT '[]',
    fetched_at INTEGER NOT NULL DEFAULT 0,
    listed_at INTEGER
);
CREATE TABLE IF NOT EXISTS download (
    ep_id INTEGER PRIMARY KEY,
    drama_id INTEGER NOT NULL REFERENCES drama(id),
    number REAL NOT NULL,
    state TEXT NOT NULL,
    error TEXT NOT NULL DEFAULT '',
    size INTEGER NOT NULL DEFAULT 0,
    auto INTEGER NOT NULL DEFAULT 0,
    place INTEGER NOT NULL DEFAULT 0,
    finished_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS download_drama ON download(drama_id);
CREATE TABLE IF NOT EXISTS setting (key TEXT PRIMARY KEY, value TEXT NOT NULL);
UPDATE download SET state = 'queued' WHERE state = 'downloading';
";

const CARD: &str = "SELECT d.id, d.title, d.episode_count, d.status,
    (SELECT COUNT(*) FROM download w WHERE w.drama_id = d.id AND w.state = 'done') FROM drama d";
const JOB: &str = "SELECT w.ep_id, w.drama_id, d.title, w.number, w.state, w.error, w.size, w.auto, w.finished_at
    FROM download w JOIN drama d ON d.id = w.drama_id";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Card {
    pub id: u64,
    title: String,
    episodes: u64,
    status: String,
    downloaded: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub ep_id: u64,
    pub drama_id: u64,
    pub title: String,
    pub number: f64,
    pub state: String,
    pub error: String,
    pub size: u64,
    pub auto: bool,
    pub finished_at: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Drama {
    pub id: u64,
    pub title: String,
    pub description: String,
    pub status: String,
    pub country: String,
    pub released: String,
    pub in_list: bool,
    #[serde(skip)]
    pub episodes: Vec<EpisodeItem>,
    #[serde(skip)]
    pub fetched_at: i64,
}

fn card(r: &Row) -> Result<Card> {
    Ok(Card { id: r.get(0)?, title: r.get(1)?, episodes: r.get(2)?, status: r.get(3)?, downloaded: r.get(4)? })
}

fn job(r: &Row) -> Result<Job> {
    Ok(Job {
        ep_id: r.get(0)?,
        drama_id: r.get(1)?,
        title: r.get(2)?,
        number: r.get(3)?,
        state: r.get(4)?,
        error: r.get(5)?,
        size: r.get(6)?,
        auto: r.get(7)?,
        finished_at: r.get(8)?,
    })
}

pub struct Store(Mutex<Connection>);

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch(SCHEMA)?;
        Ok(Self(Mutex::new(db)))
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn save_found(&self, found: &[SearchResult]) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        for f in found {
            tx.execute(
                "INSERT INTO drama (id, title, cover, episode_count) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(id) DO UPDATE SET title = ?2, episode_count = ?4, cover = IIF(?3 = '', cover, ?3)",
                params![f.id, f.title, f.thumbnail.as_deref().unwrap_or(""), f.episodes_count],
            )?;
        }
        tx.commit()
    }

    pub fn save_detail(&self, d: &DramaDetail, now: i64) -> Result<()> {
        let mut episodes = d.episodes.clone();
        episodes.sort_by(|a, b| a.number.total_cmp(&b.number));
        let or = |v: &Option<String>| v.clone().unwrap_or_default();
        self.db().execute(
            "INSERT INTO drama (id, title, cover, episode_count, description, status, country, released, episodes, fetched_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET title = ?2, cover = IIF(?3 = '', cover, ?3), episode_count = ?4,
                description = ?5, status = ?6, country = ?7, released = ?8, episodes = ?9, fetched_at = ?10",
            params![
                d.id,
                d.title,
                or(&d.thumbnail),
                episodes.len() as u64,
                or(&d.description),
                or(&d.status),
                or(&d.country),
                or(&d.release_date),
                serde_json::to_string(&episodes).unwrap_or_else(|_| "[]".into()),
                now
            ],
        )?;
        Ok(())
    }

    pub fn drama(&self, id: u64) -> Result<Option<Drama>> {
        self.db()
            .query_row(
                "SELECT id, title, description, status, country, released, listed_at IS NOT NULL, episodes, fetched_at
                 FROM drama WHERE id = ?1",
                [id],
                |r| {
                    Ok(Drama {
                        id: r.get(0)?,
                        title: r.get(1)?,
                        description: r.get(2)?,
                        status: r.get(3)?,
                        country: r.get(4)?,
                        released: r.get(5)?,
                        in_list: r.get(6)?,
                        episodes: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
                        fetched_at: r.get(8)?,
                    })
                },
            )
            .optional()
    }

    pub fn cover(&self, id: u64) -> Result<Option<String>> {
        self.db().query_row("SELECT cover FROM drama WHERE id = ?1", [id], |r| r.get(0)).optional()
    }

    /// Cards in the order of `ids`.
    pub fn cards(&self, ids: &[u64]) -> Result<Vec<Card>> {
        let db = self.db();
        let mut one = db.prepare(&format!("{CARD} WHERE d.id = ?1"))?;
        let mut out = Vec::new();
        for id in ids {
            out.extend(one.query_row([id], card).optional()?);
        }
        Ok(out)
    }

    pub fn listed(&self) -> Result<Vec<Card>> {
        let db = self.db();
        let mut q = db.prepare(&format!("{CARD} WHERE d.listed_at IS NOT NULL ORDER BY d.listed_at DESC, d.id DESC"))?;
        q.query_map([], card)?.collect()
    }

    /// False if this drama is not known.
    pub fn set_listed(&self, id: u64, at: Option<i64>) -> Result<bool> {
        Ok(self.db().execute("UPDATE drama SET listed_at = ?2 WHERE id = ?1", params![id, at])? > 0)
    }

    /// Adds episodes to the end of the queue. What is there or done already stays as it is.
    /// The automatic check also leaves failed and cancelled episodes alone.
    pub fn enqueue(&self, drama_id: u64, episodes: &[EpisodeItem], auto: bool) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        for ep in episodes {
            tx.execute(
                "INSERT INTO download (ep_id, drama_id, number, state, auto, place)
                 VALUES (?1, ?2, ?3, 'queued', ?4, (SELECT COALESCE(MAX(place), 0) + 1 FROM download))
                 ON CONFLICT(ep_id) DO UPDATE SET state = 'queued', error = '', auto = 0, place = excluded.place
                 WHERE state IN ('error', 'cancelled') AND NOT excluded.auto",
                params![ep.id, drama_id, ep.number, auto],
            )?;
        }
        tx.commit()
    }

    /// Takes the next episode from the queue.
    pub fn next(&self) -> Result<Option<Job>> {
        let db = self.db();
        let next = db.query_row(&format!("{JOB} WHERE w.state = 'queued' ORDER BY w.place LIMIT 1"), [], job).optional()?;
        if let Some(j) = &next {
            db.execute("UPDATE download SET state = 'downloading' WHERE ep_id = ?1", [j.ep_id])?;
        }
        Ok(next)
    }

    pub fn finish(&self, ep_id: u64, state: &str, error: &str, size: u64, now: i64) -> Result<()> {
        self.db().execute(
            "UPDATE download SET state = ?2, error = ?3, size = ?4, finished_at = ?5 WHERE ep_id = ?1",
            params![ep_id, state, error, size, now],
        )?;
        Ok(())
    }

    pub fn cancel_queued(&self, ep_id: u64) -> Result<()> {
        self.db().execute("UPDATE download SET state = 'cancelled' WHERE ep_id = ?1 AND state = 'queued'", [ep_id])?;
        Ok(())
    }

    pub fn job(&self, ep_id: u64) -> Result<Option<Job>> {
        self.db().query_row(&format!("{JOB} WHERE w.ep_id = ?1"), [ep_id], job).optional()
    }

    pub fn jobs_of(&self, drama_id: u64) -> Result<Vec<Job>> {
        let db = self.db();
        let mut q = db.prepare(&format!("{JOB} WHERE w.drama_id = ?1"))?;
        q.query_map([drama_id], job)?.collect()
    }

    pub fn waiting(&self) -> Result<Vec<Job>> {
        let db = self.db();
        let mut q = db.prepare(&format!("{JOB} WHERE w.state IN ('downloading', 'queued') ORDER BY w.state, w.place"))?;
        q.query_map([], job)?.collect()
    }

    pub fn history(&self) -> Result<Vec<Job>> {
        let db = self.db();
        let mut q = db.prepare(&format!(
            "{JOB} WHERE w.state IN ('done', 'error') ORDER BY w.finished_at DESC, w.ep_id DESC LIMIT 200"
        ))?;
        q.query_map([], job)?.collect()
    }

    pub fn setting(&self, key: &str) -> Option<String> {
        self.db().query_row("SELECT value FROM setting WHERE key = ?1", [key], |r| r.get(0)).ok()
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.db().execute("INSERT OR REPLACE INTO setting (key, value) VALUES (?1, ?2)", [key, value])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(id: u64) -> EpisodeItem {
        EpisodeItem { id, number: id as f64, sub: 1 }
    }

    #[test]
    fn queue_keeps_order_and_automatic_leaves_failed_alone() {
        let s = Store::open(Path::new(":memory:")).unwrap();
        let found = SearchResult { id: 7, title: "Goblin".into(), episodes_count: 2, thumbnail: None };
        s.save_found(&[found]).unwrap();
        s.enqueue(7, &[ep(2), ep(1)], false).unwrap();
        s.enqueue(7, &[ep(2)], false).unwrap();
        assert_eq!(s.next().unwrap().unwrap().ep_id, 2);
        s.finish(2, "error", "no", 0, 1).unwrap();
        s.cancel_queued(1).unwrap();
        s.enqueue(7, &[ep(1), ep(2)], true).unwrap();
        assert!(s.next().unwrap().is_none());
        s.enqueue(7, &[ep(2)], false).unwrap();
        assert_eq!(s.next().unwrap().unwrap().ep_id, 2);
        s.finish(2, "done", "", 5, 2).unwrap();
        s.enqueue(7, &[ep(2)], false).unwrap();
        assert!(s.next().unwrap().is_none());
        assert_eq!(s.cards(&[7]).unwrap()[0].downloaded, 1);
    }
}
