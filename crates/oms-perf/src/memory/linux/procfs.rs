//! Stable, identity-checked Linux `/proc` process-tree RSS collection.

use std::{collections::BTreeSet, fs, path::Path};

use crate::PerfError;

pub(super) const PROCESS_LIMIT: usize = 64;
pub(super) const STABILITY_RETRIES: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ProcessIdentity {
    pid: u32,
    start_time_ticks: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProcessStat {
    identity: ProcessIdentity,
    parent_pid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TreeRss {
    pub(super) rss_bytes: u64,
    pub(super) process_count: u32,
}

pub(super) struct ProcessTreeRss {
    root: ProcessIdentity,
}

impl ProcessTreeRss {
    pub(super) fn new(root_pid: u32) -> Result<Self, PerfError> {
        let stat =
            read_stat(Path::new("/proc"), root_pid).map_err(|detail| PerfError::Workload {
                context: "identify memory benchmark process",
                detail,
            })?;
        Ok(Self {
            root: stat.identity,
        })
    }

    pub(super) fn sample(&self) -> Result<TreeRss, PerfError> {
        let mut last_problem = String::new();
        for _ in 0..=STABILITY_RETRIES {
            match self.sample_once(Path::new("/proc")) {
                Ok(sample) => return Ok(sample),
                Err(problem) => last_problem = problem,
            }
        }
        Err(PerfError::Workload {
            context: "sample oms-next process-tree RSS",
            detail: format!(
                "process identity or membership did not remain stable after an initial attempt and {STABILITY_RETRIES} retries: {last_problem}"
            ),
        })
    }

    fn sample_once(&self, proc_root: &Path) -> Result<TreeRss, String> {
        let before = discover_tree(proc_root, self.root)?;
        let mut total = 0_u64;
        for member in &before {
            let current = read_stat(proc_root, member.pid)?;
            if current.identity != *member {
                return Err(format!(
                    "PID {} changed identity before RSS collection",
                    member.pid
                ));
            }
            let rss = read_smaps_rss(proc_root, member.pid)?;
            let after = read_stat(proc_root, member.pid)?;
            if after.identity != *member {
                return Err(format!(
                    "PID {} changed identity during RSS collection",
                    member.pid
                ));
            }
            total = total
                .checked_add(rss)
                .ok_or_else(|| "summed RSS overflowed u64".to_owned())?;
        }
        let after = discover_tree(proc_root, self.root)?;
        if before != after {
            return Err("descendant membership changed during RSS collection".to_owned());
        }
        let process_count = u32::try_from(before.len())
            .map_err(|_| "process count did not fit in u32".to_owned())?;
        Ok(TreeRss {
            rss_bytes: total,
            process_count,
        })
    }
}

fn discover_tree(
    proc_root: &Path,
    root: ProcessIdentity,
) -> Result<BTreeSet<ProcessIdentity>, String> {
    let entries = fs::read_dir(proc_root)
        .map_err(|error| format!("read {}: {error}", proc_root.display()))?;
    let mut stats = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if let Ok(stat) = read_stat(proc_root, pid) {
            stats.push(stat);
        }
    }
    stats.sort_unstable_by_key(|stat| stat.identity.pid);
    if !stats.iter().any(|stat| stat.identity == root) {
        return Err(format!(
            "root PID {} no longer has its original identity",
            root.pid
        ));
    }

    let mut members = BTreeSet::from([root]);
    loop {
        let before = members.len();
        for stat in &stats {
            if members.iter().any(|member| member.pid == stat.parent_pid) {
                members.insert(stat.identity);
                if members.len() > PROCESS_LIMIT {
                    return Err(format!(
                        "descendant process count exceeds the limit of {PROCESS_LIMIT}"
                    ));
                }
            }
        }
        if members.len() == before {
            break;
        }
    }
    Ok(members)
}

fn read_stat(proc_root: &Path, pid: u32) -> Result<ProcessStat, String> {
    let path = proc_root.join(pid.to_string()).join("stat");
    let bytes = fs::read(&path).map_err(|error| format!("read {}: {error}", path.display()))?;
    parse_stat(&bytes).map_err(|problem| format!("parse {}: {problem}", path.display()))
}

fn parse_stat(bytes: &[u8]) -> Result<ProcessStat, String> {
    let open = bytes
        .iter()
        .position(|byte| *byte == b'(')
        .ok_or_else(|| "missing command opening parenthesis".to_owned())?;
    let close = bytes
        .iter()
        .rposition(|byte| *byte == b')')
        .ok_or_else(|| "missing command closing parenthesis".to_owned())?;
    if close <= open {
        return Err("invalid command parentheses".to_owned());
    }
    let pid = std::str::from_utf8(
        bytes
            .get(..open)
            .ok_or_else(|| "missing PID bytes".to_owned())?,
    )
    .map_err(|error| format!("PID field was not UTF-8: {error}"))?
    .trim()
    .parse::<u32>()
    .map_err(|error| format!("invalid PID: {error}"))?;
    let fields_start = close
        .checked_add(1)
        .ok_or_else(|| "command closing offset overflowed".to_owned())?;
    let fields = std::str::from_utf8(
        bytes
            .get(fields_start..)
            .ok_or_else(|| "missing stat field bytes".to_owned())?,
    )
    .map_err(|error| format!("stat fields were not UTF-8: {error}"))?;
    let mut fields = fields.split_whitespace();
    let parent_pid = fields
        .nth(1)
        .ok_or_else(|| "missing parent PID field".to_owned())?
        .parse::<u32>()
        .map_err(|error| format!("invalid parent PID: {error}"))?;
    let start_time_ticks = fields
        .nth(17)
        .ok_or_else(|| "missing start-time field".to_owned())?
        .parse::<u64>()
        .map_err(|error| format!("invalid start time: {error}"))?;
    Ok(ProcessStat {
        identity: ProcessIdentity {
            pid,
            start_time_ticks,
        },
        parent_pid,
    })
}

fn read_smaps_rss(proc_root: &Path, pid: u32) -> Result<u64, String> {
    let path = proc_root.join(pid.to_string()).join("smaps_rollup");
    let text =
        fs::read_to_string(&path).map_err(|error| format!("read {}: {error}", path.display()))?;
    parse_smaps_rollup(&text).map_err(|problem| format!("parse {}: {problem}", path.display()))
}

fn parse_smaps_rollup(text: &str) -> Result<u64, String> {
    let mut rss_lines = text.lines().filter(|line| line.starts_with("Rss:"));
    let line = rss_lines
        .next()
        .ok_or_else(|| "missing Rss field".to_owned())?;
    if rss_lines.next().is_some() {
        return Err("duplicate Rss field".to_owned());
    }
    let mut fields = line
        .strip_prefix("Rss:")
        .ok_or_else(|| "Rss line lost its prefix".to_owned())?
        .split_whitespace();
    let kib = fields
        .next()
        .ok_or_else(|| "missing Rss value".to_owned())?
        .parse::<u64>()
        .map_err(|error| format!("invalid Rss value: {error}"))?;
    if fields.next() != Some("kB") || fields.next().is_some() {
        return Err("Rss must have exactly a kB unit".to_owned());
    }
    kib.checked_mul(1024)
        .ok_or_else(|| "Rss byte conversion overflowed u64".to_owned())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use super::*;

    fn stat(pid: u32, name: &str, parent: u32, start: u64) -> String {
        let mut suffix = vec!["S".to_owned(), parent.to_string()];
        suffix.extend((0..17).map(|_| "0".to_owned()));
        suffix.push(start.to_string());
        format!("{pid} ({name}) {}\n", suffix.join(" "))
    }

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_owned();
        (temp, root)
    }

    fn add(root: &Path, pid: u32, parent: u32, start: u64, rss_kib: u64) {
        let dir = root.join(pid.to_string());
        fs::create_dir(&dir).expect("pid dir");
        fs::write(
            dir.join("stat"),
            stat(pid, "name with ) paren", parent, start),
        )
        .expect("stat");
        fs::write(
            dir.join("smaps_rollup"),
            format!("00400000-00401000 ---p 00000000 00:00 0 [rollup]\nRss: {rss_kib} kB\n"),
        )
        .expect("smaps");
    }

    #[test]
    fn proc_parsers_handle_parentheses_units_and_overflow() {
        let parsed = parse_stat(stat(12, "odd ) name", 7, 99).as_bytes()).expect("stat");
        assert_eq!(parsed.identity.pid, 12);
        assert_eq!(parsed.parent_pid, 7);
        assert_eq!(parsed.identity.start_time_ticks, 99);
        assert_eq!(parse_smaps_rollup("Rss: 7 kB\n").expect("rss"), 7168);
        assert!(parse_smaps_rollup("Rss: 7 MB\n").is_err());
        assert!(parse_smaps_rollup(&format!("Rss: {} kB\n", u64::MAX)).is_err());
        assert!(parse_smaps_rollup("Rss: 1 kB\nRss: 2 kB\n").is_err());
        let mut invalid_comm = stat(12, "bad-name", 7, 99).into_bytes();
        let open = invalid_comm
            .iter()
            .position(|byte| *byte == b'(')
            .expect("command opener");
        *invalid_comm
            .get_mut(open.saturating_add(1))
            .expect("command byte") = 0xff;
        let parsed = parse_stat(&invalid_comm).expect("non-UTF-8 command name is ignored");
        assert_eq!(parsed.identity.pid, 12);
        assert_eq!(parsed.parent_pid, 7);
        assert_eq!(parsed.identity.start_time_ticks, 99);
    }

    #[test]
    fn traversal_includes_only_transitive_descendants() {
        let (_temp, root) = fixture();
        add(&root, 10, 1, 100, 1);
        add(&root, 11, 10, 101, 2);
        add(&root, 12, 11, 102, 4);
        add(&root, 20, 1, 200, 8);
        let collector = ProcessTreeRss {
            root: ProcessIdentity {
                pid: 10,
                start_time_ticks: 100,
            },
        };
        let sample = collector.sample_once(&root).expect("stable sample");
        assert_eq!(sample.process_count, 3);
        assert_eq!(sample.rss_bytes, 7 * 1024);
    }

    #[test]
    fn traversal_rejects_identity_changes_and_process_cap() {
        let (_temp, root) = fixture();
        add(&root, 10, 1, 100, 1);
        let wrong = ProcessIdentity {
            pid: 10,
            start_time_ticks: 999,
        };
        assert!(
            discover_tree(&root, wrong)
                .unwrap_err()
                .contains("original identity")
        );
        for offset in 1..=PROCESS_LIMIT {
            let pid = 10 + u32::try_from(offset).expect("offset fits u32");
            let start = 100 + u64::try_from(offset).expect("offset fits u64");
            add(&root, pid, 10, start, 1);
        }
        let root_id = ProcessIdentity {
            pid: 10,
            start_time_ticks: 100,
        };
        assert!(
            discover_tree(&root, root_id)
                .unwrap_err()
                .contains("exceeds")
        );
    }

    #[test]
    fn live_collector_reports_the_current_process() {
        let collector = ProcessTreeRss::new(std::process::id()).expect("collector");
        let sample = collector.sample().expect("sample");
        assert!(sample.rss_bytes > 0);
        assert!(sample.process_count >= 1);
    }

    #[test]
    fn io_error_display_is_not_used_as_fake_zero() {
        let error = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_ne!(error.to_string(), "");
        assert!(parse_smaps_rollup("").is_err());
    }
}
