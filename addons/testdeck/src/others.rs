//! "Other programs" by name: the processes that are in no Testdeck job, grouped as the agents that run them (Claude,
//! Codex, other agent CLIs), then the largest programs by image name, then the rest. `group` is pure; `ProcSampler`
//! reads the process list at most every 5 s. Only fixed group names and image names leave this module, never a command
//! line, a path or an argument (agents read `/status`).
use crate::scheduler::Secs;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

/// The process list is read at most this often.
pub const EVERY_SECS: Secs = 5.0;
/// How many ordinary programs get their own line.
const TOP: usize = 4;
const REST: &str = "Everything else";
/// Parent links followed per process; a longer chain is a reused pid or a loop.
const DEPTH: usize = 64;

/// One agent group: its image names, and the substrings of a `node` command line that mean it runs there.
struct Agent {
    name: &'static str,
    images: &'static [&'static str],
    node_cmd: &'static [&'static str],
}

/// In output order. A process belongs to the nearest ancestor (itself included) that matches one row.
const AGENTS: &[Agent] = &[
    Agent {
        name: "Claude",
        images: &["claude.exe"],
        node_cmd: &["@anthropic-ai/claude-code"],
    },
    Agent {
        name: "Codex",
        images: &["codex.exe", "codex-windows-sandbox-service.exe"],
        node_cmd: &["@openai/codex"],
    },
    Agent {
        name: "Other agents",
        images: &[
            "gemini.exe",
            "opencode.exe",
            "cursor-agent.exe",
            "aider.exe",
            "copilot.exe",
            "t3 code.exe",
            "t3 code (beta).exe",
            "t3code.exe",
        ],
        node_cmd: &[
            "@google/gemini-cli",
            "opencode-ai",
            "@github/copilot",
            "cursor-agent",
        ],
    },
];

#[derive(Clone, Debug, Default)]
pub struct Proc {
    pub pid: u32,
    pub parent: Option<u32>,
    /// Image name, as the OS gives it (`claude.exe`).
    pub name: String,
    /// The command line; only read for a `node` process, so the sampler leaves it empty for the others.
    pub cmd: String,
    pub cores: f32,
    pub ram_mb: f32,
    /// Start time in unix seconds (0 = unknown). A parent that started after its child is a reused pid.
    pub start: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Group {
    pub name: String,
    pub cores: f32,
    pub ram_gb: f32,
}

/// The one image whose command line says which agent it runs; the sampler reads the command line of these only.
fn is_node(name: &str) -> bool {
    matches!(name.to_lowercase().as_str(), "node.exe" | "node")
}

fn agent_of(p: &Proc) -> Option<usize> {
    let name = p.name.to_lowercase();
    let node = is_node(&name);
    let cmd = if node {
        p.cmd.to_lowercase().replace('\\', "/")
    } else {
        String::new()
    };
    AGENTS.iter().position(|a| {
        a.images.contains(&name.as_str()) || (node && a.node_cmd.iter().any(|n| cmd.contains(n)))
    })
}

/// Where `p` counts: Some(Some(agent)) for an agent group, Some(None) for itself, None for no group at all (it or an
/// ancestor is in `skip`). The walk ends at a parent that started after its child (a reused pid).
fn owner(p: &Proc, by_pid: &HashMap<u32, &Proc>, skip: &HashSet<u32>) -> Option<Option<usize>> {
    let mut seen = HashSet::new();
    let mut at = p;
    for _ in 0..DEPTH {
        if skip.contains(&at.pid) {
            return None;
        }
        if let Some(a) = agent_of(at) {
            return Some(Some(a));
        }
        if !seen.insert(at.pid) {
            break;
        }
        match at.parent.and_then(|id| by_pid.get(&id)) {
            // Windows keeps a dead parent's pid: one that started after its child is another process. A start of 0
            // is unknown (no handle), so that link is followed.
            Some(next) if next.start == 0 || at.start == 0 || next.start <= at.start => at = next,
            Some(_) => break,
            None => break,
        }
    }
    Some(None)
}

fn program(name: &str) -> String {
    let lower = name.to_lowercase();
    let base = lower.strip_suffix(".exe").unwrap_or(&lower);
    if base.is_empty() { "unknown" } else { base }.to_string()
}

/// The groups, agents first, then the 4 largest programs by RAM, then everything else.
pub fn group(procs: &[Proc], skip: &HashSet<u32>, self_pid: u32) -> Vec<Group> {
    let mut skip = skip.clone();
    skip.insert(self_pid);
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let mut agents = vec![(0.0_f32, 0.0_f32, 0_u32); AGENTS.len()];
    let mut programs: HashMap<String, (f32, f32)> = HashMap::new();
    for p in procs {
        match owner(p, &by_pid, &skip) {
            None => {}
            Some(Some(a)) => {
                agents[a].0 += p.cores;
                agents[a].1 += p.ram_mb;
                agents[a].2 += 1;
            }
            Some(None) => {
                let e = programs.entry(program(&p.name)).or_default();
                e.0 += p.cores;
                e.1 += p.ram_mb;
            }
        }
    }
    let group = |name: &str, cores: f32, ram_mb: f32| Group {
        name: name.to_string(),
        cores,
        ram_gb: ram_mb / 1024.0,
    };
    let mut out: Vec<Group> = AGENTS
        .iter()
        .zip(agents)
        .filter(|(_, a)| a.2 > 0)
        .map(|(a, (cores, ram, _))| group(a.name, cores, ram))
        .collect();
    let mut rows: Vec<_> = programs.into_iter().collect();
    rows.sort_by(|a, b| b.1 .1.total_cmp(&a.1 .1).then_with(|| a.0.cmp(&b.0)));
    let rest = rows.split_off(TOP.min(rows.len()));
    out.extend(rows.into_iter().map(|(n, (c, r))| group(&n, c, r)));
    if !rest.is_empty() {
        let (cores, ram) = rest
            .iter()
            .fold((0.0, 0.0), |s, r| (s.0 + r.1 .0, s.1 + r.1 .1));
        out.push(group(REST, cores, ram));
    }
    out
}

type Reader = Box<dyn FnMut() -> Vec<Proc> + Send>;

/// Reads the process list at most every `EVERY_SECS`; `now` comes from the broker clock, so tests drive it.
pub struct ProcSampler {
    read: Reader,
    last: Option<Secs>,
}

impl ProcSampler {
    pub fn new(read: impl FnMut() -> Vec<Proc> + Send + 'static) -> Self {
        Self {
            read: Box::new(read),
            last: None,
        }
    }

    /// The real process list. Cores come from sysinfo's `cpu_usage` between two reads (0 on the first), RAM is the
    /// working set. Only `node` processes get their command line read (a second, small refresh), the one image whose
    /// agent shows there.
    pub fn system() -> Self {
        let mut sys = System::new();
        Self::new(move || {
            let kind = ProcessRefreshKind::nothing().with_cpu().with_memory();
            sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
            // The command line is read, and kept by sysinfo, for node processes only.
            let node_pids: Vec<Pid> = sys
                .processes()
                .iter()
                .filter(|(_, p)| is_node(&p.name().to_string_lossy()))
                .map(|(&pid, _)| pid)
                .collect();
            let cmd_kind = ProcessRefreshKind::nothing().with_cmd(UpdateKind::OnlyIfNotSet);
            sys.refresh_processes_specifics(ProcessesToUpdate::Some(&node_pids), false, cmd_kind);
            sys.processes()
                .iter()
                // Pid 0 is the idle process: its "CPU" is the idle time.
                .filter(|(pid, _)| pid.as_u32() != 0)
                .map(|(pid, p)| {
                    let name = p.name().to_string_lossy().into_owned();
                    let cmd = if is_node(&name) {
                        let args: Vec<_> = p.cmd().iter().map(|a| a.to_string_lossy()).collect();
                        args.join(" ")
                    } else {
                        String::new()
                    };
                    Proc {
                        pid: pid.as_u32(),
                        parent: p.parent().map(|p| p.as_u32()),
                        name,
                        cmd,
                        cores: p.cpu_usage() / 100.0,
                        ram_mb: p.memory() as f32 / (1024.0 * 1024.0),
                        start: p.start_time(),
                    }
                })
                .collect()
        })
    }

    /// No processes: tests, and runs that never look.
    pub fn fake() -> Self {
        Self::new(Vec::new)
    }

    /// The groups when a read was due, else None. `skip` is only built for a read.
    pub fn sample(
        &mut self,
        now: Secs,
        self_pid: u32,
        skip: impl FnOnce() -> HashSet<u32>,
    ) -> Option<Vec<Group>> {
        if self.last.is_some_and(|t| now - t < EVERY_SECS) {
            return None;
        }
        self.last = Some(now);
        let procs = (self.read)();
        Some(group(&procs, &skip(), self_pid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn p(pid: u32, parent: Option<u32>, name: &str, cmd: &str, cores: f32, ram_mb: f32) -> Proc {
        Proc {
            pid,
            parent,
            name: name.into(),
            cmd: cmd.into(),
            cores,
            ram_mb,
            start: 0,
        }
    }

    fn none() -> HashSet<u32> {
        HashSet::new()
    }

    fn get<'a>(groups: &'a [Group], name: &str) -> &'a Group {
        groups
            .iter()
            .find(|g| g.name == name)
            .unwrap_or_else(|| panic!("no group {name} in {groups:?}"))
    }

    fn names(groups: &[Group]) -> Vec<&str> {
        groups.iter().map(|g| g.name.as_str()).collect()
    }

    #[test]
    fn e1_claude_exe_and_a_node_running_claude_code_count_with_their_descendants_as_claude() {
        let procs = [
            p(1, Some(900), "claude.exe", "", 0.5, 1024.0),
            p(2, Some(1), "cmd.exe", "", 0.25, 512.0),
            p(3, Some(2), "git.exe", "", 0.25, 512.0),
            p(
                4,
                Some(900),
                "node.exe",
                r"node C:\Users\x\node_modules\@anthropic-ai\claude-code\cli.js",
                1.0,
                1024.0,
            ),
            p(5, Some(4), "rg.exe", "", 0.5, 1024.0),
            // A node that does something else is no agent.
            p(6, Some(900), "node.exe", "node server.js", 0.5, 1024.0),
        ];
        let g = group(&procs, &none(), 999);
        assert_eq!(g[0].name, "Claude");
        assert_eq!((g[0].cores, g[0].ram_gb), (2.5, 4.0));
        assert_eq!(get(&g, "node").ram_gb, 1.0);
    }

    #[test]
    fn e2_codex_exe_and_a_node_running_openai_codex_count_with_their_descendants_as_codex() {
        let procs = [
            p(1, None, "codex.exe", "", 0.5, 1024.0),
            p(2, Some(1), "pwsh.exe", "", 0.5, 1024.0),
            p(
                3,
                None,
                "node",
                "node /usr/lib/@openai/codex/bin.js",
                1.0,
                2048.0,
            ),
            p(4, Some(3), "cargo.exe", "", 1.0, 1024.0),
        ];
        let g = group(&procs, &none(), 999);
        assert_eq!(names(&g), ["Codex"]);
        assert_eq!((g[0].cores, g[0].ram_gb), (3.0, 5.0));
    }

    #[test]
    fn e3_other_agent_clis_and_hosts_count_as_other_agents_and_the_nearest_ancestor_wins() {
        let procs = [
            p(10, None, "T3 Code (Beta).exe", "", 0.5, 1024.0),
            p(11, Some(10), "claude.exe", "", 1.0, 1024.0),
            p(12, Some(11), "node.exe", "node mcp.js", 0.5, 1024.0),
            p(13, Some(10), "codex.exe", "", 0.25, 1024.0),
            p(20, None, "gemini.exe", "", 0.25, 1024.0),
            p(21, Some(20), "tsc.exe", "", 0.25, 1024.0),
            p(
                22,
                None,
                "node.exe",
                "node @google/gemini-cli/index.js",
                0.25,
                1024.0,
            ),
            p(23, None, "aider.exe", "", 0.25, 1024.0),
            p(24, None, "opencode.exe", "", 0.25, 1024.0),
            p(25, None, "cursor-agent.exe", "", 0.25, 1024.0),
            p(26, None, "copilot.exe", "", 0.25, 1024.0),
        ];
        let g = group(&procs, &none(), 999);
        assert_eq!(names(&g), ["Claude", "Codex", "Other agents"]);
        // Claude started by T3 Code counts as Claude, with its child.
        assert_eq!(
            (get(&g, "Claude").cores, get(&g, "Claude").ram_gb),
            (1.5, 2.0)
        );
        assert_eq!(get(&g, "Codex").ram_gb, 1.0);
        // T3 Code, gemini + child, gemini node, aider, opencode, cursor agent, copilot.
        assert_eq!(
            (
                get(&g, "Other agents").cores,
                get(&g, "Other agents").ram_gb
            ),
            (2.25, 8.0)
        );
    }

    #[test]
    fn e4_job_members_their_children_lane_mysqld_and_testdeck_itself_are_in_no_group() {
        let procs = [
            p(30, Some(1), "node.exe", "node jest", 4.0, 2048.0),
            p(31, Some(30), "node.exe", "node jest-worker", 2.0, 2048.0),
            p(40, Some(1), "mysqld.exe", "", 0.5, 1024.0),
            p(50, Some(1), "testdeck.exe", "", 0.5, 100.0),
            p(51, Some(50), "webview.exe", "", 0.5, 100.0),
            p(60, None, "notepad.exe", "", 0.25, 1024.0),
            // Claude started the job: its own process stays, the job's child does not.
            p(1, None, "claude.exe", "", 0.25, 1024.0),
        ];
        let skip: HashSet<u32> = [30, 40].into();
        let g = group(&procs, &skip, 50);
        assert_eq!(names(&g), ["Claude", "notepad"]);
        assert_eq!(get(&g, "Claude").cores, 0.25);
        assert_eq!(get(&g, "notepad").ram_gb, 1.0);
    }

    #[test]
    fn e5_programs_group_by_image_name_the_four_largest_get_a_line_the_rest_is_one() {
        let mut procs = vec![
            p(1, None, "msedge.exe", "", 0.5, 1024.0),
            p(2, None, "MSEdge.exe", "", 0.5, 1024.0),
            p(3, None, "msedge.exe", "", 0.5, 1024.0),
        ];
        for (i, (name, mb)) in [
            ("a", 2048.0),
            ("b", 512.0),
            ("c", 256.0),
            ("d", 128.0),
            ("e", 64.0),
        ]
        .into_iter()
        .enumerate()
        {
            procs.push(p(10 + i as u32, None, &format!("{name}.exe"), "", 0.25, mb));
        }
        let g = group(&procs, &none(), 999);
        assert_eq!(names(&g), ["msedge", "a", "b", "c", "Everything else"]);
        assert_eq!((g[0].cores, g[0].ram_gb), (1.5, 3.0));
        // d and e: 192 MB, 0.5 cores.
        assert_eq!((g[4].cores, g[4].ram_gb), (0.5, 0.1875));
    }

    #[test]
    fn four_programs_or_fewer_leave_no_everything_else_line() {
        let procs = [
            p(1, None, "a.exe", "", 0.0, 1.0),
            p(2, None, "b.exe", "", 0.0, 2.0),
        ];
        assert_eq!(names(&group(&procs, &none(), 999)), ["b", "a"]);
        assert!(group(&[], &none(), 999).is_empty());
    }

    #[test]
    fn a_parent_pid_reused_by_a_younger_claude_does_not_make_its_child_claude() {
        let old = Proc {
            start: 100,
            ..p(2, Some(1), "child.exe", "", 0.5, 1024.0)
        };
        // Pid 1 was the child's launcher; it died and a newer claude.exe got the pid.
        let reused = Proc {
            start: 200,
            ..p(1, None, "claude.exe", "", 0.5, 1024.0)
        };
        let g = group(&[old.clone(), reused.clone()], &none(), 999);
        assert_eq!(names(&g), ["Claude", "child"]);
        assert_eq!(get(&g, "Claude").cores, 0.5);
        // A parent that started first still owns it.
        let parent = Proc {
            start: 50,
            ..reused
        };
        assert_eq!(
            names(&group(&[old.clone(), parent], &none(), 999)),
            ["Claude"]
        );
        // A reused pid of a job member does not drop the child either.
        let member = Proc {
            start: 200,
            ..p(1, None, "x.exe", "", 0.5, 1024.0)
        };
        let g = group(&[old, member], &[1].into(), 999);
        assert_eq!(names(&g), ["child"]);
    }

    #[test]
    fn an_unknown_start_follows_the_parent_link() {
        // Start 0: sysinfo had no handle to read it, so the child still counts under its parent.
        let child = p(2, Some(1), "child.exe", "", 0.5, 1024.0);
        let claude = Proc {
            start: 200,
            ..p(1, None, "claude.exe", "", 0.5, 1024.0)
        };
        assert_eq!(names(&group(&[child, claude], &none(), 999)), ["Claude"]);
    }

    #[test]
    fn a_parent_cycle_or_a_self_parent_ends_and_counts_by_image_name() {
        let procs = [
            p(1, Some(2), "a.exe", "", 0.5, 1024.0),
            p(2, Some(1), "b.exe", "", 0.5, 1024.0),
            p(3, Some(3), "c.exe", "", 0.5, 1024.0),
        ];
        let g = group(&procs, &none(), 999);
        assert_eq!(g.len(), 3);
        assert_eq!(g.iter().map(|g| g.cores).sum::<f32>(), 1.5);
    }

    #[test]
    fn a_deep_chain_of_parents_stops_at_the_depth_limit_without_looping() {
        // 200 processes in a line, the root a Claude: the far end is past the limit and counts by name.
        let mut procs = vec![p(1, None, "claude.exe", "", 0.0, 0.0)];
        for i in 2..=200 {
            procs.push(p(i, Some(i - 1), "x.exe", "", 1.0, 0.0));
        }
        let g = group(&procs, &none(), 999);
        assert_eq!(get(&g, "Claude").cores, 63.0);
        assert_eq!(get(&g, "x").cores, 136.0);
    }

    #[test]
    fn the_groups_hold_no_command_line_path_or_argument() {
        let secret = "sk-ant-SECRET123";
        let procs = [
            p(
                1,
                None,
                "node.exe",
                &format!(r"node C:\u\x.js --token {secret}"),
                1.0,
                1.0,
            ),
            p(
                2,
                None,
                "claude.exe",
                &format!("claude --key {secret}"),
                1.0,
                1.0,
            ),
        ];
        let json = serde_json::to_string(&group(&procs, &none(), 999)).unwrap();
        assert!(!json.contains(secret) && !json.contains("x.js"), "{json}");
    }

    #[test]
    fn the_system_reader_lists_this_process_with_a_start_and_no_command_line_but_for_node() {
        let mut s = ProcSampler::system();
        let first = (s.read)();
        let me = first.iter().find(|p| p.pid == std::process::id()).unwrap();
        assert!(
            me.ram_mb > 0.0 && me.start > 0 && me.cmd.is_empty(),
            "{me:?}"
        );
        assert!(first.iter().all(|p| p.pid != 0));
        assert!(first.iter().all(|p| is_node(&p.name) || p.cmd.is_empty()));
    }

    #[test]
    fn e9_two_samples_within_five_seconds_read_the_process_list_once() {
        let reads = Arc::new(AtomicUsize::new(0));
        let seen = reads.clone();
        let mut s = ProcSampler::new(move || {
            seen.fetch_add(1, Ordering::Relaxed);
            vec![p(1, None, "a.exe", "", 1.0, 1024.0)]
        });
        let skip_built = AtomicUsize::new(0);
        let mut go = |now: Secs| {
            s.sample(now, 999, || {
                skip_built.fetch_add(1, Ordering::Relaxed);
                none()
            })
        };
        assert_eq!(go(0.0).map(|g| g.len()), Some(1));
        assert!(go(1.0).is_none());
        assert!(go(4.9).is_none());
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        assert_eq!(skip_built.load(Ordering::Relaxed), 1);
        assert!(go(5.0).is_some());
        assert_eq!(reads.load(Ordering::Relaxed), 2);
    }
}
