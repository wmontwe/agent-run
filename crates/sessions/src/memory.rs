//! How much memory agent sessions use, to tell what limit fits: each session's peak, sampled
//! from its container's cgroup while it runs, reported when it ends and recorded, one line per
//! session, for `agent memory`.

use podman::Podman;
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// The container's peak memory use so far: its cgroup's high-water mark, or its current use
/// where the kernel keeps no peak. `None` if it can't be read (the container stopped). The
/// container's root is read-only, so `cat` is the image's; its output is read as a number only.
pub fn sample(podman: &Podman, container: &str) -> Option<u64> {
    let output = podman
        .run(&[
            "exec",
            container,
            "sh",
            "-c",
            "cat /sys/fs/cgroup/memory.peak 2>/dev/null || cat /sys/fs/cgroup/memory.current",
        ])
        .ok()?;
    bytes(&output)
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
    pub limit: u64,
    pub out_of_memory: bool,
}

/// What the user reads when the session ends; a warning when it came close to its limit.
pub fn report(record: &Record) -> String {
    let (peak, limit) = (mib(record.peak), mib(record.limit));
    let agent = &record.agent;
    if record.out_of_memory {
        format!(
            "{agent} ran out of memory: its container was stopped at its {limit} limit. Raise memory in the policy's [agents] table"
        )
    } else if record.peak > record.limit / 10 * 8 {
        format!(
            "{agent} used up to {peak} of its {limit} limit, close to it; if it gets stopped, raise memory in the policy's [agents] table"
        )
    } else {
        format!("{agent} used up to {peak} of memory (limit {limit})")
    }
}

/// Appends the record to `log`: time, agent, project, peak and limit in bytes, out of memory.
pub fn record(log: &Path, record: &Record) -> Result<(), String> {
    if let Some(folder) = log.parent() {
        fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
    }
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!(
        "{time}\t{}\t{}\t{}\t{}\t{}\n",
        record.agent, record.project, record.peak, record.limit, record.out_of_memory
    );
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .map_err(|e| format!("{}: {e}", log.display()))
}

/// The recorded sessions' peaks by agent: how many, the median, the 90th percentile, the
/// highest and how many ran out of memory, against `limit`, the policy's current one.
pub fn summary(log: &Path, limit: u64) -> Result<String, String> {
    let text = match fs::read_to_string(log) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", log.display())),
    };
    let mut peaks: BTreeMap<&str, (Vec<u64>, usize)> = BTreeMap::new();
    // Lines this version can't read (a later format, a torn write) are skipped.
    for fields in text.lines().map(|l| l.split('\t').collect::<Vec<_>>()) {
        if let [_, agent, _, peak, _, oom] = fields[..]
            && let Ok(peak) = peak.parse::<u64>()
        {
            let entry = peaks.entry(agent).or_default();
            entry.0.push(peak);
            entry.1 += usize::from(oom == "true");
        }
    }
    if peaks.is_empty() {
        return Ok(format!(
            "No sessions recorded yet; each session's peak is recorded when it ends. The limit is {} per session.\n",
            mib(limit)
        ));
    }
    let mut out = format!(
        "{:<8}{:>9}{:>10}{:>10}{:>10}{:>15}\n",
        "agent", "sessions", "median", "90%", "highest", "out of memory"
    );
    for (agent, (mut list, oom)) in peaks {
        list.sort_unstable();
        let at = |share: usize| list[(list.len() - 1) * share / 100];
        out += &format!(
            "{agent:<8}{:>9}{:>10}{:>10}{:>10}{oom:>15}\n",
            list.len(),
            mib(at(50)),
            mib(at(90)),
            mib(at(100)),
        );
    }
    out += &format!(
        "The limit is {} per session (memory in the policy's [agents] table). Keep it above the highest peaks, with room to spare.\n",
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
            ["claude", "3", "500", "MiB", "500", "MiB", "700", "MiB", "0"],
            "{text}"
        );
        assert!(
            text.lines()
                .any(|l| l.starts_with("pi") && l.ends_with('1')),
            "{text}"
        );
        assert!(text.contains("The limit is 1024 MiB per session"), "{text}");
    }
}
