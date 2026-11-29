//! Live progress of running jest jobs: reads the job's log incrementally and counts finished suites.
use crate::broker::resolve_glob;
use crate::scheduler::Ticket;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::time::SystemTime;

/// At most this much new log is read per poll, so a huge log cannot stall the tick.
const MAX_READ: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, Default, Serialize)]
pub struct JobProgress {
    /// Suites that printed a `PASS` or `FAIL` line.
    pub done: u32,
    /// Expected suite total: the `testdeck: suites N` line in the log, else the last run of the same command.
    pub expected: Option<u32>,
    /// Failing suite paths in the order they appeared.
    pub failing: Vec<String>,
    /// Size of the log in bytes (the stall guard watches it grow).
    #[serde(skip)]
    pub log_len: u64,
}

#[derive(Default)]
struct LogState {
    /// The pattern `path` came from.
    glob: String,
    path: Option<PathBuf>,
    /// `path` was written after the grant, so it is this run's log: no need to list the folder again.
    settled: bool,
    len: u64,
    offset: u64,
    seen: HashSet<String>,
    failing: Vec<String>,
    expected: Option<u32>,
    looked_up_history: bool,
}

#[derive(Default)]
pub struct Tracker {
    logs: HashMap<Ticket, LogState>,
}

impl Tracker {
    /// Reads the new part of the job's log and returns the counts so far. The folder of a `*` pattern is listed only
    /// until it yields a log written since `granted`, and again when that file disappears or the pattern changes.
    pub fn poll(
        &mut self,
        ticket: Ticket,
        log_glob: Option<&str>,
        granted: SystemTime,
        last_total: impl FnOnce() -> Option<u32>,
    ) -> JobProgress {
        let st = self.logs.entry(ticket).or_default();
        if let Some(glob) = log_glob {
            let cached =
                st.settled && st.glob == glob && st.path.as_ref().is_some_and(|p| p.exists());
            if !cached {
                let path = resolve_glob(glob);
                if path.is_some() && st.path != path {
                    // A nested jt.sh can switch to its own log dir; start over on the new file.
                    *st = LogState {
                        path,
                        expected: st.expected,
                        looked_up_history: st.looked_up_history,
                        ..Default::default()
                    };
                }
                st.glob = glob.to_string();
                // An older file may be left by an earlier process with the same pid.
                st.settled = st.path.as_ref().is_some_and(|p| {
                    p.metadata()
                        .and_then(|m| m.modified())
                        .is_ok_and(|m| m >= granted)
                });
            }
            read_new(st);
        }
        // Until the log names its suite count, the last run of the same command is the best guess.
        if st.expected.is_none() && !st.looked_up_history {
            st.looked_up_history = true;
            st.expected = last_total();
        }
        JobProgress {
            done: st.seen.len() as u32,
            expected: st.expected,
            failing: st.failing.clone(),
            log_len: st.len,
        }
    }

    /// Forget tickets that are no longer running.
    pub fn retain(&mut self, live: &HashSet<Ticket>) {
        self.logs.retain(|t, _| live.contains(t));
    }
}

/// Reads whole new lines since `st.offset` and updates the counts; a partial last line waits for the next poll.
fn read_new(st: &mut LogState) {
    let Some(path) = st.path.clone() else { return };
    let Ok(mut f) = std::fs::File::open(&path) else {
        return;
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    st.len = len;
    if len < st.offset {
        // Truncated or replaced: count again from the start.
        st.offset = 0;
        st.seen.clear();
        st.failing.clear();
    }
    if len == st.offset || f.seek(SeekFrom::Start(st.offset)).is_err() {
        return;
    }
    let mut buf = Vec::new();
    if f.take(MAX_READ).read_to_end(&mut buf).is_err() {
        return;
    }
    let Some(end) = buf.iter().rposition(|&b| b == b'\n') else {
        return;
    };
    st.offset += end as u64 + 1;
    for line in String::from_utf8_lossy(&buf[..end]).lines() {
        let line = strip_ansi(line);
        // testdeck-sequencer.js (claude-team-setup) prints how many suites this run has before the first one starts.
        if let Some(n) = line
            .strip_prefix("testdeck: suites ")
            .and_then(|n| n.trim().parse().ok())
        {
            st.expected = Some(n);
            continue;
        }
        let (pass, rest) = match (line.strip_prefix("PASS "), line.strip_prefix("FAIL ")) {
            (Some(r), _) => (true, r),
            (_, Some(r)) => (false, r),
            _ => continue,
        };
        let suite = rest.trim().to_string();
        if suite.is_empty() {
            continue;
        }
        // jest prints every FAIL again in its summary, so a suite counts once.
        st.seen.insert(suite.clone());
        if !pass && !st.failing.contains(&suite) {
            st.failing.push(suite);
        }
    }
}

/// Drops ANSI escape sequences (`ESC [ ... final byte`) so colored `PASS`/`FAIL` markers still match.
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            for n in chars.by_ref() {
                if ('@'..='~').contains(&n) {
                    break;
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn the_log_pattern_is_listed_until_it_finds_this_runs_log_then_cached() {
        let root = std::env::temp_dir().join(format!("td-progress-{}", std::process::id()));
        let _scratch_root = crate::mirror::Scratch(root.clone());
        let _ = std::fs::remove_dir_all(&root);
        let log = |dir: &str, text: &str| {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            let p = root.join(dir).join("jest.log");
            std::fs::write(&p, text).unwrap();
            p
        };
        let glob = root.join("jt-7-*").join("jest.log");
        let glob = glob.to_str().unwrap();
        let now = SystemTime::now();
        let granted = now - Duration::from_secs(60);
        // A folder left by an earlier process with the same pid.
        let old = log("jt-7-1", "PASS old.test.ts\n");
        std::fs::File::options()
            .write(true)
            .open(old)
            .unwrap()
            .set_modified(now - Duration::from_secs(3600))
            .unwrap();
        let mut t = Tracker::default();
        assert_eq!(t.poll(1, Some(glob), granted, || Some(9)).done, 1);
        // This run's folder appears: it is found.
        std::thread::sleep(Duration::from_millis(20));
        let mine = log("jt-7-2", "PASS a.test.ts\nFAIL b.test.ts\n");
        let p = t.poll(1, Some(glob), granted, || None);
        assert_eq!((p.done, p.expected, p.failing.len()), (2, Some(9), 1));
        assert!(p.log_len > 0);
        // A newer match does not move a settled log: the folder is not listed again.
        std::thread::sleep(Duration::from_millis(50));
        log("jt-7-3", "");
        assert_eq!(t.poll(1, Some(glob), granted, || None).done, 2);
        // The file disappears: listed again.
        std::fs::remove_file(mine).unwrap();
        assert_eq!(t.poll(1, Some(glob), granted, || None).done, 0);
        // The client names an exact path.
        let exact = log("exact", "PASS c.test.ts\n");
        assert_eq!(t.poll(1, exact.to_str(), granted, || None).done, 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
