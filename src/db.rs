//! SQLite (PLAN.md "SQLite"): run history, per-target and per-repo state,
//! the archive index, passkey counters and web sessions. A cache of what
//! the repos say, plus borg-cube's own history; the repos are the truth.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};

use crate::ipc::{ArchiveInfo, ArchiveSizes, ArchiveStats, Frozen, RunInfo, RunStatus};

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
CREATE TABLE passkey_counters(credential_id TEXT PRIMARY KEY, sign_count INTEGER NOT NULL);
CREATE TABLE web_sessions(id_hash TEXT PRIMARY KEY, created INTEGER NOT NULL, last_seen INTEGER NOT NULL);
"#,
    // 2: when borg-cube first saw the repo exist. A known repo that goes
    // missing is an error, never silently created again. Existing installs:
    // a repo with indexed archives, a check or a successful run exists.
    r#"
ALTER TABLE repo_state ADD COLUMN exists_since INTEGER;
INSERT OR IGNORE INTO repo_state(repo, first_seen)
  SELECT DISTINCT repo, CAST(strftime('%s', 'now') AS INTEGER) FROM archives
  UNION SELECT DISTINCT repo, CAST(strftime('%s', 'now') AS INTEGER) FROM runs
    WHERE repo != '' AND status IN ('Succeeded', 'SucceededWithWarnings');
UPDATE repo_state SET exists_since = first_seen
  WHERE last_check IS NOT NULL
     OR repo IN (SELECT repo FROM archives)
     OR repo IN (SELECT repo FROM runs WHERE status IN ('Succeeded', 'SucceededWithWarnings'));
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
    /// When borg-cube first saw the repo exist (None: never yet).
    pub exists_since: Option<u64>,
}

type R<T> = Result<T, String>;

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
                    r.kind,
                    r.started,
                    r.ended,
                    r.status.as_str(),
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

    pub fn repo_state(&self, repo: &str, now: u64) -> R<RepoState> {
        let c = self.c();
        c.execute(
            "INSERT OR IGNORE INTO repo_state(repo, first_seen) VALUES (?1, ?2)",
            params![repo, now],
        )
        .map_err(e)?;
        c.query_row(
            "SELECT first_seen, frozen_at, frozen_reason, last_check, last_check_ok, exists_since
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
                    exists_since: r.get(5)?,
                })
            },
        )
        .map_err(e)
    }

    /// Record that the repo exists (the first time only).
    pub fn mark_exists(&self, repo: &str, at: u64) -> R<()> {
        self.repo_state(repo, at)?;
        self.c()
            .execute(
                "UPDATE repo_state SET exists_since = ?2 WHERE repo = ?1 AND exists_since IS NULL",
                params![repo, at],
            )
            .map(|_| ())
            .map_err(e)
    }

    pub fn freeze(&self, repo: &str, at: u64, reason: &str) -> R<()> {
        self.repo_state(repo, at)?;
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
        self.repo_state(repo, at)?;
        self.c()
            .execute(
                "UPDATE repo_state SET last_check = ?2, last_check_ok = ?3 WHERE repo = ?1",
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

    pub fn clear_archives(&self, repo: &str) -> R<()> {
        self.c()
            .execute("DELETE FROM archives WHERE repo = ?1", [repo])
            .map(|_| ())
            .map_err(e)
    }

    // ------------------------------------------------------------ web

    pub fn passkey_counter(&self, credential_id: &str) -> R<u32> {
        self.c()
            .query_row(
                "SELECT sign_count FROM passkey_counters WHERE credential_id = ?1",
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
                "INSERT INTO passkey_counters(credential_id, sign_count) VALUES (?1, ?2)
                 ON CONFLICT(credential_id) DO UPDATE SET sign_count = ?2",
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
    let status: String = r.get(6)?;
    let stats: Option<String> = r.get(9)?;
    Ok(RunInfo {
        id: r.get(0)?,
        host: r.get(1)?,
        repo: r.get(2)?,
        kind: r.get(3)?,
        started: r.get(4)?,
        ended: r.get(5)?,
        status: RunStatus::parse(&status),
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
            kind: "create".into(),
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
    fn exists_since_is_set_once() {
        let db = Db::memory();
        assert_eq!(db.repo_state("r", 5).unwrap().exists_since, None);
        db.mark_exists("r", 7).unwrap();
        db.mark_exists("r", 9).unwrap();
        assert_eq!(db.repo_state("r", 9).unwrap().exists_since, Some(7));
    }

    #[test]
    fn upgrade_marks_repos_already_in_use() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(&format!("{}; PRAGMA user_version = 1;", MIGRATIONS[0]))
            .unwrap();
        conn.execute_batch(
            "INSERT INTO repo_state(repo, first_seen) VALUES ('unused', 1), ('checked', 2);
             UPDATE repo_state SET last_check = 3 WHERE repo = 'checked';
             INSERT INTO archives(repo, borg_id, name) VALUES ('indexed', 'x', 'a');
             INSERT INTO runs(id, host, repo, kind, started, status)
               VALUES ('1', 'h', 'backed-up', 'create', 4, 'Succeeded'),
                      ('2', 'h', 'failing', 'create', 4, 'Failed');",
        )
        .unwrap();
        let db = Db::init(conn).unwrap();
        let known = |r: &str| db.repo_state(r, 100).unwrap().exists_since.is_some();
        assert!(known("checked") && known("indexed") && known("backed-up"));
        assert!(!known("unused") && !known("failing"));
    }

    #[test]
    fn freeze_and_archives() {
        let db = Db::memory();
        assert!(db.repo_state("r", 5).unwrap().frozen.is_none());
        db.freeze("r", 6, "gone").unwrap();
        assert_eq!(
            db.repo_state("r", 7).unwrap().frozen.unwrap().reason,
            "gone"
        );
        assert_eq!(db.repo_state("r", 7).unwrap().first_seen, 5);
        db.unfreeze("r").unwrap();
        assert!(db.repo_state("r", 7).unwrap().frozen.is_none());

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
    fn sessions_expire() {
        let db = Db::memory();
        db.session_create("h", 100).unwrap();
        assert!(db.session_check("h", 150, 100, 1000).unwrap());
        assert!(!db.session_check("h", 300, 100, 1000).unwrap());
        assert!(!db.session_check("nope", 300, 100, 1000).unwrap());
    }
}
