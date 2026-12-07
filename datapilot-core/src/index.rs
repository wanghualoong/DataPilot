//! `AppSupport/index.sqlite` — the Rust core's own index (not shared with the Swift app; safe to delete, rebuilt from
//! files). Holds what files can't answer fast: session list + titles, full-text search over messages, verified
//! question → SQL examples per dataset fingerprint, and dataset fingerprints (to recognise a re-imported report).
//! Memory *content* stays in Markdown topic files (user / project / agent dirs).
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;

pub struct Index { pub(crate) db: Mutex<Connection> }

const SCHEMA: &str = "
PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA busy_timeout=3000;
CREATE TABLE IF NOT EXISTS sessions(id TEXT PRIMARY KEY, title TEXT, created REAL, updated REAL, project_root TEXT, archived INTEGER DEFAULT 0);
CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(content, session_id UNINDEXED, msg_id UNINDEXED, tokenize='trigram');
CREATE TABLE IF NOT EXISTS qsql(id INTEGER PRIMARY KEY AUTOINCREMENT, dataset_fp TEXT, question TEXT, sql TEXT, verified INTEGER DEFAULT 0,
    uses INTEGER DEFAULT 0, session_id TEXT, created REAL, last_used REAL, UNIQUE(dataset_fp, question));
CREATE VIRTUAL TABLE IF NOT EXISTS qsql_fts USING fts5(question, pair_id UNINDEXED, tokenize='trigram');
CREATE TABLE IF NOT EXISTS datasets(fp TEXT PRIMARY KEY, name TEXT, columns_json TEXT, first_seen REAL, last_seen REAL, sessions TEXT);
CREATE TABLE IF NOT EXISTS mem(dir TEXT, file TEXT, name TEXT, description TEXT, kind TEXT, body TEXT, modified REAL, PRIMARY KEY(dir, file));
CREATE VIRTUAL TABLE IF NOT EXISTS mem_fts USING fts5(text, dir UNINDEXED, file UNINDEXED, tokenize='trigram');
CREATE TABLE IF NOT EXISTS worklog(id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT, project_root TEXT, ts REAL, kind TEXT, title TEXT, detail TEXT,
    hits INTEGER DEFAULT 0, last_hit REAL);
CREATE INDEX IF NOT EXISTS worklog_proj ON worklog(project_root, ts);
CREATE INDEX IF NOT EXISTS worklog_sess ON worklog(session_id);
CREATE VIRTUAL TABLE IF NOT EXISTS worklog_fts USING fts5(text, wid UNINDEXED, tokenize='trigram');
CREATE TABLE IF NOT EXISTS summaries(session_id TEXT PRIMARY KEY, project_root TEXT, title TEXT, updated REAL, oneline TEXT, body TEXT,
    hits INTEGER DEFAULT 0, last_hit REAL);
CREATE VIRTUAL TABLE IF NOT EXISTS summaries_fts USING fts5(text, session_id UNINDEXED, tokenize='trigram');
";

/// Which chats a cross-session lookup sees: one project's, the non-project ones, or all.
#[derive(Debug, Clone)]
pub enum Scope { Project(String), Plain, All }

impl Scope {
    pub fn of(project_root: Option<&Path>) -> Scope {
        match project_root { Some(p) => Scope::Project(p.to_string_lossy().to_string()), None => Scope::Plain }
    }
    /// SQL condition on `col` using parameters ?1 (all flag) and ?2 (project root or NULL).
    fn clause(&self, col: &str) -> String { format!("(?1 = 1 OR (?2 IS NULL AND {col} IS NULL) OR {col} = ?2)") }
    fn args(&self) -> (i64, Option<String>) {
        match self { Scope::All => (1, None), Scope::Plain => (0, None), Scope::Project(p) => (0, Some(p.clone())) }
    }
}

/// One cross-session search hit. `id`: work-log row id or message id (empty for a summary).
#[derive(Debug, Clone)]
pub struct Hit { pub kind: String, pub session: String, pub id: String, pub title: String, pub ts: f64, pub snippet: String, pub score: f64 }

/// 2-char words that say "an earlier chat" rather than what to look for.
const HISTORY_STOP: &[&str] = &["做到哪了", "做到哪", "到哪了", "是多少", "上一次", "上次", "之前", "刚才", "那个", "这个", "什么", "多少", "怎么",
                                 "我们", "一下", "以前", "当时", "的结果", "请问", "帮我", "看看", "查一下", "找一下"];

#[derive(Debug, Clone, PartialEq)]
pub struct Example { pub id: i64, pub question: String, pub sql: String, pub verified: bool }

/// FTS5 MATCH expression: quoted terms ≥ 3 chars; CJK runs split into 3-grams (trigram tokenizer needs ≥ 3 chars).
pub fn fts_query(text: &str) -> Option<String> {
    let mut terms: Vec<String> = vec![];
    for t in text.split(|c: char| c.is_whitespace() || (c.is_ascii_punctuation() && c != '_') || "，。、；：？！“”‘’（）【】《》—…".contains(c)) {
        let chars: Vec<char> = t.chars().collect();
        if chars.len() < 3 { continue; }
        let cjk = chars.iter().any(|c| ('\u{4e00}'..='\u{9fff}').contains(c));
        if cjk && chars.len() > 6 {
            let mut i = 0;
            while i + 3 <= chars.len() { terms.push(chars[i..i + 3].iter().collect()); i += 2; }
        } else { terms.push(t.to_string()); }
    }
    let mut seen = HashSet::new();
    terms.retain(|t| seen.insert(t.clone()));
    terms.truncate(24);
    if terms.is_empty() { return None; }
    Some(terms.iter().map(|t| format!("\"{}\"", t.replace('"', "\"\""))).collect::<Vec<_>>().join(" OR "))
}

/// Search terms of a query: `long` (≥ 3 chars, for the trigram FTS; CJK runs longer than 3 chars become overlapping
/// 3-grams) and `short` (2-char words, matched with LIKE as a fallback — the trigram index can't).
pub fn search_terms(text: &str) -> (Vec<String>, Vec<String>) {
    let (mut long, mut short): (Vec<String>, Vec<String>) = (vec![], vec![]);
    let is_cjk = |c: &char| ('\u{4e00}'..='\u{9fff}').contains(c);
    // words split at spaces / punctuation and where Chinese meets Latin letters or digits ("GMV口径" → "GMV", "口径")
    let mut words: Vec<String> = vec![];
    for t in text.split(|c: char| c.is_whitespace() || (c.is_ascii_punctuation() && c != '_') || "，。、；：？！“”‘’（）【】《》—…「」".contains(c)) {
        let mut cur = String::new();
        let mut prev: Option<bool> = None;
        for ch in t.chars() {
            let k = is_cjk(&ch);
            if prev.is_some_and(|p| p != k) && !cur.is_empty() { words.push(std::mem::take(&mut cur)); }
            cur.push(ch);
            prev = Some(k);
        }
        if !cur.is_empty() { words.push(cur); }
    }
    for t in words {
        let chars: Vec<char> = t.chars().collect();
        if chars.len() == 2 { short.push(t.to_lowercase()); continue; }
        if chars.len() < 3 { continue; }
        if chars.iter().any(is_cjk) && chars.len() > 3 { for w in chars.windows(3) { long.push(w.iter().collect()); } } else { long.push(t.to_lowercase()); }
    }
    let mut seen = HashSet::new();
    long.retain(|t| seen.insert(t.clone()));
    short.retain(|t| seen.insert(t.clone()));
    long.truncate(24);
    short.truncate(6);
    (long, short)
}

/// FTS5 expression over `terms`: all of them (AND) or any (OR).
pub fn fts_expr(terms: &[String], all: bool) -> Option<String> {
    if terms.is_empty() { return None; }
    Some(terms.iter().map(|t| format!("\"{}\"", t.replace('"', "\"\""))).collect::<Vec<_>>().join(if all { " AND " } else { " OR " }))
}

impl Index {
    /// Consistent copy of the index (SQLite online backup) at `dst`.
    pub fn snapshot_to(&self, dst: &Path) -> Result<(), String> {
        self.db.lock().unwrap().backup(rusqlite::DatabaseName::Main, dst, None).map_err(|e| format!("index.sqlite 快照失败：{e}"))
    }

    /// Replace the index with a backup copy (SQLite online restore).
    pub fn restore_from(&self, src: &Path) -> Result<(), String> {
        let mut db = self.db.lock().unwrap();
        db.restore(rusqlite::DatabaseName::Main, src, None::<fn(rusqlite::backup::Progress)>).map_err(|e| format!("index.sqlite 恢复失败：{e}"))?;
        db.execute_batch(SCHEMA).map_err(|e| e.to_string())
    }

    /// Merge a backup copy, best effort (the index can be rebuilt): new chats with their search text, saved
    /// question → SQL pairs, datasets. Existing rows are kept.
    pub fn merge_from(&self, src: &Path) {
        let db = self.db.lock().unwrap();
        if db.execute("ATTACH DATABASE ?1 AS b", [src.to_string_lossy().to_string()]).is_err() { return; }
        let ids: Vec<String> = match db.prepare("SELECT id FROM b.sessions WHERE id NOT IN (SELECT id FROM main.sessions)") {
            Ok(mut st) => { let v = st.query_map([], |r| r.get::<_, String>(0)).map(|m| m.flatten().collect()).unwrap_or_default(); v }
            Err(_) => vec![],
        };
        for id in &ids {
            let _ = db.execute("INSERT OR IGNORE INTO main.sessions(id, title, created, updated, project_root, archived) SELECT id, title, created, updated, project_root, archived FROM b.sessions WHERE id=?1", [id]);
            let _ = db.execute("INSERT INTO main.messages_fts(content, session_id, msg_id) SELECT content, session_id, msg_id FROM b.messages_fts WHERE session_id=?1", [id]);
            // work log + summary of that chat (older backups have no such tables: errors ignored)
            let _ = db.execute("INSERT OR IGNORE INTO main.summaries(session_id, project_root, title, updated, oneline, body) SELECT session_id, project_root, title, updated, oneline, body FROM b.summaries WHERE session_id=?1", [id]);
            let _ = db.execute("INSERT INTO main.summaries_fts(text, session_id) SELECT body, session_id FROM main.summaries WHERE session_id=?1 AND NOT EXISTS (SELECT 1 FROM main.summaries_fts WHERE session_id=?1)", [id]);
            if let Ok(mut st) = db.prepare("SELECT project_root, ts, kind, title, detail FROM b.worklog WHERE session_id=?1 ORDER BY id") {
                let rows: Vec<(Option<String>, f64, String, String, String)> = st.query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
                    .map(|m| m.flatten().collect()).unwrap_or_default();
                for (p, ts, k, t, d) in rows {
                    if db.execute("INSERT INTO main.worklog(session_id, project_root, ts, kind, title, detail) VALUES(?1,?2,?3,?4,?5,?6)", params![id, p, ts, k, t, d]).is_ok() {
                        let _ = db.execute("INSERT INTO main.worklog_fts(text, wid) VALUES(?1, ?2)", params![format!("{t}\n{d}"), db.last_insert_rowid()]);
                    }
                }
            }
        }
        let _ = db.execute("INSERT OR IGNORE INTO main.qsql(dataset_fp, question, sql, verified, uses, session_id, created, last_used)
                            SELECT dataset_fp, question, sql, verified, uses, session_id, created, last_used FROM b.qsql", []);
        let _ = db.execute("INSERT INTO main.qsql_fts(question, pair_id) SELECT question, id FROM main.qsql WHERE id NOT IN (SELECT pair_id FROM main.qsql_fts)", []);
        let _ = db.execute("INSERT OR IGNORE INTO main.datasets(fp, name, columns_json, first_seen, last_seen, sessions)
                            SELECT fp, name, columns_json, first_seen, last_seen, sessions FROM b.datasets", []);
        let _ = db.execute("DETACH DATABASE b", []);
    }

    pub fn open(path: &Path) -> Result<Index, String> {
        if let Some(p) = path.parent() { let _ = std::fs::create_dir_all(p); }
        let open = || -> rusqlite::Result<Connection> { let c = Connection::open(path)?; c.execute_batch(SCHEMA)?; Ok(c) };
        let conn = match open() {
            Ok(c) => c,
            Err(_) => { // corrupt index: it's only an index → start over
                let _ = std::fs::remove_file(path);
                open().map_err(|e| e.to_string())?
            }
        };
        Ok(Index { db: Mutex::new(conn) })
    }
    pub fn memory() -> Index {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(SCHEMA).unwrap();
        Index { db: Mutex::new(c) }
    }

    // ---------- sessions ----------
    pub fn upsert_session(&self, id: &str, project_root: Option<&str>) {
        let now = crate::text::now();
        let _ = self.db.lock().unwrap().execute(
            "INSERT INTO sessions(id, title, created, updated, project_root) VALUES(?1, '新会话', ?2, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET updated=excluded.updated", params![id, now, project_root]);
    }
    pub fn set_title(&self, id: &str, title: &str) {
        let _ = self.db.lock().unwrap().execute("UPDATE sessions SET title=?1 WHERE id=?2", params![title, id]);
    }
    pub fn delete_session(&self, id: &str) {
        let db = self.db.lock().unwrap();
        let _ = db.execute("DELETE FROM sessions WHERE id=?1", [id]);
        let _ = db.execute("DELETE FROM messages_fts WHERE session_id=?1", [id]);
        let _ = db.execute("DELETE FROM worklog_fts WHERE wid IN (SELECT id FROM worklog WHERE session_id=?1)", [id]);
        let _ = db.execute("DELETE FROM worklog WHERE session_id=?1", [id]);
        let _ = db.execute("DELETE FROM summaries WHERE session_id=?1", [id]);
        let _ = db.execute("DELETE FROM summaries_fts WHERE session_id=?1", [id]);
    }
    pub fn title(&self, id: &str) -> Option<String> {
        self.db.lock().unwrap().query_row("SELECT title FROM sessions WHERE id=?1", [id], |r| r.get(0)).optional().ok().flatten()
    }
    pub fn touch(&self, id: &str) {
        let _ = self.db.lock().unwrap().execute("UPDATE sessions SET updated=?1 WHERE id=?2", params![crate::text::now(), id]);
    }
    pub fn list_sessions(&self, project_root: Option<&str>, limit: usize) -> Vec<Value> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare("SELECT id, title, created, updated, project_root FROM sessions WHERE archived=0 AND
                                 (?1 IS NULL OR project_root=?1) ORDER BY updated DESC LIMIT ?2").unwrap();
        st.query_map(params![project_root, limit as i64], |r| Ok(json!({"id": r.get::<_, String>(0)?, "title": r.get::<_, Option<String>>(1)?,
            "created": r.get::<_, f64>(2)?, "updated": r.get::<_, f64>(3)?, "project_root": r.get::<_, Option<String>>(4)?})))
            .map(|it| it.flatten().collect()).unwrap_or_default()
    }

    // ---------- messages ----------
    pub fn index_message(&self, session: &str, msg_id: &str, content: &str) {
        if content.trim().is_empty() { return; }
        let _ = self.db.lock().unwrap().execute("INSERT INTO messages_fts(content, session_id, msg_id) VALUES(?1, ?2, ?3)",
                                                params![crate::text::prefix(content, 4000), session, msg_id]);
    }
    /// (session id, title, snippet)
    pub fn search_messages(&self, q: &str, exclude_session: &str, limit: usize) -> Vec<(String, String, String)> {
        let Some(fq) = fts_query(q) else { return vec![] };
        let db = self.db.lock().unwrap();
        let Ok(mut st) = db.prepare("SELECT f.session_id, COALESCE(s.title, f.session_id), snippet(messages_fts, 0, '[', ']', '…', 16)
                                     FROM messages_fts f LEFT JOIN sessions s ON s.id=f.session_id
                                     WHERE messages_fts MATCH ?1 AND f.session_id != ?2 ORDER BY rank LIMIT ?3") else { return vec![] };
        st.query_map(params![fq, exclude_session, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map(|it| it.flatten().collect()).unwrap_or_default()
    }
    pub fn message_count(&self) -> i64 {
        self.db.lock().unwrap().query_row("SELECT count(*) FROM messages_fts", [], |r| r.get(0)).unwrap_or(0)
    }

    // ---------- verified question → SQL ----------
    pub fn save_qsql(&self, fp: &str, question: &str, sql: &str, session: &str) -> Option<i64> {
        let now = crate::text::now();
        let db = self.db.lock().unwrap();
        if let Some(id) = db.query_row("SELECT id FROM qsql WHERE dataset_fp=?1 AND question=?2", params![fp, question], |r| r.get::<_, i64>(0)).optional().ok().flatten() {
            let _ = db.execute("UPDATE qsql SET sql=?1, last_used=?2, session_id=?3 WHERE id=?4", params![sql, now, session, id]);
            return Some(id);
        }
        db.execute("INSERT INTO qsql(dataset_fp, question, sql, session_id, created, last_used) VALUES(?1,?2,?3,?4,?5,?5)",
                   params![fp, question, sql, session, now]).ok()?;
        let id = db.last_insert_rowid();
        let _ = db.execute("INSERT INTO qsql_fts(question, pair_id) VALUES(?1, ?2)", params![question, id]);
        Some(id)
    }
    pub fn verify_qsql(&self, ids: &[i64], verified: bool) {
        let db = self.db.lock().unwrap();
        for id in ids { let _ = db.execute("UPDATE qsql SET verified=?1 WHERE id=?2", params![verified as i64, id]); }
    }
    pub fn delete_qsql(&self, id: i64) {
        let db = self.db.lock().unwrap();
        let _ = db.execute("DELETE FROM qsql_fts WHERE pair_id=?1", [id]);
        let _ = db.execute("DELETE FROM qsql WHERE id=?1", [id]);
    }
    /// Verified examples for these dataset fingerprints, most similar question first (FTS, then bigram fallback).
    pub fn search_qsql(&self, question: &str, fps: &[String], exclude_session: &str, k: usize) -> Vec<Example> {
        if fps.is_empty() { return vec![]; }
        let db = self.db.lock().unwrap();
        let fp_set: HashSet<&String> = fps.iter().collect();
        let row = |r: &rusqlite::Row| -> rusqlite::Result<(Example, String)> {
            let sess: Option<String> = r.get(5)?;
            Ok((Example { id: r.get(0)?, question: r.get(1)?, sql: r.get(2)?, verified: r.get::<_, i64>(3)? > 0 },
                if sess.as_deref() == Some(exclude_session) { String::new() } else { r.get(4)? }))
        };
        let mut out: Vec<Example> = vec![];
        if let Some(fq) = fts_query(question) {
            if let Ok(mut st) = db.prepare("SELECT q.id, q.question, q.sql, q.verified, q.dataset_fp, q.session_id FROM qsql_fts f JOIN qsql q ON q.id=f.pair_id
                                            WHERE qsql_fts MATCH ?1 AND q.verified=1 ORDER BY rank LIMIT 50") {
                out = st.query_map([fq], row).map(|it| it.flatten().filter(|(_, fp)| fp_set.contains(fp)).map(|x| x.0).collect()).unwrap_or_default();
            }
        }
        if out.len() < k {
            let qg = crate::memory::bigrams(question);
            let ph = fps.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            if let Ok(mut st) = db.prepare(&format!("SELECT id, question, sql, verified, dataset_fp, session_id FROM qsql WHERE verified=1 AND dataset_fp IN ({ph}) ORDER BY last_used DESC LIMIT 300")) {
                let mut extra: Vec<(f64, Example)> = st.query_map(rusqlite::params_from_iter(fps.iter()), row)
                    .map(|it| it.flatten().filter(|(_, fp)| !fp.is_empty()).map(|(e, _)| (crate::memory::overlap(&qg, &crate::memory::bigrams(&e.question)), e)).collect()).unwrap_or_default();
                extra.retain(|(s, e)| *s >= 0.3 && !out.iter().any(|o| o.id == e.id));
                extra.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                out.extend(extra.into_iter().map(|x| x.1));
            }
        }
        out.truncate(k);
        out
    }
    pub fn list_qsql(&self, limit: usize) -> Vec<Value> {
        let db = self.db.lock().unwrap();
        let mut st = db.prepare("SELECT id, dataset_fp, question, sql, verified, last_used FROM qsql ORDER BY last_used DESC LIMIT ?1").unwrap();
        st.query_map([limit as i64], |r| Ok(json!({"id": r.get::<_, i64>(0)?, "dataset_fp": r.get::<_, String>(1)?, "question": r.get::<_, String>(2)?,
            "sql": r.get::<_, String>(3)?, "verified": r.get::<_, i64>(4)? > 0, "last_used": r.get::<_, f64>(5)?})))
            .map(|it| it.flatten().collect()).unwrap_or_default()
    }

    pub fn update_qsql(&self, id: i64, question: &str, sql: &str, verified: bool) {
        let db = self.db.lock().unwrap();
        let _ = db.execute("UPDATE qsql SET question=?1, sql=?2, verified=?3 WHERE id=?4", params![question, sql, verified as i64, id]);
        let _ = db.execute("UPDATE qsql_fts SET question=?1 WHERE pair_id=?2", params![question, id]);
    }
    pub fn qsql_count(&self) -> i64 { self.db.lock().unwrap().query_row("SELECT count(*) FROM qsql", [], |r| r.get(0)).unwrap_or(0) }

    /// Datasets for the memory panel: fingerprint, name, column count, sessions seen, Q-SQL examples.
    pub fn list_datasets(&self, limit: usize) -> Vec<Value> {
        let db = self.db.lock().unwrap();
        let Ok(mut st) = db.prepare("SELECT d.fp, d.name, d.columns_json, d.sessions, d.last_seen, (SELECT count(*) FROM qsql q WHERE q.dataset_fp=d.fp)
                                     FROM datasets d ORDER BY d.last_seen DESC LIMIT ?1") else { return vec![] };
        st.query_map([limit as i64], |r| {
            let cols: Vec<String> = serde_json::from_str(&r.get::<_, Option<String>>(2)?.unwrap_or_default()).unwrap_or_default();
            let sess = r.get::<_, Option<String>>(3)?.unwrap_or_default();
            Ok(json!({"fp": r.get::<_, String>(0)?, "name": r.get::<_, Option<String>>(1)?, "columns": cols.len(),
                      "sessions": sess.split(',').filter(|x| !x.is_empty()).count(), "last_seen": r.get::<_, Option<f64>>(4)?.unwrap_or(0.0),
                      "qsql": r.get::<_, i64>(5)?}))
        }).map(|it| it.flatten().collect()).unwrap_or_default()
    }
    pub fn rename_dataset(&self, fp: &str, name: &str) {
        let _ = self.db.lock().unwrap().execute("UPDATE datasets SET name=?1 WHERE fp=?2", params![name, fp]);
    }
    /// Forget a dataset and its Q-SQL examples (DuckDB tables are not touched).
    pub fn delete_dataset(&self, fp: &str) {
        let db = self.db.lock().unwrap();
        let _ = db.execute("DELETE FROM qsql_fts WHERE pair_id IN (SELECT id FROM qsql WHERE dataset_fp=?1)", [fp]);
        let _ = db.execute("DELETE FROM qsql WHERE dataset_fp=?1", [fp]);
        let _ = db.execute("DELETE FROM datasets WHERE fp=?1", [fp]);
    }

    /// One-time import of the Swift app's Q-SQL pairs and dataset fingerprints (app.sqlite) so switching cores keeps
    /// the learned examples. Guarded by `PRAGMA user_version`; returns (qsql, datasets) imported.
    pub fn import_legacy(&self, app_db: &Path) -> (usize, usize) {
        let db = self.db.lock().unwrap();
        let ver: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap_or(0);
        if ver >= 1 { return (0, 0); }
        let _ = db.execute_batch("PRAGMA user_version=1");
        let Ok(src) = Connection::open_with_flags(app_db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else { return (0, 0) };
        let (mut nq, mut nd) = (0, 0);
        if let Ok(mut st) = src.prepare("SELECT dataset_fp, question, sql, verified, uses, created, last_used FROM qsql_pairs") {
            let rows: Vec<(String, String, String, i64, i64, f64, f64)> = st.query_map([], |r| Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(), r.get::<_, Option<String>>(1)?.unwrap_or_default(), r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                r.get::<_, Option<i64>>(3)?.unwrap_or(0), r.get::<_, Option<i64>>(4)?.unwrap_or(0), r.get::<_, Option<f64>>(5)?.unwrap_or(0.0), r.get::<_, Option<f64>>(6)?.unwrap_or(0.0))))
                .map(|it| it.flatten().collect()).unwrap_or_default();
            for (fp, q, sql, v, uses, c, lu) in rows {
                if fp.is_empty() || q.is_empty() || sql.is_empty() { continue; }
                if db.execute("INSERT OR IGNORE INTO qsql(dataset_fp, question, sql, verified, uses, session_id, created, last_used) VALUES(?1,?2,?3,?4,?5,'',?6,?7)",
                              params![fp, q, sql, v, uses, c, lu]).unwrap_or(0) > 0 {
                    let _ = db.execute("INSERT INTO qsql_fts(question, pair_id) VALUES(?1, ?2)", params![q, db.last_insert_rowid()]);
                    nq += 1;
                }
            }
        }
        if let Ok(mut st) = src.prepare("SELECT fp, name, columns_json, first_seen, last_seen, session_ids FROM datasets") {
            let rows: Vec<(String, Option<String>, Option<String>, f64, f64, Option<String>)> = st.query_map([], |r| Ok((
                r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, Option<f64>>(3)?.unwrap_or(0.0), r.get::<_, Option<f64>>(4)?.unwrap_or(0.0), r.get(5)?)))
                .map(|it| it.flatten().collect()).unwrap_or_default();
            for (fp, name, cols, f, l, sess) in rows {
                nd += db.execute("INSERT OR IGNORE INTO datasets(fp, name, columns_json, first_seen, last_seen, sessions) VALUES(?1,?2,?3,?4,?5,?6)",
                                 params![fp, name, cols, f, l, sess]).unwrap_or(0);
            }
        }
        (nq, nd)
    }

    // ---------- cross-session: work log, chat summaries, memory search ----------
    /// One line of the work log (written from tool results, no model call).
    pub fn worklog_add(&self, session: &str, project_root: Option<&str>, kind: &str, title: &str, detail: &str) {
        let db = self.db.lock().unwrap();
        if db.execute("INSERT INTO worklog(session_id, project_root, ts, kind, title, detail) VALUES(?1,?2,?3,?4,?5,?6)",
                      params![session, project_root, crate::text::now(), kind, title, detail]).is_ok() {
            let _ = db.execute("INSERT INTO worklog_fts(text, wid) VALUES(?1, ?2)", params![format!("{title}\n{detail}"), db.last_insert_rowid()]);
        }
    }
    /// Newest work-log lines: (id, session, ts, kind, title), optionally of one session / excluding one.
    pub fn worklog_recent(&self, scope: &Scope, session: Option<&str>, exclude: &str, limit: usize) -> Vec<(i64, String, f64, String, String)> {
        let db = self.db.lock().unwrap();
        let sql = format!("SELECT id, session_id, ts, kind, title FROM worklog WHERE {} AND (?3 IS NULL OR session_id=?3) AND session_id != ?4
                           ORDER BY ts DESC, id DESC LIMIT ?5", scope.clause("project_root"));
        let Ok(mut st) = db.prepare(&sql) else { return vec![] };
        let (a, b) = scope.args();
        st.query_map(params![a, b, session, exclude, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .map(|m| m.flatten().collect()).unwrap_or_default()
    }
    pub fn worklog_get(&self, id: i64) -> Option<(String, f64, String, String, String)> {
        let db = self.db.lock().unwrap();
        let _ = db.execute("UPDATE worklog SET hits=hits+1, last_hit=?1 WHERE id=?2", params![crate::text::now(), id]);
        db.query_row("SELECT session_id, ts, kind, title, detail FROM worklog WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))).ok()
    }
    /// Replace a chat's summary (one row per session, rewritten after each turn).
    pub fn summary_set(&self, session: &str, project_root: Option<&str>, title: &str, oneline: &str, body: &str) {
        let db = self.db.lock().unwrap();
        let _ = db.execute("INSERT INTO summaries(session_id, project_root, title, updated, oneline, body) VALUES(?1,?2,?3,?4,?5,?6)
                            ON CONFLICT(session_id) DO UPDATE SET project_root=excluded.project_root, title=excluded.title, updated=excluded.updated,
                            oneline=excluded.oneline, body=excluded.body", params![session, project_root, title, crate::text::now(), oneline, body]);
        let _ = db.execute("DELETE FROM summaries_fts WHERE session_id=?1", [session]);
        let _ = db.execute("INSERT INTO summaries_fts(text, session_id) VALUES(?1, ?2)", params![format!("{title}\n{body}"), session]);
    }
    /// Newest chat summaries: (session, title, updated, oneline).
    pub fn summaries_recent(&self, scope: &Scope, exclude: &str, limit: usize) -> Vec<(String, String, f64, String)> {
        let db = self.db.lock().unwrap();
        let sql = format!("SELECT session_id, COALESCE(title, ''), updated, COALESCE(oneline, '') FROM summaries WHERE {} AND session_id != ?3
                           ORDER BY updated DESC LIMIT ?4", scope.clause("project_root"));
        let Ok(mut st) = db.prepare(&sql) else { return vec![] };
        let (a, b) = scope.args();
        st.query_map(params![a, b, exclude, limit as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map(|m| m.flatten().collect()).unwrap_or_default()
    }
    /// (title, updated, body) of a chat's summary; counts as a use.
    pub fn summary_get(&self, session: &str) -> Option<(String, f64, String)> {
        let db = self.db.lock().unwrap();
        let _ = db.execute("UPDATE summaries SET hits=hits+1, last_hit=?1 WHERE session_id=?2", params![crate::text::now(), session]);
        db.query_row("SELECT COALESCE(title, ''), updated, COALESCE(body, '') FROM summaries WHERE session_id=?1", [session], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok()
    }
    pub fn session_project(&self, id: &str) -> Option<Option<String>> {
        self.db.lock().unwrap().query_row("SELECT project_root FROM sessions WHERE id=?1", [id], |r| r.get(0)).optional().ok().flatten()
    }

    /// Past chats matching `q`, three sources (chat summaries, work log, messages) merged by relevance × recency × use.
    /// Cascade: all terms (AND) → any term (OR); when the query has only 2-char words (the trigram index can't), LIKE.
    pub fn history_search(&self, q: &str, scope: &Scope, exclude: &str, limit: usize) -> Vec<Hit> {
        let mut q = q.to_string();
        for w in HISTORY_STOP { q = q.replace(w, " "); }
        let (long, short) = search_terms(&q);
        if long.is_empty() && short.is_empty() { return vec![]; }
        let now = crate::text::now();
        let db = self.db.lock().unwrap();
        let (a, b) = scope.args();
        let mut hits: Vec<Hit> = vec![];
        let passes: &[bool] = if long.len() >= 2 { &[true, false] } else { &[true] };
        for &all in passes {
            let fq = fts_expr(&long, all);
            let likes: &[String] = if fq.is_some() { &[] } else { &short };
            // (kind, fts table, text col, select of id/title/ts/uses, from/join, scope column, recency column)
            let srcs = [
                ("summary", "summaries_fts", "f.text", "s.session_id, '', COALESCE(s.title,''), s.updated, s.hits",
                 "summaries_fts f JOIN summaries s ON s.session_id=f.session_id", "s.project_root", "s.session_id", "s.updated"),
                ("log", "worklog_fts", "f.text", "w.session_id, CAST(w.id AS TEXT), COALESCE(x.title, w.session_id), w.ts, w.hits",
                 "worklog_fts f JOIN worklog w ON w.id=f.wid LEFT JOIN sessions x ON x.id=w.session_id", "w.project_root", "w.session_id", "w.ts"),
                ("message", "messages_fts", "f.content", "f.session_id, f.msg_id, COALESCE(x.title, f.session_id), COALESCE(x.updated, 0), 0",
                 "messages_fts f LEFT JOIN sessions x ON x.id=f.session_id", "x.project_root", "f.session_id", "COALESCE(x.updated, 0)"),
            ];
            for (kind, tbl, col, sel, from, scol, sid, rec) in srcs {
                let (snip, cond, order) = match &fq {
                    Some(_) => (format!("snippet({tbl}, 0, '[', ']', '…', 20)"), format!("{tbl} MATCH ?4"), format!("bm25({tbl})")),
                    None => (format!("substr({col}, 1, 160)"), "?4 IS NULL".to_string(), format!("-{rec}")),
                };
                let like: String = likes.iter().enumerate().map(|(i, _)| format!(" AND {col} LIKE ?{}", 5 + i)).collect();
                let sql = format!("SELECT {sel}, {snip} FROM {from} WHERE {} AND {sid} != ?3 AND {cond}{like} ORDER BY {order} LIMIT 30", scope.clause(scol));
                let Ok(mut st) = db.prepare(&sql) else { continue };
                let mut ps: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(a), Box::new(b.clone()), Box::new(exclude.to_string()), Box::new(fq.clone())];
                for s in likes { ps.push(Box::new(format!("%{s}%"))); }
                let rows: Vec<(String, String, String, f64, i64, String)> = st.query_map(rusqlite::params_from_iter(ps.iter().map(|p| p.as_ref())),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))).map(|m| m.flatten().collect()).unwrap_or_default();
                let n = rows.len().max(1) as f64;
                for (i, (session, id, title, ts, uses, snippet)) in rows.into_iter().enumerate() {
                    let rel = 1.0 - i as f64 / n * 0.5;                                   // position within the source
                    let age = ((now - ts) / 86400.0).max(0.0);
                    let w = match kind { "summary" => 1.5, "log" => 1.25, _ => 1.0 };
                    let score = w * rel * (0.5 + 0.5 / (1.0 + age / 30.0)) * (1.0 + 0.2 * (1.0 + uses.max(0) as f64).ln());
                    hits.push(Hit { kind: kind.into(), session, id, title, ts, snippet: snippet.replace('\n', " "), score });
                }
            }
            if !hits.is_empty() { break; }
        }
        hits.sort_by(|x, y| y.score.partial_cmp(&x.score).unwrap_or(std::cmp::Ordering::Equal));
        // at most two raw-message hits per chat
        let mut per: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        hits.retain(|h| h.kind != "message" || { let c = per.entry(h.session.clone()).or_default(); *c += 1; *c <= 2 });
        hits.truncate(limit);
        hits
    }
    /// A raw message with up to `around` messages before and after it (same chat): (msg id, text).
    pub fn message_window(&self, session: &str, msg_id: &str, around: i64) -> Vec<(String, String)> {
        let db = self.db.lock().unwrap();
        let Ok(rid) = db.query_row("SELECT rowid FROM messages_fts WHERE session_id=?1 AND msg_id=?2", params![session, msg_id], |r| r.get::<_, i64>(0)) else { return vec![] };
        let Ok(mut st) = db.prepare("SELECT msg_id, content FROM messages_fts WHERE session_id=?1 AND rowid BETWEEN ?2 AND ?3 ORDER BY rowid") else { return vec![] };
        st.query_map(params![session, rid - around, rid + around], |r| Ok((r.get(0)?, r.get(1)?))).map(|m| m.flatten().collect()).unwrap_or_default()
    }
    /// First messages of a chat (for a chat without a summary).
    pub fn session_messages(&self, session: &str, limit: usize) -> Vec<String> {
        let db = self.db.lock().unwrap();
        let Ok(mut st) = db.prepare("SELECT content FROM messages_fts WHERE session_id=?1 ORDER BY rowid LIMIT ?2") else { return vec![] };
        st.query_map(params![session, limit as i64], |r| r.get(0)).map(|m| m.flatten().collect()).unwrap_or_default()
    }

    /// Bring the memory table up to date with the topic files in `dir` (by mtime; vanished files removed). Cheap: one
    /// read_dir + stat per file, a file is read only when it changed.
    pub fn mem_sync(&self, dir: &Path) {
        let key = dir.to_string_lossy().to_string();
        let mut files: Vec<(String, f64)> = vec![];
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let Some(f) = e.file_name().to_str().map(String::from) else { continue };
            if !f.ends_with(".md") || f == "MEMORY.md" || f.starts_with('.') { continue; }
            let m = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs_f64()).unwrap_or(0.0);
            files.push((f, m));
        }
        let db = self.db.lock().unwrap();
        let known: std::collections::HashMap<String, f64> = db.prepare("SELECT file, modified FROM mem WHERE dir=?1").ok()
            .map(|mut st| st.query_map([&key], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))).map(|m| m.flatten().collect()).unwrap_or_default())
            .unwrap_or_default();
        let present: HashSet<&str> = files.iter().map(|(f, _)| f.as_str()).collect();
        for f in known.keys().filter(|f| !present.contains(f.as_str())) {
            let _ = db.execute("DELETE FROM mem WHERE dir=?1 AND file=?2", params![key, f]);
            let _ = db.execute("DELETE FROM mem_fts WHERE dir=?1 AND file=?2", params![key, f]);
        }
        for (f, m) in &files {
            if known.get(f).is_some_and(|k| (k - m).abs() < 1e-6) { continue; }
            let Ok(text) = std::fs::read_to_string(dir.join(f)) else { continue };
            let t = crate::memory::parse(&text, f, *m).unwrap_or(crate::memory::Topic { file: f.clone(), name: f.trim_end_matches(".md").into(),
                description: crate::text::prefix(&text, 80), kind: "project".into(), body: text.clone(), modified: *m, ..Default::default() });
            let _ = db.execute("INSERT OR REPLACE INTO mem(dir, file, name, description, kind, body, modified) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                               params![key, f, t.name, t.description, t.kind, t.body, m]);
            let _ = db.execute("DELETE FROM mem_fts WHERE dir=?1 AND file=?2", params![key, f]);
            let _ = db.execute("INSERT INTO mem_fts(text, dir, file) VALUES(?1,?2,?3)", params![format!("{}\n{}\n{}", t.name, t.description, t.body), key, f]);
        }
    }
    /// Topics of `dir` matching `q` (AND → OR → 2-char LIKE), best first, plus how many topics the folder has.
    pub fn mem_search(&self, dir: &Path, q: &str, limit: usize) -> Vec<crate::memory::Topic> {
        let key = dir.to_string_lossy().to_string();
        let (long, short) = search_terms(q);
        let db = self.db.lock().unwrap();
        let row = |r: &rusqlite::Row| -> rusqlite::Result<crate::memory::Topic> {
            Ok(crate::memory::Topic { file: r.get(0)?, name: r.get(1)?, description: r.get(2)?, kind: r.get(3)?, body: r.get(4)?, modified: r.get(5)?, ..Default::default() })
        };
        let mut out: Vec<crate::memory::Topic> = vec![];
        let mut seen: HashSet<String> = HashSet::new();
        for all in [true, false] {
            let Some(fq) = fts_expr(&long, all) else { break };
            if let Ok(mut st) = db.prepare("SELECT m.file, m.name, m.description, m.kind, m.body, m.modified FROM mem_fts f JOIN mem m ON m.dir=f.dir AND m.file=f.file
                                            WHERE f.dir=?1 AND mem_fts MATCH ?2 ORDER BY bm25(mem_fts) LIMIT ?3") {
                for t in st.query_map(params![key, fq, limit as i64], row).map(|m| m.flatten().collect::<Vec<_>>()).unwrap_or_default() {
                    if seen.insert(t.file.clone()) { out.push(t); }
                }
            }
            if out.len() >= limit || long.len() < 2 { break; }
        }
        for s in &short {
            if out.len() >= limit { break; }
            if let Ok(mut st) = db.prepare("SELECT m.file, m.name, m.description, m.kind, m.body, m.modified FROM mem_fts f JOIN mem m ON m.dir=f.dir AND m.file=f.file
                                            WHERE f.dir=?1 AND f.text LIKE ?2 ORDER BY m.modified DESC LIMIT ?3") {
                for t in st.query_map(params![key, format!("%{s}%"), limit as i64], row).map(|m| m.flatten().collect::<Vec<_>>()).unwrap_or_default() {
                    if seen.insert(t.file.clone()) { out.push(t); }
                }
            }
        }
        out.truncate(limit);
        out
    }
    /// Newest topics of `dir` from the table.
    pub fn mem_recent(&self, dir: &Path, limit: usize) -> Vec<crate::memory::Topic> {
        let db = self.db.lock().unwrap();
        let Ok(mut st) = db.prepare("SELECT file, name, description, kind, body, modified FROM mem WHERE dir=?1 ORDER BY modified DESC LIMIT ?2") else { return vec![] };
        st.query_map(params![dir.to_string_lossy().to_string(), limit as i64], |r| Ok(crate::memory::Topic { file: r.get(0)?, name: r.get(1)?,
            description: r.get(2)?, kind: r.get(3)?, body: r.get(4)?, modified: r.get(5)?, ..Default::default() })).map(|m| m.flatten().collect()).unwrap_or_default()
    }
    pub fn mem_count(&self, dir: &Path) -> usize {
        self.db.lock().unwrap().query_row("SELECT count(*) FROM mem WHERE dir=?1", [dir.to_string_lossy().to_string()], |r| r.get::<_, i64>(0)).unwrap_or(0) as usize
    }

    // ---------- dataset fingerprints ----------
    /// Registers a table's schema fingerprint. Returns fingerprints of the same dataset family seen in *other*
    /// sessions (exact match, or column-set Jaccard ≥ 0.7) — their verified examples apply here too.
    pub fn register_dataset(&self, fp: &str, name: &str, columns: &[String], session: &str) -> Vec<String> {
        let now = crate::text::now();
        let db = self.db.lock().unwrap();
        let mine: HashSet<&str> = columns.iter().map(|s| s.as_str()).collect();
        let mut family = vec![];
        if let Ok(mut st) = db.prepare("SELECT fp, columns_json, sessions FROM datasets") {
            let rows: Vec<(String, String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, Option<String>>(2)?.unwrap_or_default())))
                .map(|it| it.flatten().collect()).unwrap_or_default();
            for (f, cj, sess) in rows {
                let other_session = sess.split(',').any(|s| !s.is_empty() && s != session);
                if f == fp { if other_session { family.push(f); } continue; }
                let theirs: HashSet<String> = serde_json::from_str::<Vec<String>>(&cj).unwrap_or_default().into_iter().collect();
                let inter = mine.iter().filter(|c| theirs.contains(**c)).count();
                let uni = mine.len() + theirs.len() - inter;
                if uni > 0 && inter as f64 / uni as f64 >= 0.7 { family.push(f); }
            }
        }
        let sessions: Option<String> = db.query_row("SELECT sessions FROM datasets WHERE fp=?1", [fp], |r| r.get(0)).optional().ok().flatten().flatten();
        match sessions {
            Some(s) => {
                let mut set: Vec<String> = s.split(',').filter(|x| !x.is_empty()).map(String::from).collect();
                if !set.iter().any(|x| x == session) { set.push(session.to_string()); }
                let _ = db.execute("UPDATE datasets SET last_seen=?1, sessions=?2, name=?3 WHERE fp=?4", params![now, set.join(","), name, fp]);
            }
            None => {
                let _ = db.execute("INSERT INTO datasets(fp, name, columns_json, first_seen, last_seen, sessions) VALUES(?1,?2,?3,?4,?4,?5)",
                                   params![fp, name, serde_json::to_string(columns).unwrap(), now, session]);
            }
        }
        family
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn index_roundtrip() {
        let ix = Index::memory();
        ix.upsert_session("s1", None);
        ix.upsert_session("s2", None);
        ix.set_title("s1", "销售分析");
        ix.index_message("s1", "m1", "各大区已支付订单的销售额是多少");
        let hits = ix.search_messages("已支付订单销售额", "s2", 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].1, "销售分析");
        assert!(ix.search_messages("已支付订单", "s1", 5).is_empty());

        let cols: Vec<String> = ["customer_id", "大区", "等级"].iter().map(|s| s.to_string()).collect();
        assert!(ix.register_dataset("fpA", "customers", &cols, "s1").is_empty());
        assert_eq!(ix.register_dataset("fpA", "customers", &cols, "s2"), vec!["fpA"]);
        let cols2: Vec<String> = ["customer_id", "大区", "等级", "备注"].iter().map(|s| s.to_string()).collect();
        assert_eq!(ix.register_dataset("fpB", "customers2", &cols2, "s3"), vec!["fpA"]);

        let id = ix.save_qsql("fpA", "各大区的客户数", "SELECT 大区, count(*) FROM customers GROUP BY 1", "s1").unwrap();
        assert!(ix.search_qsql("每个大区有多少客户", &["fpA".into()], "s9", 3).is_empty()); // not verified yet
        ix.verify_qsql(&[id], true);
        let ex = ix.search_qsql("每个大区有多少客户数", &["fpA".into()], "s9", 3);
        assert_eq!(ex.len(), 1);
        assert!(ix.search_qsql("每个大区有多少客户数", &["fpA".into()], "s1", 3).is_empty()); // own session excluded
        assert!(ix.search_qsql("每个大区有多少客户数", &["fpZ".into()], "s9", 3).is_empty());
        assert_eq!(ix.list_sessions(None, 10).len(), 2);

        ix.update_qsql(id, "大区客户数", "SELECT 1", false);
        assert!(ix.search_qsql("每个大区有多少客户数", &["fpA".into()], "s9", 3).is_empty());
        let ds = ix.list_datasets(10);
        assert_eq!(ds.len(), 2);
        assert_eq!(ds.iter().find(|d| d["fp"] == "fpA").unwrap()["qsql"], 1);
        ix.rename_dataset("fpA", "客户表");
        ix.delete_dataset("fpA");
        assert_eq!(ix.qsql_count(), 0);
        assert_eq!(ix.list_datasets(10).len(), 1);
    }

    #[test]
    fn cross_session_search() {
        let ix = Index::memory();
        let (pa, pb) = (Some("/p/a"), Some("/p/b"));
        for (s, p, t) in [("a1", pa, "GMV 月度分析"), ("a2", pa, "客户分层"), ("b1", pb, "库存周转"), ("n1", None, "随便聊聊")] {
            ix.upsert_session(s, p); ix.set_title(s, t);
        }
        ix.worklog_add("a1", pa, "sql", "已支付订单 GMV 按月汇总", "2026-10 GMV 1234.5 万");
        ix.worklog_add("b1", pb, "sql", "库存 GMV 对比", "GMV 999");
        ix.summary_set("a1", pa, "GMV 月度分析", "10 月 GMV 1234.5 万", "结论：10 月 GMV 1234.5 万，环比 +8%");
        ix.index_message("a2", "m1", "华东大区的客户分层结果");
        ix.index_message("n1", "m1", "GMV 是什么意思");
        let sa = Scope::Project("/p/a".into());
        // project scope: only project A's chats, current chat excluded
        let h = ix.history_search("之前算的 GMV 是多少", &sa, "a9", 10);
        assert!(!h.is_empty() && h.iter().all(|x| x.session == "a1"), "{h:?}");
        assert_eq!(h[0].kind, "summary");
        assert!(ix.history_search("GMV", &sa, "a1", 10).is_empty());
        // plain chats see only plain chats; All sees everything
        assert!(ix.history_search("GMV", &Scope::Plain, "x", 10).iter().all(|x| x.session == "n1"));
        let all: HashSet<String> = ix.history_search("GMV", &Scope::All, "x", 20).into_iter().map(|x| x.session).collect();
        assert!(all.contains("a1") && all.contains("b1") && all.contains("n1"));
        // AND first; OR when nothing matches all words; 2-char words via LIKE
        assert_eq!(ix.history_search("客户分层 华东大区", &sa, "x", 10)[0].session, "a2");
        assert_eq!(ix.history_search("客户分层 不存在的词汇", &sa, "x", 10)[0].session, "a2");
        assert_eq!(ix.history_search("华东", &sa, "x", 10).first().map(|x| x.session.as_str()), Some("a2"));
        // recent lists, get + use counts, message window
        assert_eq!(ix.summaries_recent(&sa, "x", 5).len(), 1);
        assert_eq!(ix.worklog_recent(&sa, None, "x", 5).len(), 1);
        let wid = ix.worklog_recent(&sa, None, "x", 5)[0].0;
        assert!(ix.worklog_get(wid).unwrap().3.contains("GMV"));
        assert!(ix.summary_get("a1").unwrap().2.contains("环比"));
        assert_eq!(ix.message_window("a2", "m1", 2).len(), 1);
        assert_eq!(ix.session_project("a1"), Some(Some("/p/a".into())));
        ix.delete_session("a1");
        assert!(ix.summaries_recent(&sa, "x", 5).is_empty() && ix.worklog_recent(&sa, None, "x", 5).is_empty());
    }

    #[test]
    fn memory_table_scales() {
        let d = std::env::temp_dir().join(format!("dp-memtab-{}", crate::text::short_id(6)));
        crate::memory::write(&d, "规则0", "华东大区退货率按签收日统计", "project", "退货率 = 退货单 / 签收单", None).unwrap();
        for i in 1..300 { crate::memory::write(&d, &format!("规则{i}"), &format!("第 {i} 条口径"), "project", &format!("内容 {i}"), None).unwrap(); }
        crate::memory::write(&d, "GMV 口径", "GMV 只算已支付订单", "project", "GMV = 已支付金额，不含退款", None).unwrap();
        // the oldest one must stay findable even though 300 newer topics exist
        let old = d.join(crate::memory::slug("规则0") + ".md");
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(400 * 86400);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(t).unwrap();
        crate::memory::write(&d, "退款处理", "退款单独统计", "project", "退款不计入 GMV", None).unwrap();
        let ix = Index::memory();
        ix.mem_sync(&d);
        assert_eq!(ix.mem_count(&d), 302);
        assert_eq!(ix.mem_search(&d, "GMV 口径", 5)[0].name, "GMV 口径");
        assert_eq!(ix.mem_search(&d, "退货率怎么算", 5).first().map(|t| t.name.as_str()), Some("规则0"));
        assert!(ix.mem_search(&d, "退款", 5).iter().any(|t| t.name == "退款处理"));
        // incremental: a deleted topic leaves the table, an edited one is re-read
        crate::memory::delete(&d, "退款处理.md").unwrap();
        crate::memory::write(&d, "GMV 口径", "GMV 只算已支付且发货的订单", "project", "GMV = 已发货", None).unwrap();
        ix.mem_sync(&d);
        assert_eq!(ix.mem_count(&d), 301);
        assert!(ix.mem_search(&d, "已发货", 5)[0].description.contains("发货"));
        assert_eq!(ix.mem_recent(&d, 1)[0].name, "GMV 口径");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Scale check (run with `cargo test --release -- --ignored scale`): 2000 memory topics, 500 chats, 20k work-log lines.
    #[test]
    #[ignore]
    fn scale() {
        use std::time::Instant;
        let d = std::env::temp_dir().join(format!("dp-scale-{}", crate::text::short_id(6)));
        let words = ["GMV", "退货率", "客单价", "复购", "库存周转", "毛利", "华东", "华南", "会员", "渠道"];
        for i in 0..2000 {
            let w = words[i % words.len()];
            crate::memory::write(&d, &format!("{w} 规则 {i}"), &format!("{w} 第 {i} 条口径说明"), "project", &format!("{w} 的计算方式 {i}，只算已支付订单"), None).unwrap();
        }
        let path = d.join("index.sqlite");
        let ix = Index::open(&path).unwrap();
        let t = Instant::now(); ix.mem_sync(&d); let first = t.elapsed();
        let t = Instant::now(); ix.mem_sync(&d); let again = t.elapsed();
        let t = Instant::now(); let hits = ix.mem_search(&d, "退货率怎么算", 40); let search = t.elapsed();
        assert_eq!(ix.mem_count(&d), 2000);
        assert!(hits.iter().all(|h| h.name.contains("退货率")) && !hits.is_empty());
        for s in 0..500 {
            let p = format!("/p/{}", s % 5);
            let sid = format!("s{s}");
            ix.upsert_session(&sid, Some(&p)); ix.set_title(&sid, &format!("{} 分析 {s}", words[s % words.len()]));
            for k in 0..40 { ix.worklog_add(&sid, Some(&p), "sql", &format!("查询：{} 第 {k} 步", words[(s + k) % words.len()]), &format!("结果 {}", s * 40 + k)); }
            ix.summary_set(&sid, Some(&p), &format!("分析 {s}"), &format!("{} 结论 {s}", words[s % words.len()]), &format!("问答 {s} {}", words[s % words.len()]));
            for m in 0..10 { ix.index_message(&sid, &format!("m{m}"), &format!("用户问 {} 的情况 {m}", words[(s + m) % words.len()])); }
        }
        let sc = Scope::Project("/p/1".into());
        let t = Instant::now(); let h = ix.history_search("退货率 结论", &sc, "x", 10); let hs = t.elapsed();
        let t = Instant::now(); let tl = crate::worklog::timeline(&ix, &sc, "x").unwrap(); let tlt = t.elapsed();
        assert!(!h.is_empty() && h.iter().all(|x| ix.session_project(&x.session) == Some(Some("/p/1".into()))));
        let idx = crate::memory::load_index(&d).unwrap();
        eprintln!("mem_sync first {first:?}, again {again:?}, mem_search {search:?}; history_search {hs:?}; timeline {tlt:?} ({} chars); MEMORY.md view {} lines",
                  tl.chars().count(), idx.lines().count());
        assert!(again.as_millis() < 200 && search.as_millis() < 200 && hs.as_millis() < 300 && tl.chars().count() < 2000);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn legacy_import_once() {
        let d = std::env::temp_dir().join(format!("dp-legacy-{}", crate::text::short_id(6)));
        std::fs::create_dir_all(&d).unwrap();
        let app = d.join("app.sqlite");
        let c = Connection::open(&app).unwrap();
        c.execute_batch("CREATE TABLE qsql_pairs(id INTEGER PRIMARY KEY, dataset_fp TEXT, question TEXT, sql TEXT, verified INTEGER, uses INTEGER, created REAL, last_used REAL);
                         CREATE TABLE datasets(fp TEXT PRIMARY KEY, name TEXT, columns_json TEXT, catalog_json TEXT, relations_json TEXT, first_seen REAL, last_seen REAL, session_ids TEXT);
                         INSERT INTO qsql_pairs VALUES(1,'fpA','各大区客户数','SELECT 1',1,2,1,2),(2,'fpA','空','',0,0,1,1);
                         INSERT INTO datasets VALUES('fpA','customers','[\"a\",\"b\"]',NULL,NULL,1,2,'s1,s2');").unwrap();
        drop(c);
        let ix = Index::open(&d.join("index.sqlite")).unwrap();
        assert_eq!(ix.import_legacy(&app), (1, 1));
        assert_eq!(ix.import_legacy(&app), (0, 0));
        assert_eq!(ix.search_qsql("每个大区客户数", &["fpA".into()], "x", 3).len(), 1);
        assert_eq!(ix.list_datasets(5)[0]["sessions"], 2);
        let _ = std::fs::remove_dir_all(&d);
    }
}
