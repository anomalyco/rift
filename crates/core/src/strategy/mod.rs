use crate::usage::DiskUsage;
use crate::{CopyMode, InitProgress, Result};
#[cfg(any(test, not(any(target_os = "linux", target_os = "macos"))))]
use crate::{Error, filter::CopyFilter};
use std::fs;
use std::io;
use std::path::Path;

#[cfg(target_os = "macos")]
mod apfs;
#[cfg(target_os = "linux")]
mod btrfs;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod reflink;

pub(crate) trait Strategy {
    fn copy_directory(&self, from: &Path, to: &Path, mode: CopyMode) -> Result<()>;

    fn initialize_directory(
        &self,
        _path: &Path,
        _progress: &mut dyn FnMut(InitProgress),
    ) -> Result<StrategyInit> {
        Ok(StrategyInit::AlreadyNative)
    }

    fn remove_directory(&self, path: &Path) -> Result<()> {
        fs::remove_dir_all(path)?;
        Ok(())
    }

    /// Bytes under `path` that are not shared with any clone.
    fn disk_usage(&self, _path: &Path) -> Result<DiskUsage> {
        Err(crate::Error::CowUnavailable(
            "unshared size reporting is not implemented for this platform".into(),
        ))
    }
}

fn create_destination(path: &Path) -> Result<()> {
    fs::create_dir(path).map_err(|error| match error.kind() {
        io::ErrorKind::AlreadyExists => crate::Error::AlreadyExists(path.to_path_buf()),
        _ => error.into(),
    })
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StrategyInit {
    AlreadyNative,
    Converted,
}

pub(crate) fn default_strategy() -> Box<dyn Strategy> {
    #[cfg(target_os = "linux")]
    return Box::new(linux::LinuxStrategy);

    #[cfg(target_os = "macos")]
    return Box::new(apfs::ApfsStrategy);

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    return Box::new(UnsupportedStrategy);
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
struct UnsupportedStrategy;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl Strategy for UnsupportedStrategy {
    fn copy_directory(&self, _from: &Path, _to: &Path, _mode: CopyMode) -> Result<()> {
        Err(Error::CowUnavailable(
            "no copy-on-write strategy has been implemented for this platform".into(),
        ))
    }
}

#[cfg(all(test, unix))]
fn copy_symlink(from: &Path, to: &Path) -> Result<()> {
    std::os::unix::fs::symlink(fs::read_link(from)?, to)?;
    Ok(())
}

#[cfg(all(test, windows))]
fn copy_symlink(from: &Path, to: &Path) -> Result<()> {
    let target = fs::read_link(from)?;
    if fs::metadata(from)?.is_dir() {
        std::os::windows::fs::symlink_dir(target, to)?;
        return Ok(());
    }
    std::os::windows::fs::symlink_file(target, to)?;
    Ok(())
}

#[cfg(test)]
pub(crate) struct TestStrategy;

#[cfg(test)]
impl Strategy for TestStrategy {
    fn copy_directory(&self, from: &Path, to: &Path, mode: CopyMode) -> Result<()> {
        create_destination(to)?;
        let filter = CopyFilter;
        for entry in walkdir::WalkDir::new(from)
            .min_depth(1)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| {
                mode == CopyMode::All
                    || entry
                        .path()
                        .strip_prefix(from)
                        .map_or(true, |path| !filter.excludes(path))
            })
        {
            let entry = entry?;
            let destination = to.join(
                entry
                    .path()
                    .strip_prefix(from)
                    .map_err(|error| Error::Path(error.to_string()))?,
            );
            if entry.file_type().is_dir() {
                fs::create_dir(&destination)?;
                continue;
            }
            if entry.file_type().is_symlink() {
                copy_symlink(entry.path(), &destination)?;
                continue;
            }
            fs::copy(entry.path(), destination)?;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) struct FailureStrategy;

#[cfg(test)]
impl Strategy for FailureStrategy {
    fn copy_directory(&self, _from: &Path, _to: &Path, _mode: CopyMode) -> Result<()> {
        Err(Error::CowUnavailable("test failure".into()))
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::Strategy;
    use crate::CopyMode;
    use crate::usage::{Accuracy, MIB, write_noise};
    use std::fs;
    use std::ops::Range;
    use std::path::Path;

    fn assert_within(bytes: u64, range: Range<u64>, context: &str) {
        assert!(
            range.contains(&bytes),
            "{context}: {bytes} bytes outside {range:?}"
        );
    }

    /// A fresh clone reports almost nothing unshared, and writing N MiB into
    /// it raises that by about N MiB. `check_source` also expects rewritten
    /// cloned blocks to become unshared in the source, which holds for
    /// per-block sharing (APFS, XFS) but not for btrfs, where a partially
    /// overwritten extent stays referenced as a whole.
    pub(crate) fn assert_disk_usage_tracks_divergence(
        strategy: &dyn Strategy,
        root: &Path,
        check_source: bool,
        create_source: &dyn Fn(&Path),
    ) -> [std::path::PathBuf; 2] {
        let source = root.join("usage-source");
        let clone = root.join("usage-clone");
        let linked = root.join("usage-linked");
        create_source(&source);
        fs::create_dir(&linked).unwrap();
        write_noise(&source.join("large.bin"), 0, 8 * MIB as usize);
        std::os::unix::fs::symlink("large.bin", source.join("link.bin")).unwrap();
        write_noise(&linked.join("file.bin"), 0, 2 * MIB as usize);
        fs::hard_link(linked.join("file.bin"), linked.join("hard.bin")).unwrap();

        let before = strategy.disk_usage(&source).unwrap();
        assert_eq!(before.accuracy, Accuracy::Exact);
        assert_within(before.unshared_bytes, 8 * MIB..9 * MIB, "unique source");
        let hard_linked = strategy.disk_usage(&linked).unwrap();
        assert_within(hard_linked.unshared_bytes, 2 * MIB..3 * MIB, "hard link");

        strategy
            .copy_directory(&source, &clone, CopyMode::All)
            .unwrap();
        let fresh = strategy.disk_usage(&clone).unwrap();
        assert_eq!(fresh.accuracy, Accuracy::Exact);
        assert_within(fresh.unshared_bytes, 0..MIB, "fresh clone");
        assert_within(
            strategy.disk_usage(&source).unwrap().unshared_bytes,
            0..MIB,
            "cloned source",
        );

        write_noise(&clone.join("new.bin"), 0, 4 * MIB as usize);
        write_noise(&clone.join("large.bin"), 0, 2 * MIB as usize);
        let grown = strategy.disk_usage(&clone).unwrap();
        assert_eq!(grown.accuracy, Accuracy::Exact);
        assert_within(
            grown.unshared_bytes - fresh.unshared_bytes,
            6 * MIB..7 * MIB,
            "clone growth after writing 6 MiB",
        );
        if check_source {
            assert_within(
                strategy.disk_usage(&source).unwrap().unshared_bytes,
                2 * MIB..3 * MIB,
                "source after its clone rewrote 2 MiB",
            );
        }
        [source, clone]
    }
}
