//! CPU time and resident memory of a process, for the broker under test and
//! for the load generator itself.
//!
//! Linux: `/proc/<pid>/stat` and `/proc/<pid>/status`, read directly (no
//! `unsafe`, no extra crate). Elsewhere (macOS, used for sanity runs): the
//! `ps` command, which is coarser (CPU time in 10 ms steps).

/// One reading.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    /// CPU seconds used so far (user + system).
    pub cpu_secs: f64,
    /// Resident set size in bytes.
    pub rss_bytes: u64,
}

/// Linux counts CPU time in "clock ticks"; `USER_HZ` is 100 on every
/// platform Linux runs on in practice (it is a fixed part of the ABI).
const TICKS_PER_SEC: f64 = 100.0;

/// Reads the process `pid`; `None` if it doesn't exist or can't be read.
/// Blocking (a file read or a short-lived `ps`): call from `spawn_blocking`.
#[must_use]
pub fn read(pid: u32) -> Option<Sample> {
    if std::path::Path::new("/proc/self/stat").exists() {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        return Some(Sample {
            cpu_secs: parse_proc_stat(&stat)?,
            rss_bytes: parse_vm_rss(&status)?,
        });
    }
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-o", "cputime=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    parse_ps(&String::from_utf8_lossy(&out.stdout))
}

/// CPU seconds from the text of `/proc/<pid>/stat`.
///
/// The command name (field 2) sits in parentheses and may contain spaces, so
/// the fields are counted from the last `)`: then `utime` and `stime` are the
/// 12th and 13th words.
pub(super) fn parse_proc_stat(stat: &str) -> Option<f64> {
    let after = stat.rsplit_once(')')?.1;
    let mut fields = after.split_whitespace().skip(11);
    let utime: f64 = fields.next()?.parse().ok()?;
    let stime: f64 = fields.next()?.parse().ok()?;
    Some((utime + stime) / TICKS_PER_SEC)
}

/// The `VmRSS:  1234 kB` line of `/proc/<pid>/status`, in bytes.
pub(super) fn parse_vm_rss(status: &str) -> Option<u64> {
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}

/// `ps -o rss= -o cputime=` output: `  12345  0:01.23` (rss in KiB).
pub(super) fn parse_ps(text: &str) -> Option<Sample> {
    let mut words = text.split_whitespace();
    let rss_kib: u64 = words.next()?.parse().ok()?;
    let cpu = words.next()?;
    // `[[dd-]hh:]mm:ss[.ff]`
    let (days, clock) = cpu.split_once('-').map_or((0.0, cpu), |(d, rest)| {
        (d.parse::<f64>().unwrap_or(0.0), rest)
    });
    let mut secs = 0.0;
    for part in clock.split(':') {
        secs = secs * 60.0 + part.parse::<f64>().ok()?;
    }
    secs += days * 86_400.0;
    Some(Sample {
        cpu_secs: secs,
        rss_bytes: rss_kib * 1024,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_stat_with_spaces_in_the_name() {
        // pid (name with ) paren) state ppid pgrp session tty tpgid flags minflt cminflt majflt cmajflt utime stime ...
        let line = "42 (my (odd) name) S 1 42 42 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 1 0 1000";
        assert_eq!(parse_proc_stat(line), Some(3.0));
    }

    #[test]
    fn vm_rss_in_bytes() {
        let status = "Name:\tkestrel\nVmPeak:\t 9000 kB\nVmRSS:\t  1234 kB\nThreads:\t4\n";
        assert_eq!(parse_vm_rss(status), Some(1234 * 1024));
        assert_eq!(parse_vm_rss("Name: x\n"), None);
    }

    #[test]
    fn ps_output() {
        let s = parse_ps("  2048   0:01.50\n").unwrap();
        assert_eq!(s.rss_bytes, 2048 * 1024);
        assert!((s.cpu_secs - 1.5).abs() < 1e-9);
        let s = parse_ps("10 1:02:03\n").unwrap();
        assert!((s.cpu_secs - 3723.0).abs() < 1e-9);
        let s = parse_ps("10 2-00:00:01\n").unwrap();
        assert!(
            (s.cpu_secs - (2.0 * 86_400.0 + 1.0)).abs() < 1e-6,
            "{}",
            s.cpu_secs
        );
        assert_eq!(parse_ps("garbage"), None);
    }
}
