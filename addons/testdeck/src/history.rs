//! Job history in SQLite (`history.db` in the add-on's data folder): one row per ended job, one row per failing suite.
use crate::scheduler::{EndReason, Kind};
use crate::state::{FinishedJob, JobSink};
use anyhow::Context;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ticket INTEGER NOT NULL,
    kind TEXT NOT NULL,
    requester TEXT NOT NULL,
    command TEXT NOT NULL,
    cwd TEXT NOT NULL,
    workers INTEGER NOT NULL,
    started_unix REAL NOT NULL,
    ended_unix REAL NOT NULL,
    duration_secs REAL NOT NULL,
    exit_code INTEGER,
    end_reason TEXT NOT NULL,
    passed INTEGER,
    failed INTEGER,
    suites_total INTEGER,
    failing_suites TEXT NOT NULL DEFAULT '[]'
);
CREATE INDEX IF NOT EXISTS jobs_command ON jobs (command, id);
CREATE INDEX IF NOT EXISTS jobs_ended ON jobs (ended_unix);
CREATE TABLE IF NOT EXISTS job_suites (
    job_id INTEGER NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    suite TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS job_suites_suite ON job_suites (suite);
";

pub fn kind_str(k: Kind) -> &'static str {
    match k {
        Kind::Jest => "jest",
        Kind::Build => "build",
        Kind::Tsc => "tsc",
        Kind::Lint => "lint",
        Kind::Gate => "gate",
    }
}

/// The run uses a real-database lane: the client says so, or (older clients) the command does.
pub fn is_rdb(flag: bool, command: &str) -> bool {
    flag || command.contains(" --rdb")
}

/// What durations are averaged by: the client's label, else the first test path of the command, else the number of
/// files, else the command itself.
pub fn label_of(label: Option<&str>, command: &str, suites: Option<u32>) -> String {
    if let Some(l) = label.filter(|l| !l.is_empty()) {
        return l.to_string();
    }
    command
        .split_whitespace()
        .map(|w| w.trim_matches(['"', '\'']))
        .find(|w| w.contains(".test.") || w.contains(".spec.") || w.ends_with('/'))
        .map(str::to_string)
        .or_else(|| suites.map(|n| format!("{n} files")))
        .unwrap_or_else(|| command.to_string())
}

/// Key of an average duration; an empty `label` is the average of the whole kind.
pub fn stat_key(kind: Kind, rdb: bool, label: &str) -> String {
    format!("{}\t{rdb}\t{label}", kind_str(kind))
}

fn kind_of(s: &str) -> Option<Kind> {
    [Kind::Jest, Kind::Build, Kind::Tsc, Kind::Lint, Kind::Gate]
        .into_iter()
        .find(|&k| kind_str(k) == s)
}

fn reason_str(r: EndReason) -> &'static str {
    match r {
        EndReason::Released => "released",
        EndReason::Stale => "stale",
        EndReason::Killed => "killed",
        EndReason::Requeued => "requeued",
    }
}

pub struct History {
    conn: Mutex<Connection>,
}

impl History {
    /// `history.db` in the folder of the given config file.
    pub fn path_beside(config: &Path) -> PathBuf {
        config.with_file_name("history.db")
    }

    pub fn open(path: &Path) -> anyhow::Result<History> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        // Foreign keys are per connection; the cascade removes a job's suites with the job.
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.execute_batch(SCHEMA)?;
        // Columns added after the first release; a database that has them already says "duplicate column".
        for column in ["label TEXT", "rdb INTEGER NOT NULL DEFAULT 0"] {
            if let Err(e) = conn.execute(&format!("ALTER TABLE jobs ADD COLUMN {column}"), []) {
                if !e.to_string().contains("duplicate column") {
                    return Err(e.into());
                }
            }
        }
        Ok(History {
            conn: Mutex::new(conn),
        })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn insert(&self, j: &FinishedJob) -> rusqlite::Result<()> {
        let mut c = self.conn();
        let tx = c.transaction()?;
        let suites = serde_json::to_string(&j.failing_suites).unwrap_or_else(|_| "[]".into());
        tx.execute(
            "INSERT INTO jobs (ticket, kind, requester, command, cwd, workers, started_unix, ended_unix, duration_secs,
                exit_code, end_reason, passed, failed, suites_total, failing_suites, label, rdb)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
            params![
                j.ticket,
                kind_str(j.kind),
                j.requester,
                j.command,
                j.cwd,
                j.workers,
                j.started_unix,
                j.ended_unix,
                j.duration_secs,
                j.exit_code,
                reason_str(j.end_reason),
                j.passed,
                j.failed,
                j.suites_total,
                suites,
                j.label,
                j.rdb
            ],
        )?;
        let id = tx.last_insert_rowid();
        for s in &j.failing_suites {
            tx.execute(
                "INSERT INTO job_suites (job_id, suite) VALUES (?1, ?2)",
                params![id, s],
            )?;
        }
        tx.commit()
    }

    /// Every distinct cwd with its latest requester, and every distinct command that names a `cacheDirectory`: where
    /// the Cleanup page looks for jest caches.
    pub fn job_paths(&self) -> Vec<crate::folders::JobPath> {
        let c = self.conn();
        let run = || -> rusqlite::Result<Vec<crate::folders::JobPath>> {
            let mut st = c.prepare_cached(
                "SELECT DISTINCT cwd, requester, command FROM jobs
                 WHERE id IN (SELECT MAX(id) FROM jobs GROUP BY cwd) OR command LIKE '%cacheDirectory%'",
            )?;
            let rows = st.query_map([], |r| {
                Ok(crate::folders::JobPath {
                    cwd: r.get(0)?,
                    requester: r.get(1)?,
                    command: r.get(2)?,
                })
            })?;
            rows.collect()
        };
        log_err("job_paths", run())
    }

    /// (seconds, runs) of the released jobs by `stat_key`, per label and per kind; `lib.rs` reads it into
    /// `Core::job_stats` at start.
    pub fn job_averages(&self) -> HashMap<String, (f64, f64)> {
        let c = self.conn();
        let run = || -> rusqlite::Result<HashMap<String, (f64, f64)>> {
            let mut st = c.prepare_cached(
                "SELECT kind, command, label, rdb, suites_total, duration_secs FROM jobs
                 WHERE end_reason = 'released'",
            )?;
            let mut rows = st.query([])?;
            // (seconds, runs) per key.
            let mut sums: HashMap<String, (f64, f64)> = HashMap::new();
            while let Some(r) = rows.next()? {
                let Some(kind) = kind_of(&r.get::<_, String>(0)?) else {
                    continue;
                };
                let command: String = r.get(1)?;
                let label: Option<String> = r.get(2)?;
                let rdb = is_rdb(r.get(3)?, &command);
                let label = label_of(label.as_deref(), &command, r.get(4)?);
                let secs: f64 = r.get(5)?;
                for l in [label.as_str(), ""] {
                    let sum = sums.entry(stat_key(kind, rdb, l)).or_default();
                    *sum = (sum.0 + secs, sum.1 + 1.0);
                }
            }
            Ok(sums)
        };
        log_err("job_averages", run())
    }

    /// The suite count of the newest job of this command that had one (the expected total for progress).
    pub fn last_suite_total(&self, command: &str) -> Option<u32> {
        let c = self.conn();
        let r = c.query_row(
            "SELECT suites_total FROM jobs WHERE command = ?1 AND suites_total > 0 ORDER BY id DESC LIMIT 1",
            params![command],
            |r| r.get::<_, u32>(0),
        );
        match r {
            Ok(n) => Some(n),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => {
                eprintln!("testdeck: history last_suite_total: {e}");
                None
            }
        }
    }
}

fn log_err<T: Default>(what: &str, r: rusqlite::Result<T>) -> T {
    r.unwrap_or_else(|e| {
        eprintln!("testdeck: history {what}: {e}");
        T::default()
    })
}

impl JobSink for History {
    fn last_suite_total(&self, command: &str) -> Option<u32> {
        History::last_suite_total(self, command)
    }

    fn record(&self, job: &FinishedJob) {
        if let Err(e) = self.insert(job) {
            eprintln!(
                "testdeck: history record failed for ticket {}: {e}",
                job.ticket
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(command: &str, secs: f64, label: Option<&str>) -> FinishedJob {
        FinishedJob {
            ticket: 1,
            kind: Kind::Jest,
            requester: "test".into(),
            command: command.into(),
            cwd: String::new(),
            workers: 1,
            started_unix: 0.0,
            ended_unix: secs,
            duration_secs: secs,
            exit_code: Some(0),
            end_reason: EndReason::Released,
            passed: None,
            failed: None,
            suites_total: None,
            failing_suites: Vec::new(),
            label: label.map(Into::into),
            rdb: false,
        }
    }

    #[test]
    fn durations_are_averaged_by_label_and_by_kind_in_an_old_database_too() {
        let path = std::env::temp_dir().join(format!("td-history-{}.db", std::process::id()));
        let _scratch_path = crate::mirror::Scratch(path.clone());
        let _ = std::fs::remove_file(&path);
        // A database of an earlier release has no label and rdb columns; the second open finds them added.
        Connection::open(&path)
            .unwrap()
            .execute_batch(SCHEMA)
            .unwrap();
        History::open(&path).unwrap();
        let h = History::open(&path).unwrap();
        // The scratch arguments differ between runs, the test path does not.
        h.record(&job("bash /a/jt.sh --rdb db/a.test.ts /tmp/1", 10.0, None));
        h.record(&job("bash /b/jt.sh --rdb db/a.test.ts /tmp/2", 30.0, None));
        h.record(&job("npx jest", 100.0, Some("all")));
        let avg: HashMap<_, _> = h
            .job_averages()
            .into_iter()
            .map(|(k, (secs, runs))| (k, secs / runs))
            .collect();
        assert_eq!(avg[&stat_key(Kind::Jest, true, "db/a.test.ts")], 20.0);
        assert_eq!(avg[&stat_key(Kind::Jest, true, "")], 20.0);
        assert_eq!(avg[&stat_key(Kind::Jest, false, "all")], 100.0);
        assert_eq!(label_of(None, "jt.sh --files-from x", Some(4)), "4 files");
        drop(h);
        let _ = std::fs::remove_file(&path);
    }
}
