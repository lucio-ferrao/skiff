//! Bringing the sessions back after the machine restarts, as they were: zmx keeps a session only
//! while its processes live. `skiff save` (every minute, by a timer) writes down the directory of
//! each live session and the Claude conversation in it; `skiff restore` (at login) starts again
//! those of an earlier boot, in that directory, typing `claude --resume <id>` into the shell, so
//! leaving Claude leaves the shell there.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::zmx;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Saved {
    /// The boot it was last seen live in. One seen in this boot and no longer live ended on
    /// purpose; one of an earlier boot waits for `skiff restore`.
    pub boot: String,
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude: Option<Conversation>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Conversation {
    pub id: String,
    /// Where Claude runs, which is where `--resume` finds the conversation.
    pub cwd: Option<String>,
}

fn path() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("skiff/sessions.json")
}

fn load() -> BTreeMap<String, Saved> {
    std::fs::read(path())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Writes through a temporary file, so a reader never sees half of it.
fn store(saved: &BTreeMap<String, Saved>) -> io::Result<()> {
    let path = path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, serde_json::to_vec_pretty(saved)?)?;
    std::fs::rename(temporary, path)
}

fn boot_id() -> io::Result<String> {
    Ok(std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
        .trim()
        .to_owned())
}

/// The sessions live now, and those of earlier boots not yet restored.
fn merge(
    previous: BTreeMap<String, Saved>,
    live: BTreeMap<String, Saved>,
    boot: &str,
) -> BTreeMap<String, Saved> {
    let mut saved = previous;
    saved.retain(|name, entry| entry.boot != boot && !live.contains_key(name));
    saved.extend(live);
    saved
}

pub fn save() -> io::Result<()> {
    let boot = boot_id()?;
    let processes = crate::procs::Processes::read();
    let live = zmx::list()?
        .into_iter()
        .map(|session| {
            let claude = session
                .pid
                .and_then(|shell| crate::session::claude_conversation(&processes, shell))
                .map(|(id, cwd)| Conversation { id, cwd });
            let entry = Saved {
                boot: boot.clone(),
                cwd: session.cwd,
                claude,
            };
            (session.name, entry)
        })
        .collect();
    let previous = load();
    let saved = merge(previous.clone(), live, &boot);
    if saved == previous {
        return Ok(());
    }
    store(&saved)
}

/// A conversation id typed into a shell: only what Claude's ids are made of.
fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn restore() -> io::Result<()> {
    let boot = boot_id()?;
    let live = zmx::list()?
        .into_iter()
        .map(|session| session.name)
        .collect::<Vec<_>>();
    let mut saved = load();
    let mut restored = BTreeMap::new();
    for (name, entry) in &saved {
        if entry.boot == boot || live.contains(name) {
            continue;
        }
        let claude = entry.claude.as_ref().filter(|claude| safe_id(&claude.id));
        let cwd = claude
            .and_then(|claude| claude.cwd.as_deref())
            .or(entry.cwd.as_deref())
            .map(PathBuf::from)
            .filter(|dir| dir.is_dir());
        if let Err(err) = zmx::start_in(name, cwd.as_deref()) {
            eprintln!("skiff: {name}: {err}");
            continue;
        }
        if let Some(claude) = claude
            && let Err(err) = zmx::send(name, &format!("claude --resume {}\r", claude.id))
        {
            eprintln!("skiff: {name}: {err}");
        }
        println!("{name}");
        restored.insert(name.clone(), Saved { boot: boot.clone(), ..entry.clone() });
    }
    // those that could not start again are not tried at every login
    saved.retain(|_, entry| entry.boot == boot);
    saved.extend(restored);
    store(&saved)?;
    crate::store::mark_changed();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(boot: &str) -> Saved {
        Saved { boot: boot.into(), cwd: Some("/x".into()), claude: None }
    }

    #[test]
    fn keeps_earlier_boots_and_drops_those_that_ended_in_this_one() {
        let previous = BTreeMap::from([
            ("old".to_owned(), entry("a")),
            ("ended".to_owned(), entry("b")),
            ("alive".to_owned(), entry("b")),
        ]);
        let live = BTreeMap::from([("alive".to_owned(), entry("b")), ("new".to_owned(), entry("b"))]);
        let merged = merge(previous, live, "b");
        assert_eq!(merged.keys().collect::<Vec<_>>(), ["alive", "new", "old"]);
        assert_eq!(merged["old"].boot, "a");
    }

    #[test]
    fn ids_typed_into_the_shell_are_plain() {
        assert!(safe_id("0b5c2f9e-1d2a-4c3b-9e8f-7a6b5c4d3e2f"));
        assert!(!safe_id("x; rm -r ~"));
        assert!(!safe_id(""));
    }
}
