#[cfg(target_os = "linux")]
use std::path::Path;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskIoLimits {
    pub read_mbps: Option<u32>,
    pub write_mbps: Option<u32>,
    pub read_iops: Option<u32>,
    pub write_iops: Option<u32>,
}

impl DiskIoLimits {
    pub fn is_empty(&self) -> bool {
        self.read_mbps.is_none()
            && self.write_mbps.is_none()
            && self.read_iops.is_none()
            && self.write_iops.is_none()
    }
}

pub fn format_io_max(major: u32, minor: u32, limits: &DiskIoLimits) -> Option<String> {
    if limits.is_empty() {
        return None;
    }
    let fmt_bps = |mbps: Option<u32>| match mbps {
        Some(m) => (u64::from(m) * 1024 * 1024).to_string(),
        None => "max".to_owned(),
    };
    let fmt_iops = |iops: Option<u32>| match iops {
        Some(i) => i.to_string(),
        None => "max".to_owned(),
    };
    Some(format!(
        "{major}:{minor} rbps={} wbps={} riops={} wiops={}",
        fmt_bps(limits.read_mbps),
        fmt_bps(limits.write_mbps),
        fmt_iops(limits.read_iops),
        fmt_iops(limits.write_iops),
    ))
}

#[cfg(target_os = "linux")]
pub fn enable_io_controller(cgroup_dir: &Path) {
    let controllers =
        std::fs::read_to_string(cgroup_dir.join("cgroup.controllers")).unwrap_or_default();
    if controllers.split_whitespace().any(|c| c == "io") {
        let _ = std::fs::write(cgroup_dir.join("cgroup.subtree_control"), "+io");
    }
}

#[cfg(target_os = "linux")]
pub fn apply_io_max(
    cgroup_dir: &Path,
    data_path: &Path,
    limits: &DiskIoLimits,
) -> anyhow::Result<()> {
    use anyhow::Context as _;
    if limits.is_empty() {
        return Ok(());
    }
    let io_max_path = cgroup_dir.join("io.max");
    if !io_max_path.exists() {
        eprintln!(
            "warning: cgroup v2 io controller not available at {}; skipping disk I/O limits",
            cgroup_dir.display()
        );
        return Ok(());
    }
    let (major, minor) = block_device_for_path(data_path)?;
    if major == 0 {
        eprintln!(
            "warning: {} is on an anonymous device ({major}:{minor}); skipping disk I/O limits",
            data_path.display()
        );
        return Ok(());
    }
    if let Some(rule) = format_io_max(major, minor, limits)
        && let Err(err) = std::fs::write(&io_max_path, format!("{rule}\n"))
    {
        if matches!(err.raw_os_error(), Some(19) | Some(22)) {
            eprintln!(
                "warning: cgroup v2 io.max rejected {rule} ({err}); skipping disk I/O limits"
            );
            return Ok(());
        }
        return Err(err).with_context(|| format!("write {} ({rule})", io_max_path.display()));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn block_device_for_path(path: &Path) -> anyhow::Result<(u32, u32)> {
    use anyhow::Context as _;
    use std::os::unix::fs::MetadataExt;

    let meta = std::fs::metadata(path)
        .with_context(|| format!("stat {} for block device", path.display()))?;
    let dev = meta.dev();
    let maj = nix::sys::stat::major(dev) as u32;
    let min = nix::sys::stat::minor(dev) as u32;
    let sys_dev = Path::new("/sys/dev/block").join(format!("{maj}:{min}"));
    if sys_dev.join("partition").exists()
        && let Ok(canon) = std::fs::canonicalize(&sys_dev)
        && let Some(parent) = canon.parent()
        && let Ok(parent_dev) = std::fs::read_to_string(parent.join("dev"))
        && let Some((pmaj, pmin)) = parse_dev_pair(parent_dev.trim())
    {
        return Ok((pmaj, pmin));
    }
    Ok((maj, min))
}

fn parse_dev_pair(text: &str) -> Option<(u32, u32)> {
    let (maj, min) = text.split_once(':')?;
    Some((maj.parse().ok()?, min.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_limits_produce_no_rule() {
        assert!(DiskIoLimits::default().is_empty());
        assert_eq!(format_io_max(259, 0, &DiskIoLimits::default()), None);
    }

    #[test]
    fn formats_cgroup_v2_io_max_rule() {
        let limits = DiskIoLimits {
            read_mbps: Some(100),
            write_mbps: Some(50),
            read_iops: Some(2000),
            write_iops: None,
        };
        assert_eq!(
            format_io_max(259, 0, &limits).as_deref(),
            Some("259:0 rbps=104857600 wbps=52428800 riops=2000 wiops=max")
        );
    }

    #[test]
    fn parses_sysfs_dev_pairs() {
        assert_eq!(parse_dev_pair("259:0"), Some((259, 0)));
        assert_eq!(parse_dev_pair("8:16"), Some((8, 16)));
        assert_eq!(parse_dev_pair("bad"), None);
    }
}
