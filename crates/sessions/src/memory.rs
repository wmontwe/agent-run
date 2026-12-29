//! How much memory agent sessions use, to tell what limit fits: each session's peak, sampled
//! from its container's cgroup while it runs, reported when it ends and recorded, one line per
//! session, for `agent memory`. The cgroup's peak counts file cache too (files the agent and
//! its tools read), which the kernel frees when memory runs short; the agent's own memory
//! (`anon`) is what a limit must fit, so it's sampled and recorded beside it.

use podman::Podman;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// One reading of a container's memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// The cgroup's high-water mark, or its current use where the kernel keeps no peak.
    pub peak: u64,
    /// The agent's own memory now (`anon` in `memory.stat`): what the kernel can't free.
    pub own: Option<u64>,
}

/// The container's memory: `None` if it can't be read (the container stopped). The
/// container's root is read-only, so `cat` and `grep` are the image's; their output is read as
/// numbers only.
pub fn sample(podman: &Podman, container: &str) -> Option<Sample> {
    let output = podman
        .run(&[
            "exec",
            container,
            "sh",
            "-c",
            "cd /sys/fs/cgroup && { cat memory.peak 2>/dev/null || cat memory.current; } && grep '^anon ' memory.stat",
        ])
        .ok()?;
    parse_sample(&output)
}

fn parse_sample(output: &str) -> Option<Sample> {
    let mut lines = output.lines();
    let peak = bytes(lines.next()?)?;
    let own = lines
        .next()
        .and_then(|line| line.strip_prefix("anon "))
        .and_then(bytes);
    Some(Sample { peak, own })
}

fn bytes(output: &str) -> Option<u64> {
    output.trim().parse().ok()
}

/// Whether the kernel stopped the container for reaching its memory limit.
pub fn out_of_memory(podman: &Podman, container: &str) -> bool {
    podman
        .run(&["inspect", "--format", "{{.State.OOMKilled}}", container])
        .is_ok_and(|state| state.trim() == "true")
}

/// One ended session's use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub agent: String,
    pub project: String,
    pub peak: u64,
    /// The highest of the agent's own memory, if it could be read.
    pub own: Option<u64>,
    pub limit: u64,
    pub out_of_memory: bool,
}

/// What the user reads when the session ends; a warning when its own memory came close to its
/// limit (the peak alone, when its own wasn't read).
pub fn report(record: &Record) -> String {
    let (peak, limit) = (mib(record.peak), mib(record.limit));
    let agent = &record.agent;
    let used = match record.own {
        Some(own) => format!(
            "used up to {peak}, {} of it its own (the rest is file cache, freed when memory runs short)",
            mib(own)
        ),
        None => format!("used up to {peak}"),
    };
    if record.out_of_memory {
        format!(
            "{agent} ran out of memory: its container was stopped at its {limit} limit. Raise memory in the policy's [agents] table"
        )
    } else if record.own.unwrap_or(record.peak) > record.limit / 10 * 8 {
        format!(
            "{agent} {used} of its {limit} limit, close to it; if it gets stopped, raise memory in the policy's [agents] table"
        )
    } else {
        format!("{agent} {used} of memory (limit {limit})")
    }
}

/// Appends the record to `log`: time, agent, project, peak and limit in bytes, out of memory,
/// and the agent's own peak in bytes (empty if unknown).
pub fn record(log: &Path, record: &Record) -> Result<(), String> {
    if let Some(folder) = log.parent() {
        fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    }
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let own = record.own.map(|own| own.to_string()).unwrap_or_default();
    let line = format!(
        "{time}\t{}\t{}\t{}\t{}\t{}\t{own}\n",
        record.agent, record.project, record.peak, record.limit, record.out_of_memory
    );
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .map_err(|e| format!("{}: {e}", log.display()))
}

/// One agent's recorded sessions.
#[derive(Default)]
struct Sessions {
    peaks: Vec<u64>,
    own: Vec<u64>,
    out_of_memory: usize,
}

/// The recorded sessions' peaks by agent: how many, the median, the 90th percentile, the
/// highest, the highest of their own memory and how many ran out of memory, against `limit`,
/// the policy's current one.
pub fn summary(log: &Path, limit: u64) -> Result<String, String> {
    let text = match fs::read_to_string(log) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", log.display())),
    };
    let mut agents: BTreeMap<&str, Sessions> = BTreeMap::new();
    // Lines this version can't read (a later format, a torn write) are skipped; lines from
    // before the agent's own memory was recorded have six fields.
    for fields in text.lines().map(|l| l.split('\t').collect::<Vec<_>>()) {
        let (agent, peak, oom, own) = match fields[..] {
            [_, agent, _, peak, _, oom] => (agent, peak, oom, None),
            [_, agent, _, peak, _, oom, own] => (agent, peak, oom, own.parse::<u64>().ok()),
            _ => continue,
        };
        let Ok(peak) = peak.parse::<u64>() else {
            continue;
        };
        let entry = agents.entry(agent).or_default();
        entry.peaks.push(peak);
        entry.own.extend(own);
        entry.out_of_memory += usize::from(oom == "true");
    }
    if agents.is_empty() {
        return Ok(format!(
            "No sessions recorded yet; each session's peak is recorded when it ends. The limit is {} per session.\n",
            mib(limit)
        ));
    }
    let mut out = format!(
        "{:<8}{:>9}{:>10}{:>10}{:>10}{:>12}{:>15}\n",
        "agent", "sessions", "median", "90%", "highest", "own highest", "out of memory"
    );
    for (agent, mut sessions) in agents {
        let list = &mut sessions.peaks;
        list.sort_unstable();
        let at = |share: usize| list[(list.len() - 1) * share / 100];
        let own = sessions
            .own
            .iter()
            .max()
            .map_or_else(|| "-".to_owned(), |own| mib(*own));
        out += &format!(
            "{agent:<8}{:>9}{:>10}{:>10}{:>10}{own:>12}{:>15}\n",
            list.len(),
            mib(at(50)),
            mib(at(90)),
            mib(at(100)),
            sessions.out_of_memory,
        );
    }
    out += &format!(
        "Peaks include file cache, which the kernel frees when memory runs short; \"own highest\" is the agents' own memory, what the limit must fit.\n\
         The limit is {} per session (memory in the policy's [agents] table). Keep it above the agents' own highest, with room to spare.\n",
        mib(limit)
    );
    Ok(out)
}

fn mib(bytes: u64) -> String {
    format!("{} MiB", bytes >> 20)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(agent: &str, peak_mib: u64, oom: bool) -> Record {
        Record {
            agent: agent.into(),
            project: "app-1234abcd".into(),
            peak: peak_mib << 20,
            own: None,
            limit: 1 << 30,
            out_of_memory: oom,
        }
    }

    #[test]
    fn reads_the_cgroups_number_only() {
        assert_eq!(bytes("734003200\n"), Some(734003200));
        assert_eq!(bytes("max"), None);
        assert_eq!(bytes("1 2"), None);
    }

    #[test]
    fn samples_the_peak_and_the_agents_own_memory() {
        assert_eq!(
            parse_sample("734003200\nanon 314572800\n"),
            Some(Sample {
                peak: 734003200,
                own: Some(314572800)
            })
        );
        // Where memory.stat has no `anon`, the peak alone.
        assert_eq!(
            parse_sample("734003200\n"),
            Some(Sample {
                peak: 734003200,
                own: None
            })
        );
        assert_eq!(parse_sample("max\nanon 1\n"), None);
    }

    #[test]
    fn reports_name_the_agents_own_memory_and_warn_by_it() {
        let mut record = session("claude", 481, false);
        record.limit = 512 << 20;
        record.own = Some(300 << 20);
        let text = report(&record);
        assert!(
            text.contains("used up to 481 MiB, 300 MiB of it its own")
                && !text.contains("close to it"),
            "file cache near the limit isn't a warning: {text}"
        );
        record.own = Some(450 << 20);
        assert!(report(&record).contains("close to it"));
    }

    #[test]
    fn reports_warn_near_the_limit_and_name_an_out_of_memory_stop() {
        assert_eq!(
            report(&session("claude", 400, false)),
            "claude used up to 400 MiB of memory (limit 1024 MiB)"
        );
        assert!(report(&session("claude", 900, false)).contains("close to it"));
        assert!(report(&session("pi", 1024, true)).contains("ran out of memory"));
    }

    #[test]
    fn summarizes_recorded_peaks_by_agent() {
        let dir = std::env::temp_dir().join(format!("sessions-memory-{}", std::process::id()));
        let log = dir.join("state/memory.tsv");
        assert!(
            summary(&log, 1 << 30)
                .unwrap()
                .contains("No sessions recorded yet")
        );
        for (agent, peak, oom) in [
            ("claude", 300, false),
            ("claude", 500, false),
            ("claude", 700, false),
            ("pi", 1024, true),
        ] {
            record(&log, &session(agent, peak, oom)).unwrap();
        }
        // A session recorded with its own memory, beside lines from before it was.
        let mut own = session("claude", 900, false);
        own.own = Some(350 << 20);
        record(&log, &own).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(b"torn line\n")
            .unwrap();
        let text = summary(&log, 1 << 30).unwrap();
        let _ = fs::remove_dir_all(&dir);
        let claude = text.lines().find(|l| l.starts_with("claude")).unwrap();
        let columns: Vec<&str> = claude.split_whitespace().collect();
        assert_eq!(
            columns,
            [
                "claude", "4", "500", "MiB", "700", "MiB", "900", "MiB", "350", "MiB", "0"
            ],
            "{text}"
        );
        assert!(
            text.lines()
                .any(|l| l.starts_with("pi") && l.contains(" - ") && l.ends_with('1')),
            "{text}"
        );
        assert!(text.contains("The limit is 1024 MiB per session"), "{text}");
    }
}
