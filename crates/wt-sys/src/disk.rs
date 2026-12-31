//! Disk usage that understands APFS copy-on-write sharing.
//!
//! `du` charges every clone for blocks it shares with its siblings. On macOS this module asks the
//! kernel where each file's blocks live (`F_LOG2PHYS_EXT`) and counts each device range once.

use std::collections::HashSet;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};

use wt_core::WtResult;

/// Disk usage of one named root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskEntry {
    pub label: String,
    pub path: PathBuf,
    /// Allocated size as `du` sees it: clones are counted in full, hard links within the root once,
    /// and sparse holes not at all.
    pub apparent_bytes: u64,
    /// Physical bytes referenced by this root and no other analyzed root. References from outside
    /// the analyzed roots, including APFS snapshots, are not visible here.
    pub reclaimable_bytes: u64,
    /// Physical bytes also referenced by at least one other analyzed root.
    pub shared_bytes: u64,
    /// Distinct regular files; hard links within the root count once.
    pub file_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskReport {
    pub entries: Vec<DiskEntry>,
    pub apparent_bytes: u64,
    /// Size of the union of all physical extents.
    pub physical_bytes: u64,
    pub cow_saved_bytes: u64,
    /// False if any file's extents could not be read. Such files are charged their allocated size,
    /// as though they shared nothing except hard links.
    pub exact_physical: bool,
}

/// The address space an extent's offsets belong to. Device ranges are comparable between files;
/// a file whose extents are unknown gets a private space keyed by its inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Space {
    #[cfg_attr(not(any(test, target_os = "macos")), allow(dead_code))]
    Device(u64),
    Inode(u64, u64),
}

/// A half-open byte range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Extent {
    space: Space,
    start: u64,
    end: u64,
}

impl Extent {
    fn len(&self) -> u64 {
        self.end - self.start
    }
}

struct RootUsage {
    extents: Vec<Extent>,
    apparent_bytes: u64,
    file_count: u64,
    exact: bool,
}

/// Measures each `(label, path)` root, attributing physical bytes to the roots that use them.
///
/// Symlinks inside a root are never followed. A root nested inside another is measured only as
/// itself, so a worktree stored under the main checkout is not charged to both. Data that a process
/// has written to a file it still holds open may not have blocks yet, and is then not counted.
pub fn analyze_disk_usage(roots: &[(&str, &Path)]) -> WtResult<DiskReport> {
    let canonical = roots
        .iter()
        .map(|(_, path)| path.canonicalize())
        .collect::<io::Result<Vec<_>>>()?;
    let boundaries = canonical.iter().map(PathBuf::as_path).collect();
    let mut usages = canonical
        .iter()
        .map(|root| scan_root(root, &boundaries))
        .collect::<io::Result<Vec<_>>>()?;
    let extents = usages
        .iter_mut()
        .map(|usage| merge(std::mem::take(&mut usage.extents)))
        .collect::<Vec<_>>();
    let (physical_bytes, reclaimable) = attribute(&extents);

    let entries = roots
        .iter()
        .zip(&usages)
        .zip(extents.iter().zip(reclaimable))
        .map(
            |(((label, path), usage), (extents, reclaimable_bytes))| DiskEntry {
                label: (*label).to_owned(),
                path: path.to_path_buf(),
                apparent_bytes: usage.apparent_bytes,
                reclaimable_bytes,
                shared_bytes: extents.iter().map(Extent::len).sum::<u64>() - reclaimable_bytes,
                file_count: usage.file_count,
            },
        )
        .collect::<Vec<_>>();
    let apparent_bytes = entries
        .iter()
        .map(|entry| entry.apparent_bytes)
        .sum::<u64>();
    Ok(DiskReport {
        entries,
        apparent_bytes,
        physical_bytes,
        cow_saved_bytes: apparent_bytes.saturating_sub(physical_bytes),
        exact_physical: cfg!(target_os = "macos") && usages.iter().all(|usage| usage.exact),
    })
}

/// Files that vanish mid-scan are ignored, because worktrees are usually live. Anything else that
/// cannot be read makes the result inexact instead of failing the whole report.
fn scan_root(root: &Path, boundaries: &HashSet<&Path>) -> io::Result<RootUsage> {
    let mut usage = RootUsage {
        extents: Vec::new(),
        apparent_bytes: 0,
        file_count: 0,
        exact: true,
    };
    let mut linked = HashSet::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if dir == root => return Err(err),
            Err(err) => {
                usage.exact &= err.kind() == io::ErrorKind::NotFound;
                continue;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                usage.exact = false;
                break;
            };
            let path = entry.path();
            // Like `lstat`: describes a symlink itself, not its target.
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(err) => {
                    usage.exact &= err.kind() == io::ErrorKind::NotFound;
                    continue;
                }
            };
            if metadata.is_dir() {
                if !boundaries.contains(path.as_path()) {
                    pending.push(path);
                }
                continue;
            }
            let id = file_id(&path, &metadata);
            if !metadata.is_file() || (has_links(&metadata) && !linked.insert(id)) {
                continue;
            }

            let bytes = match physical_extents(&path) {
                // Not `st_blocks`: APFS also counts space there that was reserved by extending the
                // file but never written, which would show up as a copy-on-write saving.
                Ok(extents) => {
                    let mapped = extents.iter().map(Extent::len).sum();
                    usage.extents.extend(extents);
                    mapped
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => {
                    usage.exact = false;
                    let allocated = allocated_bytes(&metadata);
                    if allocated > 0 {
                        usage.extents.push(Extent {
                            space: Space::Inode(id.0, id.1),
                            start: 0,
                            end: allocated,
                        });
                    }
                    allocated
                }
            };
            usage.apparent_bytes += bytes;
            usage.file_count += 1;
        }
    }
    Ok(usage)
}

#[cfg(unix)]
fn file_id(_path: &Path, metadata: &Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

#[cfg(not(unix))]
fn file_id(path: &Path, _metadata: &Metadata) -> (u64, u64) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    path.hash(&mut hash);
    (0, hash.finish())
}

#[cfg(unix)]
fn has_links(metadata: &Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(metadata) > 1
}

#[cfg(not(unix))]
fn has_links(_metadata: &Metadata) -> bool {
    false
}

#[cfg(unix)]
fn allocated_bytes(metadata: &Metadata) -> u64 {
    // `st_blocks` is always in 512-byte units, whatever the filesystem's block size.
    std::os::unix::fs::MetadataExt::blocks(metadata) * 512
}

#[cfg(not(unix))]
fn allocated_bytes(metadata: &Metadata) -> u64 {
    metadata.len()
}

#[cfg(target_os = "macos")]
fn physical_extents(path: &Path) -> io::Result<Vec<Extent>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    // O_NONBLOCK: the path may have been replaced by a FIFO since it was listed.
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let ranges = map_ranges(metadata.len(), metadata.blksize(), |offset, length| {
        let mut l2p = libc::log2phys {
            l2p_flags: 0,
            l2p_contigbytes: length,
            l2p_devoffset: offset,
        };
        // SAFETY: the descriptor is open and `l2p` is a valid in/out argument for this command.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_LOG2PHYS_EXT, &mut l2p) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok((l2p.l2p_devoffset, l2p.l2p_contigbytes))
    })?;
    Ok(ranges
        .into_iter()
        .map(|(start, end)| Extent {
            space: Space::Device(metadata.dev()),
            start,
            end,
        })
        .collect())
}

#[cfg(not(target_os = "macos"))]
fn physical_extents(_path: &Path) -> io::Result<Vec<Extent>> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Collects a file's device ranges from `query(file_offset, length) -> (device_offset, contiguous)`.
///
/// A negative device offset marks a hole of `contiguous` bytes. Every iteration must advance, so a
/// reply without a positive length is an error; stepping over it block by block could take hours on
/// a large sparse file.
#[cfg(any(test, target_os = "macos"))]
fn map_ranges(
    size: u64,
    block: u64,
    mut query: impl FnMut(i64, i64) -> io::Result<(i64, i64)>,
) -> io::Result<Vec<(u64, u64)>> {
    let size = i64::try_from(size).map_err(io::Error::other)?;
    let mut ranges = Vec::new();
    let mut offset = 0;
    while offset < size {
        let remaining = size - offset;
        let (device, contiguous) = query(offset, remaining)?;
        if contiguous <= 0 {
            return Err(io::Error::other("extent query made no progress"));
        }
        let length = contiguous.min(remaining);
        if let Ok(start) = u64::try_from(device) {
            // Lengths are clipped to end of file, but the final block is allocated in full.
            let end = start + length.unsigned_abs();
            let end = end.checked_next_multiple_of(block).unwrap_or(end);
            ranges.push((start, end));
        }
        offset += length;
    }
    Ok(ranges)
}

/// Sorts extents and joins those that overlap or touch, so a root counts each byte once.
fn merge(mut extents: Vec<Extent>) -> Vec<Extent> {
    extents.sort_unstable();
    extents.dedup_by(|next, last| {
        let joined = next.space == last.space && next.start <= last.end;
        if joined {
            last.end = last.end.max(next.end);
        }
        joined
    });
    extents
}

/// Sweeps the merged extents of every root in address order. Returns the size of their union and,
/// for each root, the bytes no other root covers.
fn attribute(roots: &[Vec<Extent>]) -> (u64, Vec<u64>) {
    let mut events = roots
        .iter()
        .enumerate()
        .flat_map(|(root, extents)| {
            extents.iter().flat_map(move |extent| {
                [
                    (extent.space, extent.start, root, true),
                    (extent.space, extent.end, root, false),
                ]
            })
        })
        .collect::<Vec<_>>();
    events.sort_unstable();

    let mut physical = 0;
    let mut exclusive = vec![0; roots.len()];
    let mut previous = 0;
    let mut covering = 0;
    // XOR of the indices of all covering roots, which is the root itself when there is only one.
    let mut owner = 0;
    for (_, position, root, opens) in events {
        if covering > 0 {
            let length = position - previous;
            physical += length;
            if covering == 1 {
                exclusive[owner] += length;
            }
        }
        if opens {
            covering += 1;
        } else {
            covering -= 1;
        }
        owner ^= root;
        previous = position;
    }
    (physical, exclusive)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(start: u64, end: u64) -> Extent {
        Extent {
            space: Space::Device(1),
            start,
            end,
        }
    }

    #[test]
    fn mapping_stops_on_replies_without_progress() {
        for reply in [
            (0, 0),
            (4096, -1),
            (-1, 0),
            (-1, -4096),
            (i64::MIN, i64::MIN),
        ] {
            let mut calls = 0;
            let result = map_ranges(1 << 40, 4096, |_, _| {
                calls += 1;
                Ok(reply)
            });
            assert!(result.is_err(), "{reply:?}");
            assert_eq!(calls, 1, "{reply:?}");
        }
    }

    #[test]
    fn mapping_handles_empty_files_holes_tails_and_oversized_replies() {
        assert_eq!(
            map_ranges(0, 4096, |_, _| panic!("empty files have no extents")).unwrap(),
            []
        );
        // Data, a hole, then a tail that is not block-aligned.
        let ranges = map_ranges(12_388, 4096, |offset, length| {
            Ok(match offset {
                0 => (40_960, 4096),
                4096 => (-1, 4096),
                _ => (81_920, length),
            })
        });
        assert_eq!(ranges.unwrap(), [(40_960, 45_056), (81_920, 90_112)]);
        // Exactly one block, and a reply longer than the request.
        for contiguous in [4096, 4097, i64::MAX] {
            let ranges = map_ranges(4096, 4096, |_, _| Ok((8192, contiguous))).unwrap();
            assert_eq!(ranges, [(8192, 12_288)]);
        }
        assert_eq!(
            map_ranges(1, 0, |_, _| Ok((i64::MAX, 1))).unwrap(),
            [(i64::MAX as u64, i64::MAX as u64 + 1)]
        );
        assert!(map_ranges(u64::MAX, 4096, |_, _| Ok((0, 1))).is_err());
    }

    #[test]
    fn merging_joins_overlapping_and_touching_ranges_per_space() {
        let elsewhere = Extent {
            space: Space::Device(2),
            start: 10,
            end: 20,
        };
        assert_eq!(
            merge(vec![
                elsewhere,
                device(10, 20),
                device(30, 40),
                device(0, 10),
                device(5, 8),
                device(41, 50),
                device(30, 40),
            ]),
            [device(0, 20), device(30, 40), device(41, 50), elsewhere]
        );
        assert_eq!(merge(Vec::new()), []);
    }

    #[test]
    fn attribution_splits_partial_overlaps() {
        assert_eq!(attribute(&[]), (0, vec![]));
        assert_eq!(attribute(&[vec![], vec![]]), (0, vec![0, 0]));
        // A: 0..100. B: 0..40 and 60..100, with its own block at 200..220. C: 50..70.
        let roots = [
            vec![device(0, 100)],
            vec![device(0, 40), device(60, 100), device(200, 220)],
            vec![device(50, 70)],
        ];
        assert_eq!(attribute(&roots), (120, vec![10, 20, 0]));
        // Ranges that only touch are not shared, nor are equal offsets on different devices.
        let other = Extent {
            space: Space::Device(2),
            ..device(0, 10)
        };
        assert_eq!(
            attribute(&[vec![device(0, 10)], vec![device(10, 20)], vec![other]]),
            (30, vec![10, 10, 10])
        );
    }

    #[cfg(target_os = "macos")]
    mod apfs {
        use std::fs::File;
        use std::io::{Seek, SeekFrom, Write};
        use std::os::unix::fs::{FileExt, PermissionsExt, symlink};

        use super::*;
        use crate::apfs::{CloneOutcome, clone_path};

        const MIB: u64 = 1024 * 1024;

        fn write(path: &Path, size: u64) {
            let data = (0..size).map(|i| (i % 251) as u8).collect::<Vec<_>>();
            let mut file = File::create(path).unwrap();
            file.write_all(&data).unwrap();
            file.sync_all().unwrap();
        }

        /// Creates the named roots in a temporary directory.
        fn roots(names: &[&str]) -> (tempfile::TempDir, Vec<PathBuf>) {
            let temp = tempfile::tempdir().unwrap();
            let paths = names
                .iter()
                .map(|name| temp.path().join(name))
                .collect::<Vec<_>>();
            for path in &paths {
                fs::create_dir(path).unwrap();
            }
            (temp, paths)
        }

        fn analyze(paths: &[PathBuf]) -> DiskReport {
            let roots = paths
                .iter()
                .map(|path| (path.file_name().unwrap().to_str().unwrap(), path.as_path()))
                .collect::<Vec<_>>();
            let report = analyze_disk_usage(&roots).unwrap();
            let entries = &report.entries;
            assert_eq!(
                report.apparent_bytes,
                entries.iter().map(|e| e.apparent_bytes).sum::<u64>()
            );
            assert_eq!(
                report.cow_saved_bytes,
                report.apparent_bytes - report.physical_bytes
            );
            for entry in entries {
                assert!(entry.reclaimable_bytes + entry.shared_bytes <= entry.apparent_bytes);
            }
            report
        }

        fn clone(src: &Path, dst: &Path) {
            assert_eq!(clone_path(src, dst).unwrap(), CloneOutcome::Cloned);
        }

        #[test]
        fn clones_share_blocks_until_one_is_modified() {
            let size = 2 * MIB;
            let (_temp, paths) = roots(&["a", "b", "c"]);
            write(&paths[0].join("data"), size);
            for path in &paths[1..] {
                clone(&paths[0].join("data"), &path.join("data"));
            }

            let report = analyze(&paths);
            assert!(report.exact_physical);
            assert_eq!(report.apparent_bytes, 3 * size);
            assert_eq!(report.physical_bytes, size);
            assert_eq!(report.cow_saved_bytes, 2 * size);
            for entry in &report.entries {
                assert_eq!(entry.apparent_bytes, size);
                assert_eq!(entry.reclaimable_bytes, 0);
                assert_eq!(entry.shared_bytes, size);
                assert_eq!(entry.file_count, 1);
            }

            let modified = File::options()
                .write(true)
                .open(paths[1].join("data"))
                .unwrap();
            modified.write_all_at(&[0xff; 4096], MIB).unwrap();
            modified.sync_all().unwrap();

            let report = analyze(&paths);
            let [a, b, c] = &report.entries[..] else {
                panic!("expected three entries");
            };
            // APFS may copy a little more than the block that was written.
            assert!((4096..=65_536).contains(&b.reclaimable_bytes), "{b:?}");
            assert_eq!(b.shared_bytes, size - b.reclaimable_bytes);
            for untouched in [a, c] {
                assert_eq!(untouched.reclaimable_bytes, 0);
                assert_eq!(untouched.shared_bytes, size);
            }
            assert_eq!(report.physical_bytes, size + b.reclaimable_bytes);
            assert!(report.exact_physical);
        }

        #[test]
        fn clones_within_one_root_are_reclaimable_once() {
            let (_temp, paths) = roots(&["a"]);
            write(&paths[0].join("one"), MIB);
            clone(&paths[0].join("one"), &paths[0].join("two"));
            let report = analyze(&paths);
            assert_eq!(report.apparent_bytes, 2 * MIB);
            assert_eq!(report.entries[0].reclaimable_bytes, MIB);
            assert_eq!(report.entries[0].shared_bytes, 0);
        }

        #[test]
        fn empty_and_partial_block_files() {
            let (_temp, paths) = roots(&["none", "zero", "tiny"]);
            File::create(paths[1].join("zero")).unwrap();
            write(&paths[2].join("tiny"), 1);
            let report = analyze(&paths);
            assert!(report.exact_physical);
            assert_eq!(report.entries[0].file_count, 0);
            assert_eq!(report.entries[1].file_count, 1);
            assert_eq!(report.entries[1].apparent_bytes, 0);
            assert_eq!(report.entries[1].reclaimable_bytes, 0);
            assert_eq!(report.entries[2].apparent_bytes, 4096);
            assert_eq!(report.entries[2].reclaimable_bytes, 4096);

            let empty = analyze_disk_usage(&[]).unwrap();
            assert_eq!(empty.entries, []);
            assert_eq!(empty.physical_bytes, 0);
        }

        #[test]
        fn sparse_holes_occupy_nothing() {
            let (_temp, paths) = roots(&["hole", "sparse"]);
            // Past 4 GiB, so 32-bit lengths anywhere in the query would show up.
            File::create(paths[0].join("hole"))
                .unwrap()
                .set_len(6 << 30)
                .unwrap();
            let mut sparse = File::create(paths[1].join("sparse")).unwrap();
            sparse.write_all(&[1; 4096]).unwrap();
            sparse.seek(SeekFrom::Start(5 << 30)).unwrap();
            sparse.write_all(&[2; 5000]).unwrap();
            sparse.sync_all().unwrap();

            let report = analyze(&paths);
            assert!(report.exact_physical);
            assert_eq!(report.entries[0].apparent_bytes, 0);
            assert_eq!(report.entries[0].reclaimable_bytes, 0);
            let sparse = &report.entries[1];
            assert!((12_288..MIB).contains(&sparse.reclaimable_bytes));
            assert!((12_288..MIB).contains(&sparse.apparent_bytes));
        }

        #[test]
        fn reserved_but_unwritten_space_is_not_a_saving() {
            let (_temp, paths) = roots(&["a"]);
            let mut file = File::create(paths[0].join("extended")).unwrap();
            file.write_all(&[1; 65_536]).unwrap();
            file.set_len(10 * MIB).unwrap();
            // APFS assigns blocks when the file is closed.
            drop(file);
            let report = analyze(&paths);
            assert!(report.exact_physical);
            assert!(report.physical_bytes >= 65_536);
            assert_eq!(report.cow_saved_bytes, 0);
        }

        #[test]
        fn hard_links_count_once_per_root_and_share_between_roots() {
            let (_temp, paths) = roots(&["a", "b"]);
            let original = paths[0].join("original");
            write(&original, MIB);
            fs::hard_link(&original, paths[0].join("link")).unwrap();
            let report = analyze(&paths);
            assert_eq!(report.entries[0].file_count, 1);
            assert_eq!(report.apparent_bytes, MIB);
            assert_eq!(report.entries[0].reclaimable_bytes, MIB);

            fs::hard_link(&original, paths[1].join("link")).unwrap();
            let report = analyze(&paths);
            assert_eq!(report.apparent_bytes, 2 * MIB);
            assert_eq!(report.physical_bytes, MIB);
            for entry in &report.entries {
                assert_eq!(entry.reclaimable_bytes, 0);
                assert_eq!(entry.shared_bytes, MIB);
            }
        }

        #[test]
        fn symlinks_and_special_files_are_ignored() {
            let (temp, paths) = roots(&["a"]);
            let outside = temp.path().join("outside");
            fs::create_dir(&outside).unwrap();
            write(&outside.join("data"), MIB);
            symlink(outside.join("data"), paths[0].join("file")).unwrap();
            symlink(&outside, paths[0].join("dir")).unwrap();
            symlink(&paths[0], paths[0].join("cycle")).unwrap();
            symlink("missing", paths[0].join("dangling")).unwrap();
            let _socket = std::os::unix::net::UnixListener::bind(paths[0].join("socket")).unwrap();

            let report = analyze(&paths);
            assert!(report.exact_physical);
            assert_eq!(report.entries[0].file_count, 0);
            assert_eq!(report.apparent_bytes, 0);
            assert_eq!(report.physical_bytes, 0);
            assert!(physical_extents(&paths[0].join("file")).is_err());
        }

        #[test]
        fn nested_roots_are_not_charged_to_their_parent() {
            let (_temp, mut paths) = roots(&["outer"]);
            let nested = paths[0].join("nested");
            fs::create_dir(&nested).unwrap();
            write(&paths[0].join("data"), MIB);
            write(&nested.join("data"), 2 * MIB);
            paths.push(nested);
            let report = analyze(&paths);
            assert_eq!(report.entries[0].reclaimable_bytes, MIB);
            assert_eq!(report.entries[1].reclaimable_bytes, 2 * MIB);
            assert_eq!(report.apparent_bytes, 3 * MIB);
        }

        #[test]
        fn unreadable_files_are_estimated() {
            if unsafe { libc::geteuid() } == 0 {
                return;
            }
            let (_temp, paths) = roots(&["a", "b"]);
            let locked = paths[0].join("locked");
            write(&locked, MIB);
            fs::hard_link(&locked, paths[1].join("locked")).unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            let report = analyze(&paths);
            assert!(!report.exact_physical);
            assert_eq!(report.apparent_bytes, 2 * MIB);
            assert_eq!(report.physical_bytes, MIB);
        }

        #[test]
        fn missing_root_is_an_error() {
            let (_temp, paths) = roots(&["a"]);
            assert!(analyze_disk_usage(&[("gone", &paths[0].join("gone"))]).is_err());
        }
    }
}
