//! What Testdeck needs from the scripts agents run: whether each one is there and current enough for this broker.
//! The scripts belong to the claude-team-setup repository; this add-on only reads them and writes nothing under
//! `~/.claude`. Also the two helpers other modules share: the atomic file write and the Git Bash path.
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The scripts the AI setup section lists, by folder (`gate` or `hooks`) and name.
pub const SCRIPTS: [(&str, &str); 7] = [
    ("gate", "jt.sh"),
    ("gate", "heavy.sh"),
    ("gate", "gate.sh"),
    ("gate", "rdb-lock.sh"),
    ("gate", "testdeck-client.sh"),
    ("gate", "testdeck-sequencer.js"),
    ("hooks", "test-queue-wrap.js"),
];

/// What a current copy of a script contains outside its `#` comment lines, and what a copy without it does wrong.
const CURRENT: [(&str, &str, &str); 2] = [
    // The JSON field as the client's bash string writes it into the request body.
    ("testdeck-client.sh", r#"\"label\":"#, "Sends no job label."),
    (
        "test-queue-wrap.js",
        "free_cores",
        "Reads free slots, which the broker no longer sends.",
    ),
];

#[derive(Clone, Debug)]
pub struct Dirs {
    pub gate: PathBuf,
    pub claude: PathBuf,
}

impl Dirs {
    /// `TESTDECK_CLAUDE_DIR` and `TESTDECK_GATE_DIR`, else `~/.claude` and `<claude dir>/gate`.
    pub fn from_env() -> Self {
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .unwrap_or_default();
        let claude = std::env::var_os("TESTDECK_CLAUDE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".claude"));
        let gate = std::env::var_os("TESTDECK_GATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| claude.join("gate"));
        Self { gate, claude }
    }

    fn path(&self, folder: &str, name: &str) -> PathBuf {
        match folder {
            "hooks" => self.claude.join("hooks").join(name),
            _ => self.gate.join(name),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Present,
    Missing,
    /// There, but lacks something this broker works with.
    Older(&'static str),
    /// The hook file is there, but settings.json does not run it.
    Unregistered,
}

#[derive(Clone, Debug)]
pub struct Script {
    /// "gate/jt.sh".
    pub name: String,
    pub status: Status,
}

/// Reads each script. Call it off the UI thread.
pub fn check(dirs: &Dirs) -> Vec<Script> {
    SCRIPTS
        .iter()
        .map(|&(folder, name)| {
            let status = match std::fs::read(dirs.path(folder, name)) {
                Err(_) => Status::Missing,
                Ok(bytes) => {
                    let text = String::from_utf8_lossy(&bytes);
                    match CURRENT.iter().find(|(n, ..)| *n == name) {
                        Some(&(_, word, why)) if !in_code(&text, word) => Status::Older(why),
                        _ if folder == "hooks" && !registered(&dirs.claude) => Status::Unregistered,
                        _ => Status::Present,
                    }
                }
            };
            Script {
                name: format!("{folder}/{name}"),
                status,
            }
        })
        .collect()
}

fn in_code(text: &str, word: &str) -> bool {
    text.lines()
        .any(|l| !l.trim_start().starts_with('#') && l.contains(word))
}

/// A PreToolUse entry of settings.json whose matcher covers Bash and that runs test-queue-wrap.js.
fn registered(claude: &Path) -> bool {
    std::fs::read_to_string(claude.join("settings.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.pointer("/hooks/PreToolUse")?.as_array().cloned())
        .is_some_and(|entries| {
            entries.iter().any(|e| {
                e["matcher"].as_str().is_some_and(|m| m.contains("Bash"))
                    && e["hooks"].as_array().is_some_and(|hs| {
                        hs.iter().any(|h| {
                            h["command"]
                                .as_str()
                                .is_some_and(|c| c.contains("test-queue-wrap.js"))
                        })
                    })
            })
        })
}

/// Writes through `<name>.new` and a rename, so a crash cannot leave half a file.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".new");
    let tmp = path.with_file_name(name);
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// Git Bash under Program Files.
pub(crate) fn git_bash() -> Option<PathBuf> {
    ["ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|p| PathBuf::from(p).join("Git").join("bin").join("bash.exe"))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch `.claude` folder; nothing here touches the real one.
    #[test]
    fn each_script_reads_present_missing_or_older_and_nothing_is_written() {
        let claude = std::env::temp_dir().join(format!("testdeck-ai-{}", std::process::id()));
        let _scratch_claude = crate::mirror::Scratch(claude.clone());
        let _ = std::fs::remove_dir_all(&claude);
        let dirs = Dirs {
            gate: claude.join("gate"),
            claude: claude.clone(),
        };
        std::fs::create_dir_all(&dirs.gate).unwrap();
        std::fs::create_dir_all(claude.join("hooks")).unwrap();
        std::fs::write(dirs.gate.join("jt.sh"), "x").unwrap();
        // The bare word, and the field in a comment only, prove nothing.
        let old = r#"label=x
  # body+=",\"label\":1"
"#;
        std::fs::write(dirs.gate.join("testdeck-client.sh"), old).unwrap();
        std::fs::write(claude.join("hooks/test-queue-wrap.js"), "st.free_cores").unwrap();
        let of = |name: &str| {
            let all = check(&dirs);
            all.into_iter().find(|s| s.name == name).unwrap().status
        };
        assert_eq!(of("gate/jt.sh"), Status::Present);
        assert_eq!(of("gate/heavy.sh"), Status::Missing);
        assert_eq!(
            of("gate/testdeck-client.sh"),
            Status::Older("Sends no job label.")
        );
        assert_eq!(of("hooks/test-queue-wrap.js"), Status::Unregistered);
        std::fs::write(
            claude.join("settings.json"),
            r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"command":"node test-queue-wrap.js"}]}]}}"#,
        )
        .unwrap();
        let current = r#"body+=",\"label\":\"$l\"""#;
        std::fs::write(dirs.gate.join("testdeck-client.sh"), current).unwrap();
        assert_eq!(of("hooks/test-queue-wrap.js"), Status::Present);
        assert_eq!(of("gate/testdeck-client.sh"), Status::Present);
        std::fs::write(claude.join("hooks/test-queue-wrap.js"), "st.free_slots").unwrap();
        assert!(matches!(of("hooks/test-queue-wrap.js"), Status::Older(_)));
        assert_eq!(std::fs::read_dir(&dirs.gate).unwrap().count(), 2);
        let _ = std::fs::remove_dir_all(&claude);
    }
}
