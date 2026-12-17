//! SQLite (PLAN.md "SQLite"): run history, per-target and per-repo state,
//! the archive index, passkeys and web sessions. A cache of what
//! the repos say, plus borg-cube's own history; the repos are the truth.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};

use crate::ipc::{ArchiveInfo, ArchiveSizes, ArchiveStats, Frozen, RunInfo, RunKind, RunStatus};

const MIGRATIONS: &[&str] = &[
    // 1
    r#"
CREATE TABLE runs(
  id TEXT PRIMARY KEY, host TEXT NOT NULL, repo TEXT NOT NULL, kind TEXT NOT NULL,
  started INTEGER NOT NULL, ended INTEGER, status TEXT NOT NULL, exit_code INTEGER,
  error TEXT, stats_json TEXT);
CREATE INDEX runs_started ON runs(started);
CREATE TABLE target_state(
  host TEXT NOT NULL, repo TEXT NOT NULL, last_attempt INTEGER, last_success INTEGER,
  last_error TEXT, PRIMARY KEY(host, repo));
CREATE TABLE repo_state(
  repo TEXT PRIMARY KEY, first_seen INTEGER NOT NULL, frozen_at INTEGER, frozen_reason TEXT,
  last_check INTEGER, last_check_ok INTEGER);
CREATE TABLE archives(
  repo TEXT NOT NULL, borg_id TEXT NOT NULL, name TEXT NOT NULL, start TEXT, end TEXT,
  hostname TEXT, nfiles INTEGER, original_size INTEGER, compressed_size INTEGER,
  deduplicated_size INTEGER, PRIMARY KEY(repo, borg_id));
CREATE TABLE passkeys(
  credential_id TEXT PRIMARY KEY, name TEXT NOT NULL, passkey TEXT NOT NULL,
  sign_count INTEGER NOT NULL DEFAULT 0, created INTEGER NOT NULL);
CREATE TABLE web_sessions(id_hash TEXT PRIMARY KEY, created INTEGER NOT NULL, last_seen INTEGER NOT NULL);
"#,
    // 2: `borg check --verify-data` on its own schedule
    r#"
ALTER TABLE repo_state ADD COLUMN last_verify INTEGER;
ALTER TABLE repo_state ADD COLUMN last_verify_ok INTEGER;
"#,
];

pub struct Db {
    conn: Mutex<Connection>,
}

#[derive(Debug, Clone, Default)]
pub struct TargetState {
    pub last_attempt: Option<u64>,
    pub last_success: Option<u64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RepoState {
    pub first_seen: u64,
    pub frozen: Option<Frozen>,
    pub last_check: Option<u64>,
    pub last_check_ok: Option<bool>,
    pub last_verify: Option<u64>,
    pub last_verify_ok: Option<bool>,
}

type R<T> = Result<T, String>;

/// A unit enum variant as the word serde gives it ("Succeeded", "break-lock").
fn word<T: serde::Serialize>(v: &T) -> String {
    match serde_json::to_value(v) {
        Ok(serde_json::Value::String(s)) => s,
        _ => unreachable!("a unit variant serializes to a string"),
    }
}

/// The variant for a word `word` wrote.
fn from_word<T: serde::de::DeserializeOwned>(s: String) -> Option<T> {
    serde_json::from_value(serde_json::Value::String(s)).ok()
}

fn e(err: rusqlite::Error) -> String {
    format!("database: {err}")
}

impl Db {
    pub fn open(path: &Path) -> R<Db> {
        let conn = Connection::open(path).map_err(|err| format!("{}: {err}", path.display()))?;
        Db::init(conn)
    }

    #[cfg(test)]
    pub fn memory() -> Db {
        Db::init(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn init(conn: Connection) -> R<Db> {
        conn.pragma_update(None, "journal_mode", "WAL").map_err(e)?;
        conn.pragma_update(None, "synchronous", "NORMAL")
            .map_err(e)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(e)?;
        let version: usize = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(e)?;
        for (i, m) in MIGRATIONS.iter().enumerate().skip(version) {
            conn.execute_batch(&format!(
                "BEGIN; {m}; PRAGMA user_version = {}; COMMIT;",
                i + 1
            ))
            .map_err(|err| format!("database migration {}: {err}", i + 1))?;
        }
        Ok(Db {
            conn: Mutex::new(conn),
        })
    }

    fn c(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("db lock")
    }

    /// For the health check: can we still write?
    pub fn ping(&self) -> R<()> {
        self.c()
            .execute_batch("BEGIN IMMEDIATE; ROLLBACK;")
            .map_err(e)
    }

    pub fn checkpoint(&self) {
        let _ = self.c().execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }

    // ------------------------------------------------------------ runs

    pub fn run_count(&self) -> R<u64> {
        self.c()
            .query_row("SELECT count(*) FROM runs", [], |r| r.get(0))
            .map_err(e)
    }

    pub fn save_run(&self, r: &RunInfo) -> R<()> {
        let stats = r
            .archive
            .as_ref()
            .map(|a| serde_json::to_string(a).expect("serializable"));
        self.c()
            .execute(
                "INSERT INTO runs(id, host, repo, kind, started, ended, status, exit_code, error, stats_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(id) DO UPDATE SET started=?5, ended=?6, status=?7, exit_code=?8,
                   error=?9, stats_json=?10",
                params![
                    r.id,
                    r.host,
                    r.repo,
                    word(&r.kind),
                    r.started,
                    r.ended,
                    word(&r.status),
                    r.exit_code,
                    r.error,
                    stats
                ],
            )
            .map(|_| ())
            .map_err(e)
    }

    pub fn runs(&self, host: Option<&str>, repo: Option<&str>, limit: usize) -> R<Vec<RunInfo>> {
        let c = self.c();
        let mut st = c
            .prepare(
                "SELECT id, host, repo, kind, started, ended, status, exit_code, error, stats_json
                 FROM runs WHERE (?1 IS NULL OR host = ?1) AND (?2 IS NULL OR repo = ?2)
                 ORDER BY started DESC, id DESC LIMIT ?3",
            )
            .map_err(e)?;
        st.query_map(params![host, repo, limit as i64], row_to_run)
            .map_err(e)?
            .collect::<Result<_, _>>()
            .map_err(e)
    }

    pub fn run(&self, id: &str) -> R<Option<RunInfo>> {
        self.c()
            .query_row(
                "SELECT id, host, repo, kind, started, ended, status, exit_code, error, stats_json
                 FROM runs WHERE id = ?1",
                [id],
                row_to_run,
            )
            .optional()
            .map_err(e)
    }

    /// Runs that must not be deleted: unfinished ones, and for each (host,
    /// repo, kind) the newest run and the newest successful one.
    pub fn protected_runs(&self) -> R<HashSet<String>> {
        let c = self.c();
        let mut st = c
            .prepare(
                "SELECT id FROM runs WHERE status IN ('Queued', 'Running')
                 UNION
                 SELECT (SELECT id FROM runs n WHERE n.host = r.host AND n.repo = r.repo AND n.kind = r.kind
                         ORDER BY started DESC, id DESC LIMIT 1)
                 FROM runs r GROUP BY host, repo, kind
                 UNION
                 SELECT (SELECT id FROM runs n WHERE n.host = r.host AND n.repo = r.repo AND n.kind = r.kind
                           AND n.status IN ('Succeeded', 'SucceededWithWarnings')
                         ORDER BY started DESC, id DESC LIMIT 1)
                 FROM runs r GROUP BY host, repo, kind",
            )
            .map_err(e)?;
        st.query_map([], |r| r.get::<_, Option<String>>(0))
            .map_err(e)?
            .filter_map(|r| r.transpose())
            .collect::<Result<_, _>>()
            .map_err(e)
    }

    /// Finished runs that ended before `cutoff` (unix seconds), oldest first.
    pub fn runs_ended_before(&self, cutoff: u64) -> R<Vec<String>> {
        let c = self.c();
        let mut st = c
            .prepare("SELECT id FROM runs WHERE ended < ?1 ORDER BY started, id")
            .map_err(e)?;
        st.query_map([cutoff], |r| r.get(0))
            .map_err(e)?
            .collect::<Result<_, _>>()
            .map_err(e)
    }

    pub fn delete_runs(&self, ids: &[String]) -> R<()> {
        let mut c = self.c();
        let tx = c.transaction().map_err(e)?;
        for id in ids {
            tx.execute("DELETE FROM runs WHERE id = ?1", [id])
                .map_err(e)?;
        }
        tx.commit().map_err(e)
    }

    /// After a hard kill: whatever was running didn't finish.
    pub fn interrupt_unfinished(&self, now: u64) -> R<usize> {
        self.c()
            .execute(
                "UPDATE runs SET status = 'Interrupted', ended = ?1,
                   error = coalesce(error, 'interrupted: the daemon stopped without finishing it')
                 WHERE status IN ('Queued', 'Running')",
                [now],
            )
            .map_err(e)
    }

    // ------------------------------------------------------------ targets

    pub fn target_states(&self) -> R<HashMap<(String, String), TargetState>> {
        let c = self.c();
        let mut st = c
            .prepare("SELECT host, repo, last_attempt, last_success, last_error FROM target_state")
            .map_err(e)?;
        st.query_map([], |r| {
            Ok((
                (r.get(0)?, r.get(1)?),
                TargetState {
                    last_attempt: r.get(2)?,
                    last_success: r.get(3)?,
                    last_error: r.get(4)?,
                },
            ))
        })
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)
    }

    pub fn record_attempt(
        &self,
        host: &str,
        repo: &str,
        at: u64,
        success: bool,
        error: Option<&str>,
    ) -> R<()> {
        self.c()
            .execute(
                "INSERT INTO target_state(host, repo, last_attempt, last_success, last_error)
                 VALUES (?1, ?2, ?3, CASE WHEN ?4 THEN ?3 END, ?5)
                 ON CONFLICT(host, repo) DO UPDATE SET last_attempt = ?3,
                   last_success = CASE WHEN ?4 THEN ?3 ELSE last_success END, last_error = ?5",
                params![host, repo, at, success, error],
            )
            .map(|_| ())
            .map_err(e)
    }

    // ------------------------------------------------------------ repos

    /// Start tracking a repo (from `now`, for its first check), unless it
    /// already is.
    pub fn add_repo(&self, repo: &str, now: u64) -> R<()> {
        self.c()
            .execute(
                "INSERT OR IGNORE INTO repo_state(repo, first_seen) VALUES (?1, ?2)",
                params![repo, now],
            )
            .map(|_| ())
            .map_err(e)
    }

    /// A repo's state; all defaults if it isn't tracked (see `add_repo`).
    pub fn repo_state(&self, repo: &str) -> R<RepoState> {
        self.c()
            .query_row(
                "SELECT first_seen, frozen_at, frozen_reason, last_check, last_check_ok,
                    last_verify, last_verify_ok
             FROM repo_state WHERE repo = ?1",
                [repo],
                |r| {
                    let at: Option<u64> = r.get(1)?;
                    let reason: Option<String> = r.get(2)?;
                    Ok(RepoState {
                        first_seen: r.get(0)?,
                        frozen: at.map(|at| Frozen {
                            at,
                            reason: reason.unwrap_or_default(),
                        }),
                        last_check: r.get(3)?,
                        last_check_ok: r.get(4)?,
                        last_verify: r.get(5)?,
                        last_verify_ok: r.get(6)?,
                    })
                },
            )
            .optional()
            .map(Option::unwrap_or_default)
            .map_err(e)
    }

    pub fn freeze(&self, repo: &str, at: u64, reason: &str) -> R<()> {
        self.add_repo(repo, at)?;
        self.c()
            .execute(
                "UPDATE repo_state SET frozen_at = ?2, frozen_reason = ?3 WHERE repo = ?1",
                params![repo, at, reason],
            )
            .map(|_| ())
            .map_err(e)
    }

    pub fn unfreeze(&self, repo: &str) -> R<()> {
        self.c()
            .execute(
                "UPDATE repo_state SET frozen_at = NULL, frozen_reason = NULL WHERE repo = ?1",
                [repo],
            )
            .map(|_| ())
            .map_err(e)
    }

    pub fn record_check(&self, repo: &str, at: u64, ok: bool) -> R<()> {
        self.add_repo(repo, at)?;
        self.c()
            .execute(
                "UPDATE repo_state SET last_check = ?2, last_check_ok = ?3 WHERE repo = ?1",
                params![repo, at, ok],
            )
            .map(|_| ())
            .map_err(e)
    }

    /// A verify is also a check (it does everything `check` does), so it
    /// counts as one: a check due at the same time needn't run too.
    pub fn record_verify(&self, repo: &str, at: u64, ok: bool) -> R<()> {
        self.add_repo(repo, at)?;
        self.c()
            .execute(
                "UPDATE repo_state SET last_check = ?2, last_check_ok = ?3,
                   last_verify = ?2, last_verify_ok = ?3 WHERE repo = ?1",
                params![repo, at, ok],
            )
            .map(|_| ())
            .map_err(e)
    }

    // ------------------------------------------------------------ archives

    pub fn archives(&self, repo: &str) -> R<Vec<ArchiveInfo>> {
        let c = self.c();
        let mut st = c
            .prepare(
                "SELECT borg_id, name, start, end, hostname, nfiles, original_size,
                   compressed_size, deduplicated_size
                 FROM archives WHERE repo = ?1 ORDER BY start, name",
            )
            .map_err(e)?;
        st.query_map([repo], |r| {
            let nfiles: Option<u64> = r.get(5)?;
            Ok(ArchiveInfo {
                id: r.get(0)?,
                name: r.get(1)?,
                start: r.get(2)?,
                end: r.get(3)?,
                hostname: r.get(4)?,
                stats: match nfiles {
                    Some(nfiles) => Some(ArchiveSizes {
                        nfiles,
                        original_size: r.get(6)?,
                        compressed_size: r.get(7)?,
                        deduplicated_size: r.get(8)?,
                    }),
                    None => None,
                },
            })
        })
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)
    }

    pub fn archive_count(&self, repo: &str) -> R<u64> {
        self.c()
            .query_row(
                "SELECT count(*) FROM archives WHERE repo = ?1",
                [repo],
                |r| r.get(0),
            )
            .map_err(e)
    }

    /// Add archives (or fill in what's newly known about them) and drop
    /// the given ids, in one transaction.
    pub fn apply_archives(&self, repo: &str, upsert: &[ArchiveInfo], drop: &[String]) -> R<()> {
        let mut c = self.c();
        let tx = c.transaction().map_err(e)?;
        for a in upsert {
            let s = a.stats.as_ref();
            tx.execute(
                "INSERT INTO archives(repo, borg_id, name, start, end, hostname, nfiles,
                   original_size, compressed_size, deduplicated_size)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(repo, borg_id) DO UPDATE SET name = ?3,
                   start = coalesce(?4, start), end = coalesce(?5, end),
                   hostname = coalesce(?6, hostname), nfiles = coalesce(?7, nfiles),
                   original_size = coalesce(?8, original_size),
                   compressed_size = coalesce(?9, compressed_size),
                   deduplicated_size = coalesce(?10, deduplicated_size)",
                params![
                    repo,
                    a.id,
                    a.name,
                    a.start,
                    a.end,
                    a.hostname,
                    s.map(|s| s.nfiles),
                    s.map(|s| s.original_size),
                    s.map(|s| s.compressed_size),
                    s.map(|s| s.deduplicated_size)
                ],
            )
            .map_err(e)?;
        }
        for id in drop {
            tx.execute(
                "DELETE FROM archives WHERE repo = ?1 AND borg_id = ?2",
                params![repo, id],
            )
            .map_err(e)?;
        }
        tx.commit().map_err(e)
    }

    /// The ids of the archives borg-cube's creates of `repo` reported
    /// making (from `create --json`, kept with each run). The tamper check
    /// accepts a new archive only if it is one of these.
    pub fn reported_archives(&self, repo: &str) -> R<HashSet<String>> {
        let c = self.c();
        let mut st = c
            .prepare(
                "SELECT stats_json FROM runs
                 WHERE repo = ?1 AND kind = 'create' AND stats_json IS NOT NULL",
            )
            .map_err(e)?;
        let rows = st
            .query_map([repo], |r| r.get::<_, String>(0))
            .map_err(e)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(e)?;
        Ok(rows
            .iter()
            .filter_map(|j| serde_json::from_str::<ArchiveStats>(j).ok())
            .map(|a| a.id)
            .collect())
    }

    pub fn clear_archives(&self, repo: &str) -> R<()> {
        self.c()
            .execute("DELETE FROM archives WHERE repo = ?1", [repo])
            .map(|_| ())
            .map_err(e)
    }

    // ------------------------------------------------------------ web

    /// The registered passkeys: (name, serialized passkey).
    pub fn passkeys(&self) -> R<Vec<(String, String)>> {
        let c = self.c();
        let mut st = c
            .prepare("SELECT name, passkey FROM passkeys ORDER BY created")
            .map_err(e)?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .and_then(|rows| rows.collect())
            .map_err(e)
    }

    pub fn has_passkeys(&self) -> R<bool> {
        self.c()
            .query_row("SELECT EXISTS(SELECT 1 FROM passkeys)", [], |r| r.get(0))
            .map_err(e)
    }

    pub fn add_passkey(&self, credential_id: &str, name: &str, passkey: &str, now: u64) -> R<()> {
        self.c()
            .execute(
                "INSERT INTO passkeys(credential_id, name, passkey, created) VALUES (?1, ?2, ?3, ?4)",
                params![credential_id, name, passkey, now],
            )
            .map(|_| ())
            .map_err(e)
    }

    /// Forget every passkey and end every session (`msg reset-passkeys`).
    pub fn reset_passkeys(&self) -> R<()> {
        self.c()
            .execute_batch("DELETE FROM passkeys; DELETE FROM web_sessions;")
            .map_err(e)
    }

    pub fn passkey_counter(&self, credential_id: &str) -> R<u32> {
        self.c()
            .query_row(
                "SELECT sign_count FROM passkeys WHERE credential_id = ?1",
                [credential_id],
                |r| r.get(0),
            )
            .optional()
            .map(|v| v.unwrap_or(0))
            .map_err(e)
    }

    pub fn set_passkey_counter(&self, credential_id: &str, n: u32) -> R<()> {
        self.c()
            .execute(
                "UPDATE passkeys SET sign_count = ?2 WHERE credential_id = ?1",
                params![credential_id, n],
            )
            .map(|_| ())
            .map_err(e)
    }

    pub fn session_create(&self, id_hash: &str, now: u64) -> R<()> {
        self.c()
            .execute(
                "INSERT INTO web_sessions(id_hash, created, last_seen) VALUES (?1, ?2, ?2)",
                params![id_hash, now],
            )
            .map(|_| ())
            .map_err(e)
    }

    /// True if the session exists and is within both expiries; touches it.
    pub fn session_check(&self, id_hash: &str, now: u64, idle: u64, absolute: u64) -> R<bool> {
        let c = self.c();
        c.execute(
            "DELETE FROM web_sessions WHERE last_seen < ?1 OR created < ?2",
            params![now.saturating_sub(idle), now.saturating_sub(absolute)],
        )
        .map_err(e)?;
        let n = c
            .execute(
                "UPDATE web_sessions SET last_seen = ?2 WHERE id_hash = ?1",
                params![id_hash, now],
            )
            .map_err(e)?;
        Ok(n == 1)
    }

    pub fn session_delete(&self, id_hash: &str) -> R<()> {
        self.c()
            .execute("DELETE FROM web_sessions WHERE id_hash = ?1", [id_hash])
            .map(|_| ())
            .map_err(e)
    }
}

fn row_to_run(r: &rusqlite::Row) -> rusqlite::Result<RunInfo> {
    let kind: String = r.get(3)?;
    let stats: Option<String> = r.get(9)?;
    Ok(RunInfo {
        id: r.get(0)?,
        host: r.get(1)?,
        repo: r.get(2)?,
        kind: from_word::<RunKind>(kind.clone()).ok_or_else(|| {
            rusqlite::Error::FromSqlConversionFailure(
                3,
                rusqlite::types::Type::Text,
                format!("unknown run kind {kind:?}").into(),
            )
        })?,
        started: r.get(4)?,
        ended: r.get(5)?,
        status: from_word(r.get(6)?).unwrap_or(RunStatus::Failed),
        exit_code: r.get(7)?,
        error: r.get(8)?,
        archive: stats.and_then(|s| serde_json::from_str::<ArchiveStats>(&s).ok()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: &str, status: RunStatus) -> RunInfo {
        RunInfo {
            id: id.into(),
            host: "laptop".into(),
            repo: "laptop".into(),
            kind: RunKind::Create,
            started: 100,
            ended: None,
            status,
            exit_code: None,
            error: None,
            archive: None,
        }
    }

    #[test]
    fn runs_round_trip_and_recover() {
        let db = Db::memory();
        db.save_run(&run("1-001", RunStatus::Running)).unwrap();
        let mut r = run("1-002", RunStatus::Succeeded);
        r.archive = Some(ArchiveStats {
            name: "a".into(),
            nfiles: 3,
            ..Default::default()
        });
        db.save_run(&r).unwrap();
        assert_eq!(db.run("1-002").unwrap().unwrap().archive.unwrap().nfiles, 3);
        assert_eq!(db.interrupt_unfinished(200).unwrap(), 1);
        let r1 = db.run("1-001").unwrap().unwrap();
        assert_eq!(r1.status, RunStatus::Interrupted);
        assert_eq!(r1.ended, Some(200));
        assert_eq!(db.runs(Some("laptop"), None, 10).unwrap().len(), 2);
        assert_eq!(db.runs(Some("other"), None, 10).unwrap().len(), 0);
    }

    #[test]
    fn protected_and_deletable_runs() {
        let db = Db::memory();
        let at = |id: &str, kind: RunKind, started: u64, status: RunStatus| {
            let mut r = run(id, status);
            r.kind = kind;
            r.started = started;
            r.ended = status.is_finished().then_some(started + 5);
            db.save_run(&r).unwrap();
        };
        at("a", RunKind::Create, 10, RunStatus::Succeeded);
        at("b", RunKind::Create, 20, RunStatus::Succeeded); // newest success
        at("c", RunKind::Create, 30, RunStatus::Failed); // newest
        at("d", RunKind::Check, 15, RunStatus::Failed); // newest check, no success
        at("e", RunKind::Create, 40, RunStatus::Running);
        at("f", RunKind::Mount, 1, RunStatus::Succeeded);
        at("g", RunKind::Mount, 2, RunStatus::Cancelled);
        let p = db.protected_runs().unwrap();
        let mut p: Vec<_> = p.into_iter().collect();
        p.sort();
        // e (running) is now the newest create, so c is no longer protected
        assert_eq!(p, ["b", "d", "e", "f", "g"]);
        assert_eq!(db.runs_ended_before(26).unwrap(), ["f", "g", "a", "d", "b"]);
        db.delete_runs(&["a".into(), "c".into()]).unwrap();
        assert!(db.run("a").unwrap().is_none());
        assert!(db.run("c").unwrap().is_none());
        assert_eq!(db.run_count().unwrap(), 5);
    }

    #[test]
    fn target_state_keeps_last_success() {
        let db = Db::memory();
        db.record_attempt("h", "r", 10, true, None).unwrap();
        db.record_attempt("h", "r", 20, false, Some("boom"))
            .unwrap();
        let s = &db.target_states().unwrap()[&("h".into(), "r".into())];
        assert_eq!(s.last_success, Some(10));
        assert_eq!(s.last_attempt, Some(20));
        assert_eq!(s.last_error.as_deref(), Some("boom"));
    }

    #[test]
    fn enums_are_stored_as_words() {
        assert_eq!(
            word(&RunStatus::SucceededWithWarnings),
            "SucceededWithWarnings"
        );
        assert_eq!(word(&RunKind::BreakLock), "break-lock");
        assert_eq!(
            from_word::<RunKind>("break-lock".into()),
            Some(RunKind::BreakLock)
        );
        assert_eq!(from_word::<RunStatus>("nope".into()), None);
    }

    #[test]
    fn a_verify_counts_as_a_check() {
        let db = Db::memory();
        db.add_repo("r", 5).unwrap();
        db.record_verify("r", 10, false).unwrap();
        db.record_check("r", 20, true).unwrap();
        let s = db.repo_state("r").unwrap();
        assert_eq!((s.last_check, s.last_check_ok), (Some(20), Some(true)));
        assert_eq!(
            (s.last_verify, s.last_verify_ok),
            (Some(10), Some(false)),
            "a later check doesn't clear a failed verify"
        );
        db.record_verify("r", 30, true).unwrap();
        let s = db.repo_state("r").unwrap();
        assert_eq!((s.last_check, s.last_verify), (Some(30), Some(30)));
    }

    #[test]
    fn migrates_a_version_1_database() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!("{}; PRAGMA user_version = 1;", MIGRATIONS[0]))
            .unwrap();
        conn.execute(
            "INSERT INTO repo_state(repo, first_seen, last_check, last_check_ok)
             VALUES ('r', 5, 6, 1)",
            [],
        )
        .unwrap();
        let db = Db::init(conn).unwrap();
        let s = db.repo_state("r").unwrap();
        assert_eq!((s.last_check, s.last_check_ok), (Some(6), Some(true)));
        assert_eq!((s.last_verify, s.last_verify_ok), (None, None));
    }

    #[test]
    fn freeze_and_archives() {
        let db = Db::memory();
        db.add_repo("r", 5).unwrap();
        assert!(db.repo_state("r").unwrap().frozen.is_none());
        db.freeze("r", 6, "gone").unwrap();
        assert_eq!(db.repo_state("r").unwrap().frozen.unwrap().reason, "gone");
        db.add_repo("r", 7).unwrap();
        assert_eq!(db.repo_state("r").unwrap().first_seen, 5, "kept");
        db.unfreeze("r").unwrap();
        assert!(db.repo_state("r").unwrap().frozen.is_none());

        let a = ArchiveInfo {
            id: "x".into(),
            name: "h-1".into(),
            start: Some("s".into()),
            ..Default::default()
        };
        db.apply_archives("r", std::slice::from_ref(&a), &[])
            .unwrap();
        // stats arrive later and don't erase the start time
        let with_stats = ArchiveInfo {
            start: None,
            stats: Some(ArchiveSizes {
                nfiles: 2,
                ..Default::default()
            }),
            ..a.clone()
        };
        db.apply_archives("r", &[with_stats], &[]).unwrap();
        let got = db.archives("r").unwrap();
        assert_eq!(got[0].start.as_deref(), Some("s"));
        assert_eq!(got[0].stats.as_ref().unwrap().nfiles, 2);
        db.apply_archives("r", &[], &["x".into()]).unwrap();
        assert_eq!(db.archive_count("r").unwrap(), 0);
    }

    #[test]
    fn reported_archives_come_from_creates_of_the_repo() {
        let db = Db::memory();
        let made = |id: &str, kind: RunKind, repo: &str, archive: &str| {
            let mut r = run(id, RunStatus::Succeeded);
            r.kind = kind;
            r.repo = repo.into();
            r.archive = Some(ArchiveStats {
                id: archive.into(),
                ..Default::default()
            });
            db.save_run(&r).unwrap();
        };
        made("1-001", RunKind::Create, "laptop@localhost", "aa");
        made("1-002", RunKind::Create, "laptop@offsite", "bb");
        made("1-003", RunKind::Mount, "laptop@localhost", "cc");
        db.save_run(&run("1-004", RunStatus::Failed)).unwrap();
        let got = db.reported_archives("laptop@localhost").unwrap();
        assert_eq!(got, ["aa".to_string()].into());
    }

    #[test]
    fn sessions_expire() {
        let db = Db::memory();
        db.session_create("h", 100).unwrap();
        assert!(db.session_check("h", 150, 100, 1000).unwrap());
        assert!(!db.session_check("h", 300, 100, 1000).unwrap());
        assert!(!db.session_check("nope", 300, 100, 1000).unwrap());
    }
}
