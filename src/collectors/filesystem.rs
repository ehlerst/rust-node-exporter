use crate::metrics::{DataPoint, MetricBatch};

/// Collect filesystem usage metrics from /proc/mounts + statvfs(2).
///
/// `exclude_mounts` is a comma-separated list of wildcard patterns
/// (`*` = any characters); a mount entry is skipped when its device or
/// mountpoint matches any pattern. An empty string disables filtering.
pub fn collect(batch: &mut MetricBatch, exclude_mounts: &str) {
    let mounts = super::read_proc("/proc/mounts");
    collect_from(&mounts, exclude_mounts, batch);
}

/// Match `text` against a pattern where `*` matches any run of characters
/// (including none) at any position: `*loop*` matches `/dev/loop0`,
/// `tmp*` matches `tmpfs`, `*.snap` matches `foo.snap`, and a pattern
/// without `*` requires an exact match.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    // Index of the last `*` in the pattern (for backtracking) and the
    // text position it was last extended to.
    let mut star_pi: Option<usize> = None;
    let mut ti_after_star = 0usize;

    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            ti_after_star = ti;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            // Extend the last `*` by one character and retry.
            ti_after_star += 1;
            ti = ti_after_star;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    // Only trailing `*` characters may remain unmatched.
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// True when a comma-separated wildcard pattern list excludes a mount entry
/// (device or mountpoint match). An empty or all-whitespace string disables
/// filtering.
fn mount_excluded(device: &str, mountpoint: &str, exclude_patterns: &str) -> bool {
    let trimmed = exclude_patterns.trim();
    if trimmed.is_empty() {
        return false;
    }
    for pat in trimmed.split(',') {
        let pat = pat.trim();
        if pat.is_empty() {
            continue;
        }
        if wildcard_match(pat, device) || wildcard_match(pat, mountpoint) {
            return true;
        }
    }
    false
}

fn collect_from(mounts: &str, exclude_mounts: &str, batch: &mut MetricBatch) {
    let entries = parse_mounts(mounts);

    let mut usage_points: Vec<DataPoint> = Vec::new();
    let mut inode_points: Vec<DataPoint> = Vec::new();
    let mut util_points: Vec<DataPoint> = Vec::new();

    for entry in &entries {
        // Skip pseudo/virtual filesystems
        if is_pseudo_fs(&entry.fstype) {
            continue;
        }

        // Skip loop/snap (or user-configured) mounts
        if mount_excluded(&entry.device, &entry.mountpoint, exclude_mounts) {
            continue;
        }

        let stat = match statvfs(&entry.mountpoint) {
            Some(s) => s,
            None => continue,
        };

        let total = stat.blocks * stat.block_size;
        let available = stat.blocks_avail * stat.block_size;
        let used = total.saturating_sub(available);
        let utilization = if total > 0 {
            used as f64 / total as f64
        } else {
            0.0
        };

        let inode_total = stat.files;
        let inode_free = stat.files_free;
        let inode_used = inode_total.saturating_sub(inode_free);

        let device = entry.device.clone();
        let mountpoint = entry.mountpoint.clone();
        let fstype = entry.fstype.clone();

        usage_points.push(DataPoint {
            value: total as f64,
            attrs: vec![
                ("device", device.clone()),
                ("mountpoint", mountpoint.clone()),
                ("fstype", fstype.clone()),
                ("state", "total".into()),
            ],
        });
        usage_points.push(DataPoint {
            value: available as f64,
            attrs: vec![
                ("device", device.clone()),
                ("mountpoint", mountpoint.clone()),
                ("fstype", fstype.clone()),
                ("state", "available".into()),
            ],
        });
        usage_points.push(DataPoint {
            value: used as f64,
            attrs: vec![
                ("device", device.clone()),
                ("mountpoint", mountpoint.clone()),
                ("fstype", fstype.clone()),
                ("state", "used".into()),
            ],
        });

        inode_points.push(DataPoint {
            value: inode_total as f64,
            attrs: vec![
                ("device", device.clone()),
                ("mountpoint", mountpoint.clone()),
                ("fstype", fstype.clone()),
                ("state", "total".into()),
            ],
        });
        inode_points.push(DataPoint {
            value: inode_free as f64,
            attrs: vec![
                ("device", device.clone()),
                ("mountpoint", mountpoint.clone()),
                ("fstype", fstype.clone()),
                ("state", "free".into()),
            ],
        });
        inode_points.push(DataPoint {
            value: inode_used as f64,
            attrs: vec![
                ("device", device.clone()),
                ("mountpoint", mountpoint.clone()),
                ("fstype", fstype.clone()),
                ("state", "used".into()),
            ],
        });

        util_points.push(DataPoint {
            value: utilization,
            attrs: vec![
                ("device", device),
                ("mountpoint", mountpoint),
                ("fstype", fstype),
            ],
        });
    }

    if !usage_points.is_empty() {
        batch.add_gauge(
            "system.filesystem.usage",
            "Filesystem usage in bytes",
            "By",
            &usage_points,
        );
    }
    if !inode_points.is_empty() {
        batch.add_gauge(
            "system.filesystem.inodes.usage",
            "Filesystem inode usage",
            "{inodes}",
            &inode_points,
        );
    }
    if !util_points.is_empty() {
        batch.add_gauge(
            "system.filesystem.utilization",
            "Filesystem utilization (fraction 0-1)",
            "1",
            &util_points,
        );
    }
}

struct MountEntry {
    device: String,
    mountpoint: String,
    fstype: String,
}

/// Parse /proc/mounts into structured entries.
fn parse_mounts(content: &str) -> Vec<MountEntry> {
    content
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_ascii_whitespace().collect();
            if fields.len() < 3 {
                return None;
            }
            Some(MountEntry {
                device: fields[0].to_string(),
                mountpoint: fields[1].to_string(),
                fstype: fields[2].to_string(),
            })
        })
        .collect()
}

/// Pseudo/virtual filesystems that should be skipped.
fn is_pseudo_fs(fstype: &str) -> bool {
    matches!(
        fstype,
        "sysfs"
            | "proc"
            | "devtmpfs"
            | "devpts"
            | "tmpfs"
            | "cgroup"
            | "cgroup2"
            | "pstore"
            | "bpf"
            | "securityfs"
            | "debugfs"
            | "tracefs"
            | "hugetlbfs"
            | "configfs"
            | "fusectl"
            | "mqueue"
            | "rpc_pipefs"
            | "binfmt_misc"
            | "efivarfs"
            | "fuse.gvfsd-fuse"
            | "fuse.portal"
    )
}

/// statvfs result.
#[derive(Debug, Clone, Copy)]
struct StatvfsResult {
    blocks: u64,
    block_size: u64,
    blocks_avail: u64,
    files: u64,
    files_free: u64,
}

/// Call statvfs(2) on a mountpoint. Returns None on error.
fn statvfs(path: &str) -> Option<StatvfsResult> {
    // Use libc::statvfs via std::fs (no direct libc dep needed in Cargo.toml)
    // std::os::unix::fs::statvfs doesn't exist — use libc directly.
    // Since we don't have libc in deps, use a small ffi block.
    statvfs_impl(path)
}

#[cfg(target_os = "linux")]
fn statvfs_impl(path: &str) -> Option<StatvfsResult> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;

    let c_path = CString::new(path).ok()?;
    let mut buf: MaybeUninit<libc::statvfs> = MaybeUninit::uninit();
    // SAFETY: libc::statvfs is a C ABI call that fills the buffer.
    let ret = unsafe { libc::statvfs(c_path.as_ptr(), buf.as_mut_ptr()) };
    if ret != 0 {
        return None;
    }
    let buf = unsafe { buf.assume_init() };
    // Casts are needed on 32-bit targets (e.g. armv7/armv6) where statvfs fields are u32.
    #[allow(clippy::unnecessary_cast)]
    Some(StatvfsResult {
        blocks: buf.f_blocks as u64,
        block_size: buf.f_bsize as u64,
        blocks_avail: buf.f_bavail as u64,
        files: buf.f_files as u64,
        files_free: buf.f_ffree as u64,
    })
}

#[cfg(not(target_os = "linux"))]
fn statvfs_impl(_path: &str) -> Option<StatvfsResult> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE_MOUNTS: &str = "\
sysfs /sys sysfs rw,nosuid,nodev,noexec,relatime 0 0
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0
/dev/sda1 / ext4 rw,relatime 0 0
/dev/sda2 /boot ext4 rw,relatime 0 0
tmpfs /run tmpfs rw,nosuid,nodev,noexec,relatime 0 0
/dev/nvme0n1p1 /home ext4 rw,relatime 0 0
";

    #[test]
    fn test_parse_mounts() {
        let entries = parse_mounts(FIXTURE_MOUNTS);
        assert_eq!(entries.len(), 6);
        assert_eq!(entries[0].device, "sysfs");
        assert_eq!(entries[0].mountpoint, "/sys");
        assert_eq!(entries[2].mountpoint, "/");
        assert_eq!(entries[2].fstype, "ext4");
    }

    #[test]
    fn test_is_pseudo_fs() {
        assert!(is_pseudo_fs("sysfs"));
        assert!(is_pseudo_fs("proc"));
        assert!(is_pseudo_fs("tmpfs"));
        assert!(is_pseudo_fs("cgroup2"));
        assert!(is_pseudo_fs("efivarfs"));
        assert!(is_pseudo_fs("fuse.gvfsd-fuse"));
        assert!(is_pseudo_fs("fuse.portal"));
        assert!(!is_pseudo_fs("ext4"));
        assert!(!is_pseudo_fs("xfs"));
        assert!(!is_pseudo_fs("btrfs"));
        assert!(!is_pseudo_fs("fuse"));
    }

    #[test]
    fn test_collect_filesystem_mounts_only() {
        // Test that pseudo-fs are filtered out and only real fs are processed.
        // We can't test statvfs without mocking, but we can test the mount parsing
        // and filtering logic.
        let entries = parse_mounts(FIXTURE_MOUNTS);
        let real: Vec<_> = entries
            .iter()
            .filter(|e| !is_pseudo_fs(&e.fstype))
            .collect();
        assert_eq!(real.len(), 3); // /, /boot, /home
        assert_eq!(real[0].mountpoint, "/");
        assert_eq!(real[1].mountpoint, "/boot");
        assert_eq!(real[2].mountpoint, "/home");
    }

    #[test]
    fn test_wildcard_match_contains() {
        assert!(wildcard_match("*loop*", "/dev/loop0"));
        assert!(wildcard_match("*loop*", "/dev/loop12"));
        assert!(wildcard_match("*snap*", "/snap/core20/1234"));
        assert!(wildcard_match("*snap*", "/var/lib/snapd/snaps/foo.snap"));
        assert!(!wildcard_match("*loop*", "/dev/sda1"));
        assert!(!wildcard_match("*snap*", "/home"));
    }

    #[test]
    fn test_wildcard_match_prefix_suffix_exact() {
        // Prefix
        assert!(wildcard_match("tmp*", "tmpfs"));
        assert!(!wildcard_match("tmp*", "sda1"));
        // Suffix
        assert!(wildcard_match("*.snap", "foo.snap"));
        assert!(!wildcard_match("*.snap", "snap/foo"));
        // Exact
        assert!(wildcard_match("sda1", "sda1"));
        assert!(!wildcard_match("sda1", "sda2"));
        // `*` matches the empty run
        assert!(wildcard_match("*", ""));
        assert!(wildcard_match("*", "anything"));
    }

    #[test]
    fn test_mount_excluded_default_patterns() {
        let default = "*loop*,*snap*,/run/user/*,/sys/*";
        // Device match
        assert!(mount_excluded("/dev/loop0", "/snap/core20/1234", default));
        assert!(mount_excluded("/dev/loop12", "/some/mount", default));
        // Mountpoint match (device clean)
        assert!(mount_excluded("/dev/sda3", "/snap/core20/1234", default));
        assert!(mount_excluded(
            "/dev/ram0",
            "/var/lib/snapd/snaps/foo.snap",
            default
        ));
        // Per-user runtime and kernel pseudo mountpoints
        assert!(mount_excluded(
            "fuse.gvfsd-fuse",
            "/run/user/1000/gvfs",
            default
        ));
        assert!(mount_excluded("fuse.portal", "/run/user/1000/doc", default));
        assert!(mount_excluded(
            "efivarfs",
            "/sys/firmware/efi/efivars",
            default
        ));
        // Neither matches: kept
        assert!(!mount_excluded("/dev/sda1", "/", default));
        assert!(!mount_excluded("/dev/nvme0n1p1", "/home", default));
        assert!(!mount_excluded("/dev/sda2", "/boot", default));
    }

    #[test]
    fn test_mount_excluded_empty_disables_filtering() {
        assert!(!mount_excluded("/dev/loop0", "/dev/loop0", ""));
        assert!(!mount_excluded("/dev/loop0", "/snap/core20/1234", "   "));
        assert!(!mount_excluded("tmpfs", "/run", ",,"));
    }

    #[test]
    fn test_mount_excluded_custom_patterns() {
        assert!(mount_excluded("tmpfs", "/run", "tmp*"));
        assert!(mount_excluded("/dev/sda9", "/boot", "/dev/sda*"));
        assert!(!mount_excluded("/dev/sda1", "/", "nvme*"));
        assert!(mount_excluded("devtmpfs", "/dev", "*tmpfs"));
        // Exact match without wildcards
        assert!(mount_excluded("sda", "/", "sda"));
        assert!(mount_excluded("/dev/fd0", "/media/usb", "*usb*,fd*"));
        assert!(!mount_excluded("/dev/sda1", "/", "*usb*,fd*"));
    }
}
