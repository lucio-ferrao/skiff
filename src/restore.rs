//! Bringing the sessions back after the machine restarts, as they were: zmx keeps a session only
//! while its processes live. `skiff save` (every minute, by a timer) writes down the directory of
//! each live session and the Claude conversation in it; `skiff restore` (at login) starts again
//! those of an earlier boot, in that directory, typing `claude --resume <id>` (or
//! `omp --resume=<id>`) into the shell, so leaving the agent leaves the shell there. An `ssh` run
//! from the shell is typed back without Enter: most hosts ask for an approval on the phone, so
//! the connection waits until the user opens the session and presses it.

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
    /// The omp conversation, whose id the skiff extension for omp puts in the session's `omp`
    /// label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omp: Option<Conversation>,
    /// An `ssh` the shell ran, whose connection does not survive the restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<Ssh>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Ssh {
    pub args: Vec<String>,
    pub cwd: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Conversation {
    pub id: String,
    /// Where the agent runs, which is where `--resume` finds the conversation.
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
            // the label stays after omp ends: it counts while omp runs
            let omp = session.label("omp").zip(session.pid).and_then(|(id, shell)| {
                crate::session::omp_cwd(&processes, shell).map(|cwd| Conversation {
                    id: id.to_owned(),
                    cwd: Some(cwd),
                })
            });
            let ssh = session.pid.and_then(|shell| {
                crate::session::ssh_command(&processes, shell)
                    .map(|(args, cwd)| Ssh { args, cwd })
            });
            let entry = Saved {
                boot: boot.clone(),
                cwd: session.cwd,
                claude,
                omp,
                ssh,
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

/// A conversation id typed into a shell: only what Claude's and omp's ids are made of.
fn safe_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// [args] as a line for the shell: plain arguments as they are, the others in single quotes; None
/// when one holds a line break, which would run what follows it.
fn shell_line(args: &[String]) -> Option<String> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "@%+=:,./_-".contains(c);
    let quoted = args
        .iter()
        .map(|arg| {
            if arg.contains(['\n', '\r']) {
                None
            } else if !arg.is_empty() && arg.chars().all(plain) {
                Some(arg.clone())
            } else {
                Some(format!("'{}'", arg.replace('\'', "'\\''")))
            }
        })
        .collect::<Option<Vec<_>>>()?;
    (!quoted.is_empty()).then(|| quoted.join(" "))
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
        let omp = entry.omp.as_ref().filter(|omp| safe_id(&omp.id));
        let ssh = entry
            .ssh
            .as_ref()
            .and_then(|ssh| Some((ssh.cwd.as_deref(), shell_line(&ssh.args)?)));
        // the command to type and the directory to type it in
        let resume = match (claude, omp, ssh) {
            (Some(claude), _, _) => Some((
                claude.cwd.as_deref(),
                format!("claude --resume {}\r", claude.id),
            )),
            (None, Some(omp), _) => Some((omp.cwd.as_deref(), format!("omp --resume={}\r", omp.id))),
            (None, None, ssh) => ssh,
        };
        let cwd = resume
            .as_ref()
            .and_then(|(cwd, _)| *cwd)
            .or(entry.cwd.as_deref())
            .map(PathBuf::from)
            .filter(|dir| dir.is_dir());
        if let Err(err) = zmx::start_in(name, cwd.as_deref()) {
            eprintln!("skiff: {name}: {err}");
            continue;
        }
        if let Some((_, command)) = &resume
            && let Err(err) = zmx::send(name, command)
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
        Saved { boot: boot.into(), cwd: Some("/x".into()), claude: None, omp: None, ssh: None }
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

    #[test]
    fn ssh_arguments_are_quoted_for_the_shell() {
        let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        assert_eq!(shell_line(&args(&["ssh", "dograh"])).unwrap(), "ssh dograh");
        assert_eq!(
            shell_line(&args(&["ssh", "-t", "bo.solx.pt", "sudo su - play7"])).unwrap(),
            "ssh -t bo.solx.pt 'sudo su - play7'"
        );
        assert_eq!(shell_line(&args(&["ssh", "h", "it's"])).unwrap(), "ssh h 'it'\\''s'");
        assert_eq!(shell_line(&args(&["ssh", "h", "a\nrm"])), None);
    }
}
