use std::path::PathBuf;

/// How an unshared byte count was obtained.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Accuracy {
    /// The filesystem reported which bytes are not shared with any clone.
    Exact,
    /// At least one file could not be measured precisely; its allocated size
    /// was counted instead, so the total is an upper bound.
    Estimate,
}

/// Bytes a workspace does not share with any other copy-on-write clone,
/// roughly what `remove` followed by `gc` would free.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiskUsage {
    pub unshared_bytes: u64,
    pub accuracy: Accuracy,
}

impl DiskUsage {
    pub(crate) fn exact(unshared_bytes: u64) -> Self {
        Self {
            unshared_bytes,
            accuracy: Accuracy::Exact,
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn estimate(unshared_bytes: u64) -> Self {
        Self {
            unshared_bytes,
            accuracy: Accuracy::Estimate,
        }
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn add(&mut self, other: Self) {
        self.unshared_bytes = self.unshared_bytes.saturating_add(other.unshared_bytes);
        if other.accuracy == Accuracy::Estimate {
            self.accuracy = Accuracy::Estimate;
        }
    }

    pub fn is_estimate(&self) -> bool {
        self.accuracy == Accuracy::Estimate
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceUsage {
    pub path: PathBuf,
    pub usage: DiskUsage,
}

/// Measures every non-directory entry under `root` once, without following
/// symlinks or crossing into other filesystems. Hard-linked inodes are
/// measured only for their first path.
#[cfg(unix)]
pub(crate) fn measure_entries(
    root: &std::path::Path,
    mut measure: impl FnMut(&std::path::Path, &std::fs::Metadata) -> crate::Result<DiskUsage>,
) -> crate::Result<DiskUsage> {
    use std::collections::HashSet;
    use std::os::unix::fs::MetadataExt;

    let mut seen = HashSet::new();
    let mut total = DiskUsage::exact(0);
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .same_file_system(true)
    {
        let entry = entry?;
        if entry.file_type().is_dir() {
            continue;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            // Entries deleted mid-walk no longer occupy space.
            Err(error)
                if error.io_error().map(std::io::Error::kind)
                    == Some(std::io::ErrorKind::NotFound) =>
            {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if metadata.nlink() > 1 && !seen.insert((metadata.dev(), metadata.ino())) {
            continue;
        }
        total.add(measure(entry.path(), &metadata)?);
    }
    Ok(total)
}

/// Allocated bytes, used as a labeled upper bound when the filesystem cannot
/// report sharing for an entry.
#[cfg(unix)]
pub(crate) fn allocated_bytes(metadata: &std::fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;

    metadata.blocks().saturating_mul(512)
}

/// Writes `bytes` of incompressible data at `offset`, creating `path` if needed.
#[cfg(test)]
pub(crate) fn write_noise(path: &std::path::Path, offset: u64, bytes: usize) {
    use std::io::{Seek, SeekFrom, Write};

    let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ offset ^ bytes as u64;
    let data = (0..bytes)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect::<Vec<_>>();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .unwrap();
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.write_all(&data).unwrap();
    file.sync_all().unwrap();
}

#[cfg(test)]
pub(crate) const MIB: u64 = 1024 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adding_an_estimate_marks_the_total_as_estimated() {
        let mut total = DiskUsage::exact(10);
        total.add(DiskUsage::exact(5));
        assert_eq!(total, DiskUsage::exact(15));
        total.add(DiskUsage::estimate(1));
        assert_eq!(total, DiskUsage::estimate(16));
        total.add(DiskUsage::exact(4));
        assert_eq!(total, DiskUsage::estimate(20));
    }
}
