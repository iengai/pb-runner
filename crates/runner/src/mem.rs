//! The container's own memory use, as the live loop's heartbeat reports it.
//!
//! The ECS cluster runs without Container Insights, and the ECS host is not
//! SSM-managed, so nothing outside the task samples a bot's memory: the
//! heartbeat line is the per-task memory source `pbtb_ops.py bot-status
//! --memory` reads. The figure matches what Container Insights called
//! `MemoryUtilized` (docker's "usage minus inactive file cache"), so the
//! 85%-of-limit and OOM-on-restart checks keep their meaning. The limit is not
//! reported here: it is set at task level, which the container's own cgroup
//! does not show, and the reader takes it from the task definition.

use std::path::Path;

/// Bytes in use minus inactive file cache, read from the container's cgroup
/// (v2 first, then v1). `None` outside a cgroup that exposes memory stats
/// (a dev box, a test).
pub fn container_memory_mb() -> Option<u64> {
    read_v2(Path::new("/sys/fs/cgroup")).or_else(|| read_v1(Path::new("/sys/fs/cgroup/memory")))
}

fn read_v2(dir: &Path) -> Option<u64> {
    let current = std::fs::read_to_string(dir.join("memory.current")).ok()?;
    let stat = std::fs::read_to_string(dir.join("memory.stat")).ok()?;
    used_mb(&current, &stat, "inactive_file")
}

fn read_v1(dir: &Path) -> Option<u64> {
    let usage = std::fs::read_to_string(dir.join("memory.usage_in_bytes")).ok()?;
    let stat = std::fs::read_to_string(dir.join("memory.stat")).ok()?;
    used_mb(&usage, &stat, "total_inactive_file")
}

/// `usage` is a single byte count; `stat` is `key value` lines.
fn used_mb(usage: &str, stat: &str, inactive_key: &str) -> Option<u64> {
    let usage: u64 = usage.trim().parse().ok()?;
    let inactive = stat
        .lines()
        .filter_map(|l| l.split_once(' '))
        .find(|(k, _)| *k == inactive_key)
        .and_then(|(_, v)| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    Some(usage.saturating_sub(inactive) / (1024 * 1024))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_subtracts_inactive_file() {
        let stat = "anon 100\nfile 300\ninactive_file 52428800\nactive_file 1\n";
        // 300 MiB used, 50 MiB of it reclaimable cache.
        assert_eq!(used_mb("314572800\n", stat, "inactive_file"), Some(250));
    }

    #[test]
    fn v1_uses_total_inactive_file_not_the_local_one() {
        let stat = "inactive_file 1\ntotal_inactive_file 104857600\n";
        assert_eq!(used_mb("209715200", stat, "total_inactive_file"), Some(100));
    }

    #[test]
    fn missing_inactive_counts_as_zero_and_garbage_is_none() {
        assert_eq!(used_mb("1048576", "anon 1\n", "inactive_file"), Some(1));
        assert_eq!(used_mb("max", "", "inactive_file"), None);
    }

    #[test]
    fn inactive_larger_than_usage_saturates() {
        assert_eq!(
            used_mb("10", "inactive_file 99\n", "inactive_file"),
            Some(0)
        );
    }

    #[test]
    fn reads_a_v2_directory() {
        let dir = std::env::temp_dir().join(format!("pb-mem-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("memory.current"), "209715200\n").unwrap();
        std::fs::write(dir.join("memory.stat"), "inactive_file 0\n").unwrap();
        assert_eq!(read_v2(&dir), Some(200));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
