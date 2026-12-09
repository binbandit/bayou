use std::collections::VecDeque;
use std::ffi::{CString, OsString};
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use plist::Value;

use crate::backend::{
    AttachSpec, AttachedVolume, ExpectedBacking, FrozenMountHandle, MountStatus, StorageBackend,
};
use crate::error::{BayouError, Result};
use crate::fast_git;

const DISKUTIL: &str = "/usr/sbin/diskutil";
const HDIUTIL: &str = "/usr/bin/hdiutil";
const MOUNT: &str = "/sbin/mount";

#[derive(Debug, Default, Clone)]
pub struct AsifShadowBackend;

impl AsifShadowBackend {
    pub fn new() -> Self {
        Self
    }
}

impl StorageBackend for AsifShadowBackend {
    fn check_support(&self) -> Result<()> {
        let version = read_macos_product_version()
            .map_err(|error| BayouError::UnsupportedPlatform(error.to_string()))?;
        if !matches!(parse_macos_major_version(&version), Some(16..)) {
            return Err(BayouError::UnsupportedPlatform(format!(
                "ASIF shadow storage requires macOS 26 (Tahoe) or later (found {:?})",
                version.trim()
            )));
        }

        if !fs::metadata(DISKUTIL)
            .is_ok_and(|metadata| metadata.is_file() && metadata.mode() & 0o111 != 0)
        {
            return Err(BayouError::UnsupportedPlatform(format!(
                "{DISKUTIL} is unavailable or not executable"
            )));
        }
        Ok(())
    }

    fn create_blank_image(
        &self,
        image_path: &Path,
        logical_size: &str,
        volume_name: &str,
    ) -> Result<()> {
        fs::create_dir_all(parent_dir(image_path))?;
        run(Command::new(DISKUTIL)
            .args(["image", "create", "blank", "--format", "ASIF", "--size"])
            .arg(logical_size)
            .arg("--volumeName")
            .arg(volume_name)
            .args(["-fs", "APFS"])
            .arg(image_path))?;
        Ok(())
    }

    fn seed_directory(
        &self,
        src_dir: &Path,
        dst_mount: &Path,
        exclude_paths: &[String],
    ) -> Result<()> {
        let normalized_excludes: Vec<PathBuf> = exclude_paths
            .iter()
            .filter_map(|raw| {
                let p = Path::new(raw.trim());
                let stripped = p.strip_prefix(".").unwrap_or(p);
                (!stripped.as_os_str().is_empty()).then(|| stripped.to_path_buf())
            })
            .collect();
        copy_tree_filtered(src_dir, dst_mount, Path::new(""), &normalized_excludes)?;

        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dst_mount.join(".metadata_never_index"))?;
        Ok(())
    }

    fn attach(&self, spec: &AttachSpec) -> Result<AttachedVolume> {
        fs::create_dir_all(parent_dir(&spec.mount_point))?;
        match fs::symlink_metadata(&spec.mount_point) {
            Ok(_) if self.is_mounted(&spec.mount_point) => {
                return Err(BayouError::Backend(format!(
                    "mount point already mounted: {}",
                    spec.mount_point.display()
                )));
            }
            Ok(_) => fs::remove_dir(&spec.mount_point).map_err(|error| {
                BayouError::Backend(format!(
                    "cannot use mount point {}: {error}",
                    spec.mount_point.display()
                ))
            })?,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        if !spec.read_only
            && let Some(shadow) = &spec.writable_shadow
        {
            fs::create_dir_all(parent_dir(shadow))?;
        }

        let output = run(Command::new(DISKUTIL).args(build_attach_args(spec)))?;
        let device = parse_attached_device(&output.stdout).inspect_err(|_| {
            if self.is_mounted(&spec.mount_point) {
                let _ = run(Command::new(DISKUTIL).arg("eject").arg(&spec.mount_point));
            }
        })?;
        Ok(AttachedVolume {
            device,
            mount_point: spec.mount_point.clone(),
        })
    }

    fn detach(
        &self,
        expected: &ExpectedBacking,
        mount_point: &Path,
        kill_open_processes: bool,
        force: bool,
    ) -> Result<()> {
        // Never trust a persisted `/dev/diskN` identifier: macOS reassigns disk numbers across
        // ejects and reboots. Verify the exact backing image and shadow layer currently mounted at
        // `mount_point` via `hdiutil info -plist` before signaling processes or ejecting.
        if !check_mount_boundary(mount_point)? {
            let _ = fs::remove_dir(mount_point);
            return Ok(());
        }

        let target = verify_expected_mounted_disk(mount_point, expected)?;

        // Try fast `hdiutil detach` first (~100ms vs ~400ms for `diskutil eject`). Only scan and
        // signal open processes if the initial clean detach reports busy.
        if run(Command::new(HDIUTIL).arg("detach").arg(&target)).is_ok() {
            let _ = fs::remove_dir(mount_point);
            return Ok(());
        }

        if kill_open_processes {
            terminate_open_processes(mount_point);
            if run(Command::new(HDIUTIL).arg("detach").arg(&target)).is_ok() {
                let _ = fs::remove_dir(mount_point);
                return Ok(());
            }
        }

        if force
            && run(Command::new(HDIUTIL)
                .args(["detach", "-force"])
                .arg(&target))
            .is_ok()
        {
            let _ = fs::remove_dir(mount_point);
            return Ok(());
        }

        match run(Command::new(DISKUTIL).arg("eject").arg(&target)) {
            Err(_) if force => {
                run(Command::new(DISKUTIL).args(["eject", "force"]).arg(&target))?;
            }
            result => {
                result?;
            }
        }
        let _ = fs::remove_dir(mount_point);
        Ok(())
    }

    fn compact(&self, base_image: &Path, shadows: &[PathBuf], dest_image: &Path) -> Result<()> {
        let parent = parent_dir(dest_image);
        fs::create_dir_all(parent)?;
        let dest_metadata = match fs::metadata(dest_image) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        for source in std::iter::once(base_image).chain(shadows.iter().map(PathBuf::as_path)) {
            let metadata = fs::metadata(source)?;
            if dest_metadata
                .as_ref()
                .is_some_and(|dest| (dest.dev(), dest.ino()) == (metadata.dev(), metadata.ino()))
            {
                return Err(BayouError::Backend(format!(
                    "compaction destination overlaps input: {}",
                    source.display()
                )));
            }
        }

        let scratch = CompactDirectory::new(parent)?;
        let mut current = base_image.to_path_buf();
        if shadows.is_empty() {
            current = scratch.0.join("copy.asif");
            fast_git::clone_or_copy_file(base_image, &current)?;
        } else {
            for (index, shadow) in shadows.iter().enumerate() {
                let next = scratch.0.join(format!("{index}.asif"));
                run(Command::new(DISKUTIL)
                    .args(["image", "create", "from", "--format", "ASIF", "--shadow"])
                    .arg(shadow)
                    .arg(&current)
                    .arg(&next))?;
                if index != 0 {
                    fs::remove_file(&current)?;
                }
                current = next;
            }
        }
        fs::rename(current, dest_image)?;
        Ok(())
    }

    fn clone_backing_file(&self, src: &Path, dst: &Path) -> Result<()> {
        fs::create_dir_all(parent_dir(dst))?;
        fast_git::clone_or_copy_file(src, dst)?;
        Ok(())
    }

    fn is_mounted(&self, mount_point: &Path) -> bool {
        if mount_point.parent().is_none() {
            return false;
        }
        match (
            fs::metadata(mount_point),
            fs::metadata(parent_dir(mount_point)),
        ) {
            (Ok(mount), Ok(parent)) => mount.dev() != parent.dev(),
            _ => false,
        }
    }

    fn mount_status(&self, mount_point: &Path, expected: &ExpectedBacking) -> Result<MountStatus> {
        if !check_mount_boundary(mount_point)? {
            return Ok(MountStatus::NotMounted);
        }
        match lookup_attached_image_for_mount(mount_point)? {
            Some(info) if info.matches(expected) => Ok(MountStatus::MountedExpected),
            _ => Ok(MountStatus::MountedForeign),
        }
    }

    fn open_processes(&self, mount_point: &Path) -> Vec<u32> {
        if !self.is_mounted(mount_point) {
            return Vec::new();
        }
        list_non_ancestor_open_pids(mount_point)
            .into_iter()
            .filter_map(|p| u32::try_from(p).ok())
            .collect()
    }

    fn physical_bytes(&self, path: &Path) -> u64 {
        fs::metadata(path).map_or(0, |metadata| metadata.blocks() * 512)
    }

    fn exclude_from_backups(&self, root: &Path) {
        // Set the native Time Machine exclusion xattr directly (~0.1ms vs ~11s for `tmutil`).
        let mut plist_bytes = Vec::new();
        if plist::to_writer_binary(&mut plist_bytes, &Value::String("com.apple.backupd".into()))
            .is_ok()
            && let Ok(c_path) = CString::new(root.as_os_str().as_bytes())
        {
            const XATTR_NAME: &std::ffi::CStr = c"com.apple.metadata:com_apple_backup_excludeItem";
            // SAFETY: Valid NUL-terminated path, xattr name, and initialized byte buffer.
            let rc = unsafe {
                libc::setxattr(
                    c_path.as_ptr(),
                    XATTR_NAME.as_ptr(),
                    plist_bytes.as_ptr().cast(),
                    plist_bytes.len(),
                    0,
                    0,
                )
            };
            if rc == 0 {
                return;
            }
        }
        let _ = Command::new("/usr/bin/tmutil")
            .arg("addexclusion")
            .arg(root)
            .output();
    }

    fn volume_modtime(&self, mount_point: &Path) -> Option<(i64, i64)> {
        read_volume_modtime(mount_point)
    }

    fn freeze_mount_readonly(
        &self,
        expected: &ExpectedBacking,
        mount_point: &Path,
        inspect_mount: &Path,
    ) -> Result<Option<FrozenMountHandle>> {
        if !check_mount_boundary(mount_point)? {
            return Ok(None);
        }
        let Some(slice_dev) = statfs_mount_device(mount_point) else {
            return Ok(None);
        };
        let target = verify_expected_mounted_disk(mount_point, expected)?;
        let Some(whole_disk) = target.to_str().filter(|s| s.starts_with("/dev/disk")) else {
            return Ok(None);
        };
        let whole_disk = whole_disk.to_string();

        // Cleanly unmount the live APFS volume WITHOUT detaching the underlying ASIF disk device.
        // Never use MNT_FORCE here so any process holding an open FD causes a clean EBUSY failure.
        // If raw `unmount(2)` reports transient EBUSY right after attach (e.g. macOS `fseventsd`
        // probing `.metadata_never_index`), check user PIDs first and then coordinate cleanly via
        // `diskutil unmount` (which asks system daemons to release without detaching `/dev/diskN`).
        if let Err(err) = unmount_path(mount_point, false) {
            if err.raw_os_error() == Some(libc::EBUSY) {
                // Check both fast libproc (cwd/open FDs) and lsof (which also detects mmap'd
                // regions and executing binaries with closed FDs) on the EBUSY path.
                let mut busy = list_non_ancestor_open_pids(mount_point);
                if busy.is_empty() {
                    busy = list_non_ancestor_lsof_pids(mount_point);
                }
                if !busy.is_empty() {
                    return Err(BayouError::BusyWorkspace {
                        name: mount_point.display().to_string(),
                        detail: format!(
                            "active process(es) {:?} still have open files in {}",
                            busy,
                            mount_point.display()
                        ),
                    });
                }
                run(Command::new(DISKUTIL).arg("unmount").arg(mount_point)).map_err(|e| {
                    BayouError::Backend(format!(
                        "could not cleanly unmount {} for frozen verification: {e}",
                        mount_point.display()
                    ))
                })?;
            } else {
                return Err(BayouError::Backend(format!(
                    "could not cleanly unmount {} for frozen verification: {err}",
                    mount_point.display()
                )));
            }
        }

        if let Err(err) = fs::create_dir_all(inspect_mount) {
            let _ = mount_apfs_device(&slice_dev, mount_point, false);
            return Err(err.into());
        }

        if let Err(err) = mount_apfs_device(&slice_dev, inspect_mount, true) {
            let _ = fs::remove_dir(inspect_mount);
            if mount_apfs_device(&slice_dev, mount_point, false).is_err() {
                let _ = detach_whole_disk(&whole_disk, true);
                let _ = fs::remove_dir(mount_point);
            }
            return Err(err);
        }

        Ok(Some(FrozenMountHandle {
            whole_disk,
            slice_dev,
            original_mount: mount_point.to_path_buf(),
            inspect_mount: inspect_mount.to_path_buf(),
        }))
    }

    fn finalize_frozen_mount(&self, handle: FrozenMountHandle) -> Result<()> {
        if unmount_path(&handle.inspect_mount, false).is_err() {
            let _ = unmount_path(&handle.inspect_mount, true);
        }
        let _ = fs::remove_dir(&handle.inspect_mount);
        detach_whole_disk(&handle.whole_disk, true)?;
        let _ = fs::remove_dir(&handle.original_mount);
        Ok(())
    }

    fn restore_frozen_mount(
        &self,
        handle: FrozenMountHandle,
        restore_spec: &AttachSpec,
    ) -> Result<Option<String>> {
        if unmount_path(&handle.inspect_mount, false).is_err() {
            let _ = unmount_path(&handle.inspect_mount, true);
        }
        let _ = fs::remove_dir(&handle.inspect_mount);
        let _ = fs::create_dir_all(&handle.original_mount);
        if mount_apfs_device(&handle.slice_dev, &handle.original_mount, false).is_ok() {
            return Ok(None);
        }
        let _ = detach_whole_disk(&handle.whole_disk, true);
        let restored = self.attach(restore_spec)?;
        Ok(Some(restored.device))
    }
}

fn unmount_path(mount_point: &Path, force: bool) -> io::Result<()> {
    let c_path = CString::new(mount_point.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "NUL byte in mount path"))?;
    let flags = if force { libc::MNT_FORCE } else { 0 };
    // SAFETY: `c_path` is a valid NUL-terminated path.
    if unsafe { libc::unmount(c_path.as_ptr(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn mount_apfs_device(slice_dev: &str, mount_point: &Path, read_only: bool) -> Result<()> {
    let opts = if read_only {
        "rdonly,nodev,nosuid,noowners,noatime,nobrowse"
    } else {
        "nodev,nosuid,noowners,noatime,nobrowse"
    };
    run(Command::new(MOUNT)
        .args(["-t", "apfs", "-o", opts, slice_dev])
        .arg(mount_point))?;
    Ok(())
}

fn detach_whole_disk(whole_disk: &str, force: bool) -> Result<()> {
    if run(Command::new(HDIUTIL).arg("detach").arg(whole_disk)).is_ok() {
        return Ok(());
    }
    if force
        && run(Command::new(HDIUTIL)
            .args(["detach", "-force"])
            .arg(whole_disk))
        .is_ok()
    {
        return Ok(());
    }
    match run(Command::new(DISKUTIL).arg("eject").arg(whole_disk)) {
        Err(_) if force => {
            run(Command::new(DISKUTIL)
                .args(["eject", "force"])
                .arg(whole_disk))?;
        }
        result => {
            result?;
        }
    }
    Ok(())
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Strictly check whether `mount_point` crosses a filesystem boundary relative to its parent.
/// Unlike `is_mounted`, stat/permission errors are propagated so callers never mistake an
/// inaccessible live mount for an unmounted directory.
fn check_mount_boundary(mount_point: &Path) -> Result<bool> {
    if mount_point.parent().is_none() {
        return Ok(false);
    }
    let mount_meta = match fs::metadata(mount_point) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let parent_meta = fs::metadata(parent_dir(mount_point))?;
    Ok(mount_meta.dev() != parent_meta.dev())
}

fn run(command: &mut Command) -> Result<Output> {
    let output = command
        .output()
        .map_err(|error| BayouError::Backend(format!("could not run {command:?}: {error}")))?;
    if !output.status.success() {
        return Err(BayouError::CommandFailed {
            cmd: format!("{command:?}"),
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(output)
}

fn parse_macos_major_version(version: &str) -> Option<u32> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.parse().ok()?;
    parts
        .all(|part| part.parse::<u32>().is_ok())
        .then_some(major)
}

fn build_attach_args(spec: &AttachSpec) -> Vec<OsString> {
    let mut args = [
        "image",
        "--plist",
        "attach",
        "--nobrowse",
        "--mountOptions",
        "noatime",
        "--mountPoint",
    ]
    .map(OsString::from)
    .to_vec();
    args.push(spec.mount_point.as_os_str().to_owned());
    if spec.read_only {
        args.push("--readOnly".into());
    }
    let writable = spec.writable_shadow.as_ref().filter(|_| !spec.read_only);
    for shadow in spec.readonly_shadows.iter().chain(writable) {
        args.push("--shadow".into());
        args.push(shadow.as_os_str().to_owned());
    }
    args.push(spec.base_image.as_os_str().to_owned());
    args
}

fn parse_attached_device(plist_bytes: &[u8]) -> Result<String> {
    let plist = Value::from_reader_xml(plist_bytes)
        .map_err(|error| BayouError::Backend(format!("invalid diskutil attach plist: {error}")))?;
    let mut slice_disk = None;
    let disk = find_whole_disk(&plist, &mut slice_disk)
        .or(slice_disk)
        .ok_or_else(|| {
            BayouError::Backend("diskutil attach plist contains no disk device".into())
        })?;
    Ok(format!("/dev/{disk}"))
}

fn find_whole_disk<'a>(value: &'a Value, slice_disk: &mut Option<&'a str>) -> Option<&'a str> {
    match value {
        Value::Dictionary(dict) => {
            for key in ["WholeDisk", "dev-entry", "DeviceIdentifier", "BSDName"] {
                if let Some(identifier) = dict.get(key).and_then(Value::as_string)
                    && let Some((disk, is_whole)) = disk_identifier(identifier)
                {
                    if is_whole {
                        return Some(disk);
                    }
                    slice_disk.get_or_insert(disk);
                }
            }
            dict.get("system-entities")
                .and_then(|entities| find_whole_disk(entities, slice_disk))
                .or_else(|| {
                    dict.iter()
                        .filter(|(key, _)| *key != "system-entities")
                        .find_map(|(_, nested)| find_whole_disk(nested, slice_disk))
                })
        }
        Value::Array(values) => values
            .iter()
            .find_map(|nested| find_whole_disk(nested, slice_disk)),
        _ => None,
    }
}

fn disk_identifier(identifier: &str) -> Option<(&str, bool)> {
    let identifier = identifier.strip_prefix("/dev/").unwrap_or(identifier);
    let identifier = identifier
        .strip_prefix("rdisk")
        .map_or(identifier, |_| &identifier[1..]);
    let mut parts = identifier.strip_prefix("disk")?.split('s');
    let disk_number = parts.next()?;
    let is_number = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if !is_number(disk_number) {
        return None;
    }

    let disk = &identifier[..("disk".len() + disk_number.len())];
    match parts.next() {
        None => Some((disk, true)),
        Some(slice) if is_number(slice) && parts.all(is_number) => Some((disk, false)),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AttachedImageInfo {
    image_path: PathBuf,
    shadow_path: Option<PathBuf>,
    whole_disk: Option<String>,
}

impl AttachedImageInfo {
    fn matches(&self, expected: &ExpectedBacking) -> bool {
        if !same_path(&self.image_path, &expected.base_image) {
            return false;
        }
        match (&self.shadow_path, &expected.top_shadow) {
            (Some(actual), Some(exp)) => same_path(actual, exp),
            (None, None) => true,
            _ => false,
        }
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(canon_parent) = fs::canonicalize(parent)
    {
        return canon_parent.join(name);
    }
    path.to_path_buf()
}

fn same_path(a: &Path, b: &Path) -> bool {
    normalize_path(a) == normalize_path(b)
}

fn statfs_mount_device(mount_point: &Path) -> Option<String> {
    let c_path = CString::new(mount_point.as_os_str().as_bytes()).ok()?;
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is a valid NUL-terminated path and `sfs` is valid writable memory.
    if unsafe { libc::statfs(c_path.as_ptr(), &mut sfs) } != 0 {
        return None;
    }
    // SAFETY: Kernel always NUL-terminates `f_mntonname` and `f_mntfromname`.
    let mnt_on = unsafe { std::ffi::CStr::from_ptr(sfs.f_mntonname.as_ptr()) }
        .to_str()
        .ok()?;
    if normalize_path(Path::new(mnt_on)) != normalize_path(mount_point) {
        return None;
    }
    let mnt_from = unsafe { std::ffi::CStr::from_ptr(sfs.f_mntfromname.as_ptr()) }
        .to_str()
        .ok()?;
    mnt_from
        .starts_with("/dev/disk")
        .then(|| mnt_from.to_string())
}

#[cfg(test)]
fn find_attached_image_for_mount(
    plist_bytes: &[u8],
    mount_point: &Path,
) -> Result<Option<AttachedImageInfo>> {
    find_attached_image_for_mount_with_dev(plist_bytes, mount_point, None)
}

fn find_attached_image_for_mount_with_dev(
    plist_bytes: &[u8],
    mount_point: &Path,
    mounted_dev: Option<&str>,
) -> Result<Option<AttachedImageInfo>> {
    let plist = Value::from_reader_xml(plist_bytes)
        .map_err(|e| BayouError::Backend(format!("invalid hdiutil info plist: {e}")))?;
    let Some(images) = plist
        .as_dictionary()
        .and_then(|d| d.get("images"))
        .and_then(Value::as_array)
    else {
        return Ok(None);
    };

    let target_mount = normalize_path(mount_point);
    for entry in images {
        let Some(dict) = entry.as_dictionary() else {
            continue;
        };
        let Some(entities) = dict.get("system-entities").and_then(Value::as_array) else {
            continue;
        };
        let mounts_target = entities.iter().any(|ent| {
            let Some(d) = ent.as_dictionary() else {
                return false;
            };
            let by_mount = d
                .get("mount-point")
                .and_then(Value::as_string)
                .is_some_and(|mp| normalize_path(Path::new(mp)) == target_mount);
            let by_dev = mounted_dev.is_some_and(|dev| {
                d.get("dev-entry")
                    .and_then(Value::as_string)
                    .is_some_and(|e| e == dev)
            });
            by_mount || by_dev
        });
        if !mounts_target {
            continue;
        }

        let Some(image_path) = dict.get("image-path").and_then(Value::as_string) else {
            continue;
        };
        let shadow_path = dict
            .get("shadow-path")
            .and_then(Value::as_string)
            .map(PathBuf::from);
        let mut slice_disk = None;
        let whole_disk = find_whole_disk(entry, &mut slice_disk)
            .or(slice_disk)
            .map(|d| format!("/dev/{d}"));

        return Ok(Some(AttachedImageInfo {
            image_path: PathBuf::from(image_path),
            shadow_path,
            whole_disk,
        }));
    }

    Ok(None)
}

/// Query `hdiutil info -plist` to identify the disk image mounted at `mount_point`, matching by
/// either `mount-point` or the kernel's `statfs` device node and briefly retrying on transient
/// IOKit/DiskArbitration registry lag during concurrent attach/detach activity.
fn lookup_attached_image_for_mount(mount_point: &Path) -> Result<Option<AttachedImageInfo>> {
    let mounted_dev = statfs_mount_device(mount_point);
    for attempt in 0..4 {
        let output = run(Command::new(HDIUTIL).args(["info", "-plist"]))?;
        if let Some(info) = find_attached_image_for_mount_with_dev(
            &output.stdout,
            mount_point,
            mounted_dev.as_deref(),
        )? {
            return Ok(Some(info));
        }
        if attempt < 3 {
            thread::sleep(Duration::from_millis(50 * (attempt + 1) as u64));
        }
    }
    Ok(None)
}

fn verify_expected_mounted_disk(
    mount_point: &Path,
    expected: &ExpectedBacking,
) -> Result<OsString> {
    let Some(info) = lookup_attached_image_for_mount(mount_point)? else {
        return Err(BayouError::Backend(format!(
            "refusing to detach {}: mounted volume is not a tracked bayou disk image",
            mount_point.display()
        )));
    };
    if !info.matches(expected) {
        return Err(BayouError::Backend(format!(
            "refusing to detach {}: mounted image/shadow ({}, {:?}) does not match expected ({}, {:?})",
            mount_point.display(),
            info.image_path.display(),
            info.shadow_path,
            expected.base_image.display(),
            expected.top_shadow
        )));
    }
    Ok(info
        .whole_disk
        .map(OsString::from)
        .unwrap_or_else(|| mount_point.as_os_str().to_owned()))
}

fn read_macos_product_version() -> io::Result<String> {
    const NAME: &std::ffi::CStr = c"kern.osproductversion";
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: Valid NUL-terminated sysctl name and initialized mutable output buffer.
    let rc = unsafe {
        libc::sysctlbyname(
            NAME.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let slice = &buf[..len];
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    Ok(String::from_utf8_lossy(&slice[..end]).into_owned())
}

fn read_volume_modtime(mount_point: &Path) -> Option<(i64, i64)> {
    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
    const ATTR_VOL_INFO: u32 = 0x8000_0000;
    const FSOPT_NOFOLLOW: u32 = 0x0000_0001;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    unsafe extern "C" {
        fn getattrlist(
            path: *const libc::c_char,
            alist: *mut AttrList,
            attribute_buffer: *mut libc::c_void,
            buffer_size: libc::size_t,
            options: libc::c_uint,
        ) -> libc::c_int;
    }

    let c_path = CString::new(mount_point.as_os_str().as_bytes()).ok()?;
    let mut al = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_MODTIME,
        volattr: ATTR_VOL_INFO,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    // Returned buffer layout is 4-byte aligned: [len: u32 (0..4), tv_sec: i64 (4..12), tv_nsec: i64 (12..20)].
    let mut buf = [0u8; 32];
    // SAFETY: `c_path`, `al`, and `buf` are valid for the duration of the syscall.
    let rc = unsafe {
        getattrlist(
            c_path.as_ptr(),
            &mut al,
            buf.as_mut_ptr().cast(),
            buf.len(),
            FSOPT_NOFOLLOW,
        )
    };
    if rc != 0 {
        return None;
    }
    let len = u32::from_ne_bytes(buf[0..4].try_into().ok()?) as usize;
    if len < 20 {
        return None;
    }
    let tv_sec = i64::from_ne_bytes(buf[4..12].try_into().ok()?);
    let tv_nsec = i64::from_ne_bytes(buf[12..20].try_into().ok()?);
    Some((tv_sec, tv_nsec))
}

unsafe extern "C" {
    fn proc_listallpids(buffer: *mut libc::c_void, buffersize: libc::c_int) -> libc::c_int;
    fn proc_pidinfo(
        pid: libc::c_int,
        flavor: libc::c_int,
        arg: u64,
        buffer: *mut libc::c_void,
        buffersize: libc::c_int,
    ) -> libc::c_int;
    fn proc_pidfdinfo(
        pid: libc::c_int,
        fd: libc::c_int,
        flavor: libc::c_int,
        buffer: *mut libc::c_void,
        buffersize: libc::c_int,
    ) -> libc::c_int;
}

const PROC_PIDLISTFDS: libc::c_int = 1;
const PROC_PIDTBSDINFO: libc::c_int = 3;
const PROC_PIDVNODEPATHINFO: libc::c_int = 9;
const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
const PROX_FDTYPE_VNODE: u32 = 1;
const SIZEOF_PROC_BSDINFO: usize = 136;
const OFF_BSD_PPID: usize = 16;
const OFF_BSD_UID: usize = 20;
const SIZEOF_PROC_VNODEPATHINFO: usize = 2352;
const OFF_VPI_CDIR_DEV: usize = 0;
const OFF_VPI_RDIR_DEV: usize = 1176;
const SIZEOF_VNODE_FDINFOWITHPATH: usize = 1200;
const OFF_FDVPI_DEV: usize = 24;

fn read_pid_bsd_info(pid: libc::pid_t) -> Option<(libc::pid_t, u32)> {
    let mut buf = [0u8; SIZEOF_PROC_BSDINFO];
    // SAFETY: `buf` matches `sizeof(struct proc_bsdinfo)`.
    let n = unsafe {
        proc_pidinfo(
            pid,
            PROC_PIDTBSDINFO,
            0,
            buf.as_mut_ptr().cast(),
            buf.len() as libc::c_int,
        )
    };
    if n < SIZEOF_PROC_BSDINFO as libc::c_int {
        return None;
    }
    let ppid =
        u32::from_ne_bytes(buf[OFF_BSD_PPID..OFF_BSD_PPID + 4].try_into().ok()?) as libc::pid_t;
    let uid = u32::from_ne_bytes(buf[OFF_BSD_UID..OFF_BSD_UID + 4].try_into().ok()?);
    Some((ppid, uid))
}

fn ancestor_pids() -> Vec<libc::pid_t> {
    let mut ancestors = Vec::new();
    let mut cur = std::process::id() as libc::pid_t;
    for _ in 0..64 {
        if cur <= 1 || ancestors.contains(&cur) {
            break;
        }
        ancestors.push(cur);
        let Some((ppid, _)) = read_pid_bsd_info(cur) else {
            break;
        };
        if ppid == cur {
            break;
        }
        cur = ppid;
    }
    ancestors
}

fn pid_uses_mount_dev(pid: libc::pid_t, target_dev: u32, fd_buf: &mut Vec<u8>) -> bool {
    // 1. Check process current working directory & root directory vnode devices.
    let mut vpi = [0u8; SIZEOF_PROC_VNODEPATHINFO];
    // SAFETY: `vpi` matches `sizeof(struct proc_vnodepathinfo)`.
    let vn = unsafe {
        proc_pidinfo(
            pid,
            PROC_PIDVNODEPATHINFO,
            0,
            vpi.as_mut_ptr().cast(),
            vpi.len() as libc::c_int,
        )
    };
    if vn >= SIZEOF_PROC_VNODEPATHINFO as libc::c_int {
        let cdir_dev = u32::from_ne_bytes(
            vpi[OFF_VPI_CDIR_DEV..OFF_VPI_CDIR_DEV + 4]
                .try_into()
                .unwrap(),
        );
        let rdir_dev = u32::from_ne_bytes(
            vpi[OFF_VPI_RDIR_DEV..OFF_VPI_RDIR_DEV + 4]
                .try_into()
                .unwrap(),
        );
        if cdir_dev == target_dev || rdir_dev == target_dev {
            return true;
        }
    }

    // 2. Check open vnode file descriptors.
    // SAFETY: Passing null buffer queries required byte size.
    let req = unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if req <= 0 {
        return false;
    }
    let cap = (req as usize).saturating_add(64);
    if fd_buf.len() < cap {
        fd_buf.resize(cap, 0);
    }
    // SAFETY: `fd_buf` has at least `cap` writable bytes.
    let got = unsafe {
        proc_pidinfo(
            pid,
            PROC_PIDLISTFDS,
            0,
            fd_buf.as_mut_ptr().cast(),
            fd_buf.len() as libc::c_int,
        )
    };
    if got <= 0 {
        return false;
    }
    let fd_count = (got as usize) / 8;
    let mut fdvpi = [0u8; SIZEOF_VNODE_FDINFOWITHPATH];
    for i in 0..fd_count {
        let base = i * 8;
        let fd = i32::from_ne_bytes(fd_buf[base..base + 4].try_into().unwrap());
        let fdtype = u32::from_ne_bytes(fd_buf[base + 4..base + 8].try_into().unwrap());
        if fdtype != PROX_FDTYPE_VNODE {
            continue;
        }
        // SAFETY: `fdvpi` matches `sizeof(struct vnode_fdinfowithpath)`.
        let fn_len = unsafe {
            proc_pidfdinfo(
                pid,
                fd,
                PROC_PIDFDVNODEPATHINFO,
                fdvpi.as_mut_ptr().cast(),
                fdvpi.len() as libc::c_int,
            )
        };
        if fn_len >= SIZEOF_VNODE_FDINFOWITHPATH as libc::c_int {
            let dev =
                u32::from_ne_bytes(fdvpi[OFF_FDVPI_DEV..OFF_FDVPI_DEV + 4].try_into().unwrap());
            if dev == target_dev {
                return true;
            }
        }
    }
    false
}

fn list_non_ancestor_open_pids(mount_point: &Path) -> Vec<libc::pid_t> {
    let Ok(meta) = fs::metadata(mount_point) else {
        return Vec::new();
    };
    let target_dev = meta.dev() as u32;
    if target_dev == 0 {
        return Vec::new();
    }

    // SAFETY: Querying process count with null buffer is documented libproc usage.
    let est = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
    if est <= 0 {
        return Vec::new();
    }
    let mut pids_raw = vec![0 as libc::pid_t; (est as usize) + 128];
    // SAFETY: Buffer size matches `pids_raw` allocation in bytes.
    let count = unsafe {
        proc_listallpids(
            pids_raw.as_mut_ptr().cast(),
            (pids_raw.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    if count <= 0 {
        return Vec::new();
    }
    pids_raw.truncate(count as usize);

    let ancestors = ancestor_pids();
    // SAFETY: `geteuid` is always safe.
    let my_euid = unsafe { libc::geteuid() };
    let mut fd_buf = vec![0u8; 4096];
    let mut matched = Vec::new();

    for pid in pids_raw {
        if pid <= 1 || ancestors.contains(&pid) {
            continue;
        }
        if my_euid != 0 {
            let Some((_, uid)) = read_pid_bsd_info(pid) else {
                continue;
            };
            if uid != my_euid {
                continue;
            }
        }
        if pid_uses_mount_dev(pid, target_dev, &mut fd_buf) {
            matched.push(pid);
        }
    }

    matched.sort_unstable();
    matched.dedup();
    matched
}

fn list_non_ancestor_lsof_pids(mount_point: &Path) -> Vec<libc::pid_t> {
    let Ok(output) = Command::new("/usr/sbin/lsof")
        .args(["-t", "+f", "--"])
        .arg(mount_point)
        .output()
    else {
        return Vec::new();
    };
    let ancestors = ancestor_pids();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut pids: Vec<libc::pid_t> = stdout
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .filter(|&pid| pid > 1 && !ancestors.contains(&pid))
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

fn terminate_open_processes(mount_point: &Path) {
    let mut pids = list_non_ancestor_open_pids(mount_point);
    // Also query `lsof` on the rare busy-detach path so processes holding executing binaries or
    // mmap regions without open FDs still receive SIGTERM before a forced detach.
    pids.extend(list_non_ancestor_lsof_pids(mount_point));
    pids.sort_unstable();
    pids.dedup();
    for &pid in &pids {
        signal(pid, libc::SIGTERM);
    }
    for _ in 0..6 {
        pids.retain(|&pid| signal(pid, 0));
        if pids.is_empty() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    for pid in pids {
        if signal(pid, 0) {
            signal(pid, libc::SIGKILL);
        }
    }
}

fn signal(pid: libc::pid_t, sig: libc::c_int) -> bool {
    // SAFETY: Only individual, positive PIDs from lsof reach this function.
    unsafe { libc::kill(pid, sig) == 0 }
}

struct CompactDirectory(PathBuf);

impl CompactDirectory {
    fn new(parent: &Path) -> Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        loop {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".bayou-compact-{}-{id}", std::process::id()));
            // Keep diskutil's as-yet-uncreated output private and on the destination filesystem.
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl Drop for CompactDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Parallel native directory tree copier preserving permissions, symlinks, and exact nanosecond
/// timestamps while skipping `.git`, `.metadata_never_index`, `.bayou-base-index`, and excluded paths.
fn copy_tree_filtered(
    src_root: &Path,
    dst_root: &Path,
    _rel_prefix: &Path,
    excludes: &[PathBuf],
) -> Result<()> {
    struct CopyJob {
        src_dir: PathBuf,
        dst_dir: PathBuf,
        rel_dir: PathBuf,
    }
    struct DirFixup {
        dst_dir: PathBuf,
        mode: u32,
        atime: libc::timespec,
        mtime: libc::timespec,
    }
    struct CopyState {
        queue: VecDeque<CopyJob>,
        active_workers: usize,
        failed: bool,
    }

    let state = Mutex::new(CopyState {
        queue: VecDeque::from([CopyJob {
            src_dir: src_root.to_path_buf(),
            dst_dir: dst_root.to_path_buf(),
            rel_dir: PathBuf::new(),
        }]),
        active_workers: 0,
        failed: false,
    });
    let cvar = std::sync::Condvar::new();
    let dir_fixups: Mutex<Vec<DirFixup>> = Mutex::new(Vec::new());
    let first_err: Mutex<Option<BayouError>> = Mutex::new(None);

    let worker_count = thread::available_parallelism()
        .map(|n| n.get().clamp(1, 16))
        .unwrap_or(4);

    thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                let mut copy_buf = vec![0u8; 64 * 1024];
                let mut local_fixups = Vec::new();

                loop {
                    let job = {
                        let mut st = state.lock().unwrap();
                        loop {
                            if st.failed {
                                break None;
                            }
                            if let Some(j) = st.queue.pop_front() {
                                st.active_workers += 1;
                                break Some(j);
                            }
                            if st.active_workers == 0 {
                                break None;
                            }
                            st = cvar.wait(st).unwrap();
                        }
                    };
                    let Some(job) = job else {
                        break;
                    };

                    let res = (|| -> io::Result<Vec<CopyJob>> {
                        let mut sub_jobs = Vec::new();
                        for entry in fs::read_dir(&job.src_dir)? {
                            let entry = entry?;
                            let name = entry.file_name();
                            let rel = if job.rel_dir.as_os_str().is_empty() {
                                PathBuf::from(&name)
                            } else {
                                job.rel_dir.join(&name)
                            };

                            if rel == Path::new(".git")
                                || rel == Path::new(".metadata_never_index")
                                || rel == Path::new(".bayou-base-index")
                                || excludes.iter().any(|ex| ex == &rel)
                            {
                                continue;
                            }

                            let src_path = entry.path();
                            let dst_path = job.dst_dir.join(&name);
                            let meta = fs::symlink_metadata(&src_path)?;
                            let ft = meta.file_type();
                            let atime = libc::timespec {
                                tv_sec: meta.atime(),
                                tv_nsec: meta.atime_nsec(),
                            };
                            let mtime = libc::timespec {
                                tv_sec: meta.mtime(),
                                tv_nsec: meta.mtime_nsec(),
                            };

                            if ft.is_dir() {
                                // Create writable during copy so read-only source dirs can be populated;
                                // final permissions and mtime are applied bottom-up after all copies finish.
                                match fs::DirBuilder::new().mode(0o700).create(&dst_path) {
                                    Ok(()) => {}
                                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                                    Err(e) => return Err(e),
                                }
                                local_fixups.push(DirFixup {
                                    dst_dir: dst_path.clone(),
                                    mode: meta.mode() & 0o7777,
                                    atime,
                                    mtime,
                                });
                                sub_jobs.push(CopyJob {
                                    src_dir: src_path,
                                    dst_dir: dst_path,
                                    rel_dir: rel,
                                });
                            } else if ft.is_file() {
                                copy_regular_file_preserving(
                                    &src_path,
                                    &dst_path,
                                    meta.mode() & 0o7777,
                                    atime,
                                    mtime,
                                    &mut copy_buf,
                                )?;
                            } else if ft.is_symlink() {
                                let target = fs::read_link(&src_path)?;
                                symlink(&target, &dst_path)?;
                                set_path_times_nofollow(&dst_path, atime, mtime)?;
                            }
                        }
                        Ok(sub_jobs)
                    })();

                    match res {
                        Ok(sub_jobs) => {
                            let mut st = state.lock().unwrap();
                            for sub in sub_jobs {
                                st.queue.push_back(sub);
                            }
                            st.active_workers -= 1;
                            cvar.notify_all();
                        }
                        Err(err) => {
                            let mut ferr = first_err.lock().unwrap();
                            if ferr.is_none() {
                                *ferr = Some(err.into());
                            }
                            let mut st = state.lock().unwrap();
                            st.failed = true;
                            st.active_workers -= 1;
                            cvar.notify_all();
                            break;
                        }
                    }
                }

                if !local_fixups.is_empty() {
                    dir_fixups.lock().unwrap().extend(local_fixups);
                }
            });
        }
    });

    if let Some(err) = first_err.into_inner().unwrap() {
        return Err(err);
    }

    // Apply directory modes and timestamps deepest-first so populating child entries never fails
    // on read-only source directories and parent directory mtimes stay exact.
    let mut fixups = dir_fixups.into_inner().unwrap();
    fixups.sort_by(|a, b| {
        b.dst_dir
            .as_os_str()
            .len()
            .cmp(&a.dst_dir.as_os_str().len())
    });
    for fix in fixups {
        set_path_times_nofollow(&fix.dst_dir, fix.atime, fix.mtime)?;
        let c_path = CString::new(fix.dst_dir.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "NUL byte in path"))?;
        // SAFETY: Valid NUL-terminated directory path.
        if unsafe { libc::chmod(c_path.as_ptr(), fix.mode as libc::mode_t) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
    }

    Ok(())
}

fn copy_regular_file_preserving(
    src: &Path,
    dst: &Path,
    mode: u32,
    atime: libc::timespec,
    mtime: libc::timespec,
    buf: &mut [u8],
) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let mut src_file = fs::File::open(src)?;
    let mut dst_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dst)?;

    loop {
        let n = src_file.read(buf)?;
        if n == 0 {
            break;
        }
        dst_file.write_all(&buf[..n])?;
    }

    let raw_fd = dst_file.as_raw_fd();
    // SAFETY: `raw_fd` is an open file descriptor owned by `dst_file`.
    if unsafe { libc::fchmod(raw_fd, mode as libc::mode_t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let times = [atime, mtime];
    // SAFETY: `raw_fd` is open and `times` points to two initialized `timespec` structs.
    if unsafe { libc::futimens(raw_fd, times.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_path_times_nofollow(
    path: &Path,
    atime: libc::timespec,
    mtime: libc::timespec,
) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "NUL byte in path"))?;
    let times = [atime, mtime];
    // SAFETY: Valid NUL-terminated path and two-element `timespec` array.
    if unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn parse_macos_version_checks_major() {
        assert_eq!(parse_macos_major_version("27.3\n"), Some(27));
        assert_eq!(parse_macos_major_version("26.0.1"), Some(26));
        assert_eq!(parse_macos_major_version("15.4"), Some(15));
        assert_eq!(parse_macos_major_version("invalid"), None);
    }

    #[test]
    fn parse_attached_device_prefers_whole_disk() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>system-entities</key>
  <array>
    <dict>
      <key>dev-entry</key>
      <string>/dev/disk12s1</string>
    </dict>
    <dict>
      <key>dev-entry</key>
      <string>/dev/disk12</string>
    </dict>
  </array>
</dict>
</plist>"#;
        assert_eq!(parse_attached_device(xml).unwrap(), "/dev/disk12");
    }

    #[test]
    fn parse_attached_device_falls_back_to_slice_parent() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>DeviceIdentifier</key>
  <string>disk9s2</string>
</dict>
</plist>"#;
        assert_eq!(parse_attached_device(xml).unwrap(), "/dev/disk9");
    }

    #[test]
    fn build_attach_args_orders_readonly_and_writable_shadows() {
        let spec = AttachSpec {
            base_image: PathBuf::from("/tmp/base.asif"),
            readonly_shadows: vec![
                PathBuf::from("/tmp/s1.shadow"),
                PathBuf::from("/tmp/s2.shadow"),
            ],
            writable_shadow: Some(PathBuf::from("/tmp/ws.shadow")),
            mount_point: PathBuf::from("/tmp/mnt/slot-0"),
            read_only: false,
        };
        let args: Vec<String> = build_attach_args(&spec)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "image",
                "--plist",
                "attach",
                "--nobrowse",
                "--mountOptions",
                "noatime",
                "--mountPoint",
                "/tmp/mnt/slot-0",
                "--shadow",
                "/tmp/s1.shadow",
                "--shadow",
                "/tmp/s2.shadow",
                "--shadow",
                "/tmp/ws.shadow",
                "/tmp/base.asif",
            ]
        );
    }

    #[test]
    fn seed_directory_skips_git_and_nested_excludes() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();
        fs::create_dir_all(src.path().join(".git/objects")).unwrap();
        fs::write(src.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(src.path().join("apps/web/.next")).unwrap();
        fs::write(src.path().join("apps/web/index.ts"), "export {};\n").unwrap();
        fs::write(src.path().join("apps/web/.next/cache"), "big").unwrap();
        fs::write(src.path().join(".DS_Store"), "junk").unwrap();

        let backend = AsifShadowBackend::new();
        backend
            .seed_directory(
                src.path(),
                dst.path(),
                &[".DS_Store".into(), "apps/web/.next".into()],
            )
            .unwrap();

        assert!(!dst.path().join(".git").exists());
        assert!(!dst.path().join(".DS_Store").exists());
        assert!(dst.path().join("apps/web/index.ts").exists());
        assert!(!dst.path().join("apps/web/.next").exists());
        assert!(dst.path().join(".metadata_never_index").exists());
    }

    #[test]
    fn physical_bytes_and_is_mounted_behave_on_regular_files() {
        let dir = TempDir::new().unwrap();
        let f = dir.path().join("data.bin");
        fs::write(&f, vec![1u8; 8192]).unwrap();
        let backend = AsifShadowBackend::new();
        assert!(backend.physical_bytes(&f) >= 4096);
        assert_eq!(backend.physical_bytes(&dir.path().join("missing")), 0);
        assert!(!backend.is_mounted(dir.path()));
    }

    #[test]
    fn hdiutil_info_matches_exact_backing_image_and_shadow() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>images</key>
  <array>
    <dict>
      <key>image-path</key>
      <string>/var/tmp/bayou/base-1.asif</string>
      <key>shadow-path</key>
      <string>/var/tmp/bayou/ws-a.shadow</string>
      <key>system-entities</key>
      <array>
        <dict>
          <key>dev-entry</key>
          <string>/dev/disk10</string>
        </dict>
        <dict>
          <key>dev-entry</key>
          <string>/dev/disk19s1</string>
          <key>mount-point</key>
          <string>/var/tmp/bayou/mnt/ws-a</string>
        </dict>
      </array>
    </dict>
  </array>
</dict>
</plist>"#;

        let info = find_attached_image_for_mount(xml, Path::new("/var/tmp/bayou/mnt/ws-a"))
            .unwrap()
            .expect("matched mounted image");
        assert_eq!(info.whole_disk.as_deref(), Some("/dev/disk10"));
        assert!(info.matches(&ExpectedBacking::workspace(
            PathBuf::from("/var/tmp/bayou/base-1.asif"),
            PathBuf::from("/var/tmp/bayou/ws-a.shadow"),
        )));
        assert!(!info.matches(&ExpectedBacking::workspace(
            PathBuf::from("/var/tmp/bayou/base-1.asif"),
            PathBuf::from("/var/tmp/bayou/other.shadow"),
        )));
        assert!(!info.matches(&ExpectedBacking::base_only(PathBuf::from(
            "/var/tmp/bayou/base-1.asif",
        ))));
        assert!(
            find_attached_image_for_mount(xml, Path::new("/var/tmp/bayou/mnt/other"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn mount_status_propagates_permission_error_instead_of_reporting_unmounted() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().unwrap();
        let locked = dir.path().join("locked");
        let child = locked.join("ws");
        fs::create_dir_all(&child).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        let backend = AsifShadowBackend::new();
        let expected =
            ExpectedBacking::workspace(dir.path().join("base.asif"), dir.path().join("ws.shadow"));
        let res = backend.mount_status(&child, &expected);

        // Restore permissions before asserting so TempDir cleanup always succeeds.
        let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o700));
        assert!(
            res.is_err(),
            "inaccessible mount path must return Err, not Ok(NotMounted)"
        );
    }

    #[test]
    fn native_os_version_volume_modtime_and_backup_exclusion_work() {
        let ver = read_macos_product_version().expect("sysctl kern.osproductversion");
        assert!(
            matches!(parse_macos_major_version(&ver), Some(16..)),
            "unexpected macOS version: {ver:?}"
        );

        let dir = TempDir::new().unwrap();
        let (sec, nsec) = read_volume_modtime(dir.path()).expect("getattrlist volume_modtime");
        assert!(sec > 1_700_000_000, "unexpected volume modtime sec={sec}");
        assert!(
            (0..1_000_000_000).contains(&nsec),
            "unexpected volume modtime nsec={nsec}"
        );

        let backend = AsifShadowBackend::new();
        backend.exclude_from_backups(dir.path());
        let out = Command::new("/usr/bin/tmutil")
            .arg("isexcluded")
            .arg(dir.path())
            .output()
            .expect("run tmutil isexcluded");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("[Excluded]"),
            "expected [Excluded] from tmutil, got: {text:?}"
        );
    }

    #[test]
    fn seed_directory_preserves_modes_symlinks_readonly_and_mtimes() {
        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();

        fs::write(src.path().join("exec.sh"), "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(
            src.path().join("exec.sh"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();

        fs::write(src.path().join("readonly.txt"), "immutable\n").unwrap();
        fs::set_permissions(
            src.path().join("readonly.txt"),
            std::os::unix::fs::PermissionsExt::from_mode(0o444),
        )
        .unwrap();

        let ro_dir = src.path().join("locked_dir");
        fs::create_dir(&ro_dir).unwrap();
        fs::write(ro_dir.join("inner.txt"), "nested\n").unwrap();
        fs::set_permissions(&ro_dir, std::os::unix::fs::PermissionsExt::from_mode(0o555)).unwrap();

        symlink("exec.sh", src.path().join("link_ok")).unwrap();
        symlink("nonexistent_target", src.path().join("link_dangling")).unwrap();
        fs::write(src.path().join(".bayou-base-index"), "skip-me").unwrap();

        let backend = AsifShadowBackend::new();
        let seed_res = backend.seed_directory(src.path(), dst.path(), &[]);

        // Restore writable perms before assertions so TempDir cleanup always succeeds.
        let _ = fs::set_permissions(&ro_dir, std::os::unix::fs::PermissionsExt::from_mode(0o755));
        let _ = fs::set_permissions(
            dst.path().join("locked_dir"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        );
        let _ = fs::set_permissions(
            src.path().join("readonly.txt"),
            std::os::unix::fs::PermissionsExt::from_mode(0o644),
        );
        let _ = fs::set_permissions(
            dst.path().join("readonly.txt"),
            std::os::unix::fs::PermissionsExt::from_mode(0o644),
        );

        seed_res.unwrap();
        assert!(!dst.path().join(".bayou-base-index").exists());
        assert_eq!(
            fs::metadata(dst.path().join("exec.sh")).unwrap().mode() & 0o777,
            0o755
        );
        let src_exec = fs::metadata(src.path().join("exec.sh")).unwrap();
        let dst_exec = fs::metadata(dst.path().join("exec.sh")).unwrap();
        assert_eq!(src_exec.mtime(), dst_exec.mtime());
        assert_eq!(src_exec.mtime_nsec(), dst_exec.mtime_nsec());
        assert_eq!(
            fs::read_to_string(dst.path().join("locked_dir/inner.txt")).unwrap(),
            "nested\n"
        );
        assert_eq!(
            fs::read_link(dst.path().join("link_ok")).unwrap(),
            Path::new("exec.sh")
        );
        assert_eq!(
            fs::read_link(dst.path().join("link_dangling")).unwrap(),
            Path::new("nonexistent_target")
        );
    }
}
