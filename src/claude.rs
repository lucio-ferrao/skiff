//! Claude Code's records of its own processes, for a conversation it has moved into its background
//! service: there the agent's environment is that service's, from wherever it started, and its
//! $ZMX_SESSION names the wrong session.

use std::path::PathBuf;

/// The background conversation this process runs for, if it does. Claude Code keeps a record per
/// process in `~/.claude/sessions/<pid>.json`; the nearest one above this process says whether it
/// is a background one (`kind`), and its conversation (`jobId`). None outside one, or when the
/// records are not there or no longer like this.
pub fn background_job() -> Option<String> {
    let dir = sessions_dir()?;
    let mut pid = std::process::id() as u64;
    for _ in 0..16 {
        pid = parent(pid)?;
        if let Some(record) = record(&dir.join(format!("{pid}.json"))) {
            return (record["kind"].as_str() == Some("bg"))
                .then(|| record["jobId"].as_str().map(str::to_owned))
                .flatten();
        }
    }
    None
}

/// The zmx session of the terminal showing background conversation [job]: the record of the
/// process showing it has the same `parkedJobId`. None when no terminal shows it.
pub fn shown_session(job: &str) -> Option<String> {
    let dir = sessions_dir()?;
    let shower = std::fs::read_dir(&dir)
        .ok()?
        .filter_map(|entry| record(&entry.ok()?.path()))
        .filter(|record| record["parkedJobId"].as_str() == Some(job))
        .filter_map(|record| {
            let pid = record["pid"].as_u64()?;
            // the same process, not another one given its pid since
            let started = record["procStart"].as_str()?;
            (start_time(pid)? == started).then_some((pid, record["updatedAt"].as_u64().unwrap_or(0)))
        })
        .max_by_key(|(_, updated)| *updated)?
        .0;
    std::fs::read(format!("/proc/{shower}/environ"))
        .ok()?
        .split(|byte| *byte == 0)
        .find_map(|entry| entry.strip_prefix(b"ZMX_SESSION="))
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
}

fn sessions_dir() -> Option<PathBuf> {
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))?;
    Some(config.join("sessions"))
}

fn record(path: &std::path::Path) -> Option<serde_json::Value> {
    if path.extension()? != "json" {
        return None;
    }
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// The fields of /proc/<pid>/stat after the command name, which may hold spaces and parentheses.
fn stat_fields(pid: u64) -> Option<Vec<String>> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after = &stat[stat.rfind(')')? + 1..];
    Some(after.split_whitespace().map(str::to_owned).collect())
}

fn parent(pid: u64) -> Option<u64> {
    stat_fields(pid)?.get(1)?.parse().ok().filter(|parent| *parent > 1)
}

/// When the process started, in clock ticks since boot, as Claude records it (`procStart`).
fn start_time(pid: u64) -> Option<String> {
    stat_fields(pid)?.get(19).cloned()
}
