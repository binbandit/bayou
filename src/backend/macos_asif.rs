use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use plist::{Dictionary, Value};

use crate::backend::{
    AttachSpec, AttachedVolume, ExpectedBacking, FrozenMountHandle, MountStatus, OpenProcess,
    StorageBackend, in_use_by,
};
use crate::error::{BayouError, Result};
use crate::fast_git::{self, ne_i32, ne_i64, ne_u32};
use crate::paths::PrivateTempDir;

const DISKUTIL: &str = "/usr/sbin/diskutil";
const HDIUTIL: &str = "/usr/bin/hdiutil";
const MOUNT: &str = "/sbin/mount";

#[derive(Debug, Default, Clone)]
pub struct AsifShadowBackend;

impl AsifShadowBackend {
    pub fn new() -> Self {
        Self
    }

    /// Make sure nothing is at `mount_point`, removing the empty folder an ejected volume leaves.
    fn clear_mount_point(&self, mount_point: &Path) -> Result<()> {
        fs::create_dir_all(parent_dir(mount_point))?;
        match fs::symlink_metadata(mount_point) {
            Ok(_) if self.is_mounted(mount_point) => Err(BayouError::Backend(format!(
                "mount point already mounted: {}",
                mount_point.display()
            ))),
            Ok(_) => fs::remove_dir(mount_point).map_err(|error| {
                BayouError::Backend(format!(
                    "cannot use mount point {}: {error}",
                    mount_point.display()
                ))
            }),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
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
        copy_tree_filtered(src_dir, dst_mount, &normalized_excludes)?;

        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dst_mount.join(".metadata_never_index"))?;
        Ok(())
    }

    fn attach(&self, spec: &AttachSpec) -> Result<AttachedVolume> {
        self.clear_mount_point(&spec.mount_point)?;

        if !spec.read_only
            && let Some(shadow) = &spec.writable_shadow
        {
            fs::create_dir_all(parent_dir(shadow))?;
        }

        // Mounting through `diskutil` waits on DiskArbitration and doubles the time to attach.
        // Attach the device alone, then mount its volume directly.
        let output = run(Command::new(DISKUTIL).args(build_attach_args(spec)))?;
        let disk = parse_attached_disk(&output.stdout)?;
        let mount = || {
            let volume = disk.volume.as_deref().ok_or_else(|| {
                BayouError::Backend("attached image contains no APFS volume".into())
            })?;
            mount_apfs_device(volume, &spec.mount_point, spec.read_only)
        };
        mount().inspect_err(|_| {
            // Looks the disk up again, because its number may be another disk's by now.
            let _ = self.eject(&ExpectedBacking::from_attach_spec(spec));
            let _ = fs::remove_dir(&spec.mount_point);
        })?;
        Ok(AttachedVolume {
            device: disk.whole,
            mount_point: spec.mount_point.clone(),
        })
    }

    fn rename_mount(&self, from: &Path, to: &Path) -> Result<()> {
        self.clear_mount_point(to)?;
        // An ejected volume leaves an empty folder, which would rename just as well.
        if !self.is_mounted(from) {
            return Err(BayouError::Backend(format!(
                "no volume is mounted at {}",
                from.display()
            )));
        }
        // The kernel moves the whole mount when its root is renamed within one folder.
        fs::rename(from, to)?;
        Ok(())
    }

    fn eject(&self, expected: &ExpectedBacking) -> Result<()> {
        match attached_disk(expected)? {
            Some(disk) => detach_image(OsStr::new(&disk), expected),
            None => Ok(()),
        }
    }

    fn mounted_device(&self, mount_point: &Path) -> Option<String> {
        statfs_mount_device(mount_point)
    }

    fn unmount(&self, device: &str, mount_point: &Path) -> Result<bool> {
        let was_mounted = unmount_if_idle(device, mount_point)?;
        let _ = fs::remove_dir(mount_point);
        Ok(was_mounted)
    }

    fn detach(&self, expected: &ExpectedBacking, mount_point: &Path) -> Result<()> {
        // Never trust a persisted `/dev/diskN` identifier: macOS reassigns disk numbers across
        // ejects and reboots. Verify the exact backing image and shadow layer currently mounted at
        // `mount_point` via `hdiutil info -plist` before ejecting.
        if check_mount_boundary(mount_point)? {
            let target = verify_expected_mounted_disk(mount_point, expected)?;
            detach_image(&target, expected)
                .map_err(|error| in_use_error(mount_point).unwrap_or(error))?;
            // `hdiutil` can leave an image out of its list, which looks like one that is gone.
            if check_mount_boundary(mount_point)? {
                return Err(BayouError::Backend(format!(
                    "could not detach {}: it is still mounted",
                    mount_point.display()
                )));
            }
        } else {
            // It may have been moved to another path, where something can still write to it.
            self.eject(expected)?;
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

        let scratch = PrivateTempDir::new(parent, "compact")?;
        let compacted = scratch.path().join("compacted.asif");
        if shadows.is_empty() {
            fast_git::clone_or_copy_file(base_image, &compacted)?;
        } else {
            // diskutil accepts the whole stack in attach order. Flatten it once
            // instead of materializing a full intermediate image per layer.
            let mut cmd = Command::new(DISKUTIL);
            cmd.args(["image", "create", "from", "--format", "ASIF"]);
            for shadow in shadows {
                cmd.arg("--shadow").arg(shadow);
            }
            run(cmd.arg(base_image).arg(&compacted))?;
        }
        fs::rename(compacted, dest_image)?;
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

    fn open_processes(&self, mount_point: &Path) -> Vec<OpenProcess> {
        let pids = mounted_dev(mount_point).map(pids_with_open_files);
        user_programs(pids.unwrap_or_default())
    }

    fn mount_statuses(&self, mounts: &[(&Path, ExpectedBacking)]) -> Vec<Result<MountStatus>> {
        let mut statuses: Vec<_> = mounts
            .iter()
            .map(|(path, _)| {
                check_mount_boundary(path).map(|mounted| {
                    if mounted {
                        MountStatus::MountedForeign
                    } else {
                        MountStatus::NotMounted
                    }
                })
            })
            .collect();
        let mut pending: Vec<_> = statuses
            .iter()
            .enumerate()
            .filter_map(|(i, s)| matches!(s, Ok(MountStatus::MountedForeign)).then_some(i))
            .collect();
        // Query once for the whole listing, only retrying unresolved mounts when the
        // image registry lags a concurrent attach. Unmounted paths need no registry read.
        for attempt in 0..4 {
            if pending.is_empty() {
                break;
            }
            let snapshot = match read_attached_images() {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    // Preserve the original error and check the remaining paths
                    // independently in case the registry failure was transient.
                    statuses[pending[0]] = Err(error);
                    for &i in &pending[1..] {
                        let (path, expected) = &mounts[i];
                        statuses[i] = self.mount_status(path, expected);
                    }
                    break;
                }
            };
            pending.retain(|&i| {
                let (path, expected) = &mounts[i];
                let device = statfs_mount_device(path);
                if let Some(info) = find_attached_image(&snapshot, path, device.as_deref()) {
                    statuses[i] = Ok(if info.matches(expected) {
                        MountStatus::MountedExpected
                    } else {
                        MountStatus::MountedForeign
                    });
                    false
                } else {
                    true
                }
            });
            if !pending.is_empty() && attempt < 3 {
                thread::sleep(Duration::from_millis(50 * (attempt + 1) as u64));
            }
        }
        statuses
    }

    fn physical_bytes(&self, path: &Path) -> u64 {
        fs::metadata(path).map_or(0, |metadata| metadata.blocks() * 512)
    }

    fn exclude_from_backups(&self, root: &Path) {
        // Set the native Time Machine exclusion xattr directly (~0.1ms vs ~11s for `tmutil`).
        let mut plist_bytes = Vec::new();
        if Value::String("com.apple.backupd".into())
            .to_writer_binary(&mut plist_bytes)
            .is_ok()
            && let Ok(path) = c_path(root)
        {
            const XATTR_NAME: &std::ffi::CStr = c"com.apple.metadata:com_apple_backup_excludeItem";
            // SAFETY: Valid NUL-terminated path, xattr name, and initialized byte buffer.
            let rc = unsafe {
                libc::setxattr(
                    path.as_ptr(),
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
        device: &str,
        expected: &ExpectedBacking,
        mount_point: &Path,
        inspect_mount: &Path,
    ) -> Result<Option<FrozenMountHandle>> {
        // `unmount_if_idle` checks that this is still what is mounted.
        let Ok(held) = hold_device(device) else {
            return Ok(None);
        };
        if !unmount_if_idle(device, mount_point)? {
            return Ok(None);
        }

        if let Err(err) = mount_apfs_device(device, inspect_mount, true) {
            let _ = fs::remove_dir(inspect_mount);
            if mount_apfs_device(device, mount_point, false).is_err() {
                drop(held);
                let _ = self.eject(expected);
                let _ = fs::remove_dir(mount_point);
            }
            return Err(err);
        }

        Ok(Some(FrozenMountHandle {
            slice_dev: device.to_owned(),
            device: held,
            original_mount: mount_point.to_path_buf(),
            inspect_mount: inspect_mount.to_path_buf(),
            backing: expected.clone(),
        }))
    }

    fn release_frozen_mount(&self, handle: FrozenMountHandle) -> Result<()> {
        // It has been checked and nothing can write to it. If a system service is still looking at
        // it, `eject` unmounts it.
        let _ = unmount_if_idle(&handle.slice_dev, &handle.inspect_mount);
        let _ = fs::remove_dir(&handle.inspect_mount);
        let _ = fs::remove_dir(&handle.original_mount);
        Ok(())
    }

    fn restore_frozen_mount(
        &self,
        handle: FrozenMountHandle,
        restore_spec: &AttachSpec,
    ) -> Result<Option<String>> {
        let _ = unmount_if_idle(&handle.slice_dev, &handle.inspect_mount);
        let _ = fs::remove_dir(&handle.inspect_mount);
        if mount_apfs_device(&handle.slice_dev, &handle.original_mount, false).is_ok() {
            return Ok(None);
        }
        drop(handle.device);
        self.eject(&handle.backing)?;
        let restored = self.attach(restore_spec)?;
        Ok(Some(restored.device))
    }
}

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "NUL byte in path"))
}

/// Unmount a volume without forcing it, so this fails with `EBUSY` while anything uses it.
fn unmount_path(mount_point: &Path) -> io::Result<()> {
    let path = c_path(mount_point)?;
    // SAFETY: `path` is a valid NUL-terminated path.
    if unsafe { libc::unmount(path.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// How often to ask macOS to unmount a volume when it refuses without naming a program. Its disk
/// service takes a moment to hear of a new volume, and can't ask anything to let go of it until then.
const UNMOUNT_ATTEMPTS: usize = 3;

/// Unmount `device`, or say what is using it. Returns whether it was still mounted.
fn unmount_if_idle(device: &str, mount_point: &Path) -> Result<bool> {
    let mut attempt = 1;
    loop {
        if !still_mounted(device, mount_point)? {
            return Ok(false);
        }
        let Err(error) = unmount_path(mount_point) else {
            return Ok(true);
        };
        if error.raw_os_error() != Some(libc::EBUSY) {
            return Err(BayouError::Backend(format!(
                "could not unmount {}: {error}",
                mount_point.display()
            )));
        }
        if let Some(error) = in_use_error(mount_point) {
            return Err(error);
        }
        // A system service such as `fseventsd` may be looking at it. `diskutil` asks those to let go.
        // Finding the processes can take a while, so check the volume again first.
        if !still_mounted(device, mount_point)? {
            return Ok(false);
        }
        let Err(error) = run(Command::new(DISKUTIL).arg("unmount").arg(mount_point)) else {
            return Ok(true);
        };
        if attempt == UNMOUNT_ATTEMPTS || dissenter(&error).is_some() {
            return Err(in_use_according_to_macos(error));
        }
        attempt += 1;
        thread::sleep(Duration::from_millis(100));
    }
}

/// Keep the disk behind `/dev/diskNsM` from being ejected, even by force, for as long as the file is
/// open. macOS refuses to open that path while the volume is mounted, but not its raw twin.
fn hold_device(slice_dev: &str) -> io::Result<fs::File> {
    fs::File::open(slice_dev.replace("/dev/disk", "/dev/rdisk"))
}

fn mount_apfs_device(slice_dev: &str, mount_point: &Path, read_only: bool) -> Result<()> {
    // The folder outlives a volume ejected behind our back. Keep it read-only so an editor that is
    // still open cannot save files there, which would be lost and would stop `resume` mounting.
    fs::create_dir_all(parent_dir(mount_point))?;
    match fs::DirBuilder::new().mode(0o500).create(mount_point) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => return Err(error.into()),
        _ => {}
    }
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

/// Detach an image without forcing it: macOS refuses while anything uses its volume.
fn detach_image(disk: &OsStr, expected: &ExpectedBacking) -> Result<()> {
    detach_with(
        disk,
        |program, action, disk| run(Command::new(program).arg(action).arg(disk)).map(drop),
        || attached_disk(expected),
    )
}

/// `hdiutil` is quicker (~100ms vs ~400ms), but only `diskutil` asks system services to let go.
///
/// macOS reuses disk numbers, so look the image up again before every other try: `disk` may have been
/// ejected by someone else and its number given to another disk. Failing to look it up says nothing
/// about whether it is in use.
fn detach_with(
    disk: &OsStr,
    detach: impl Fn(&str, &str, &OsStr) -> Result<()>,
    look_up: impl Fn() -> Result<Option<String>>,
) -> Result<()> {
    let mut result = detach(HDIUTIL, "detach", disk);
    for _ in 1..UNMOUNT_ATTEMPTS {
        match &result {
            Err(error) if dissenter(error).is_none() => {}
            _ => break,
        }
        let mut found = look_up()?;
        if found.is_none() {
            // It can be missing from the list while other images come and go, so don't call one that
            // just refused gone too soon.
            thread::sleep(Duration::from_millis(200));
            found = look_up()?;
        }
        match found {
            Some(disk) => result = detach(DISKUTIL, "eject", OsStr::new(&disk)),
            None => return Ok(()),
        }
    }
    result.map_err(in_use_according_to_macos)
}

/// Name what is using the volume at `mount_point`, if anything of the user's is.
fn in_use_error(mount_point: &Path) -> Option<BayouError> {
    let processes = user_programs(processes_using_volume(
        mount_point,
        mounted_dev(mount_point)?,
    ));
    (!processes.is_empty()).then(|| BayouError::BusyWorkspace {
        name: mount_point.display().to_string(),
        detail: in_use_by(&processes),
    })
}

/// The process that kept `diskutil` from unmounting a volume, which can be one we can't see.
fn dissenter(error: &BayouError) -> Option<&str> {
    let BayouError::CommandFailed { stderr, .. } = error else {
        return None;
    };
    stderr.split_once("dissented by ")?.1.lines().next()
}

/// Turn a refusal to unmount or eject a volume into one that says what is using it, if macOS does.
fn in_use_according_to_macos(error: BayouError) -> BayouError {
    let detail = match (dissenter(&error), &error) {
        (Some(process), _) => format!("in use by {process}"),
        (None, BayouError::CommandFailed { stderr, .. }) => {
            format!(
                "still in use ({})",
                stderr.lines().last().unwrap_or_default()
            )
        }
        _ => return error,
    };
    BayouError::BusyWorkspace {
        name: "volume".to_owned(),
        detail,
    }
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// The device of the volume mounted at `mount_point`, or `None` if nothing is mounted there. An
/// ejected volume leaves an empty folder, whose device is the disk holding everything else.
fn mounted_dev(mount_point: &Path) -> Option<u32> {
    let dev = fs::metadata(mount_point).ok()?.dev();
    let parent = fs::metadata(parent_dir(mount_point)).ok()?.dev();
    (dev != parent && dev != 0).then_some(dev as u32)
}

/// Whether `device` is mounted at `mount_point`, or an error if another one is.
fn still_mounted(device: &str, mount_point: &Path) -> Result<bool> {
    if !check_mount_boundary(mount_point)? {
        return Ok(false);
    }
    if statfs_mount_device(mount_point).as_deref() != Some(device) {
        return Err(BayouError::Backend(format!(
            "refusing to unmount {}: another volume has been mounted there",
            mount_point.display()
        )));
    }
    Ok(true)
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
    let mut args = ["image", "--plist", "attach", "--noMount", "--nobrowse"]
        .map(OsString::from)
        .to_vec();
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

#[derive(Debug, PartialEq, Eq)]
struct AttachedDisk {
    /// The image's own disk, which is what gets detached.
    whole: String,
    /// The APFS volume inside it, which lives on a separate synthesized disk.
    volume: Option<String>,
}

fn parse_attached_disk(plist_bytes: &[u8]) -> Result<AttachedDisk> {
    let plist = Value::from_reader_xml(plist_bytes)
        .map_err(|error| BayouError::Backend(format!("invalid diskutil attach plist: {error}")))?;
    let whole = find_whole_disk(&plist, &mut None)
        .map(|disk| format!("/dev/{disk}"))
        .ok_or_else(|| {
            BayouError::Backend("diskutil attach plist contains no disk device".into())
        })?;
    let volume = plist
        .as_dictionary()
        .and_then(|dict| dict.get("system-entities"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_dictionary)
        .find(|entity| entity.get("filesystem-type").and_then(Value::as_string) == Some("apfs"))
        .and_then(|entity| entity.get("dev-entry"))
        .and_then(Value::as_string)
        .filter(|device| disk_identifier(device).is_some())
        .map(|device| format!("/dev/{}", device.strip_prefix("/dev/").unwrap_or(device)));
    Ok(AttachedDisk { whole, volume })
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

/// Resolve the links in as much of a path as still exists. An attached image's file, and the folders
/// it was in, may have been deleted.
fn normalize_path(path: &Path) -> PathBuf {
    let resolved = path.ancestors().find_map(|existing| {
        let rest = path.strip_prefix(existing).ok()?;
        Some(fs::canonicalize(existing).ok()?.join(rest))
    });
    resolved.unwrap_or_else(|| path.to_path_buf())
}

fn same_path(a: &Path, b: &Path) -> bool {
    normalize_path(a) == normalize_path(b)
}

fn statfs_mount_device(mount_point: &Path) -> Option<String> {
    let path = c_path(mount_point).ok()?;
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is a valid NUL-terminated path and `sfs` is valid writable memory.
    if unsafe { libc::statfs(path.as_ptr(), &mut sfs) } != 0 {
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
    Ok(find_attached_image(
        &parse_attached_images(plist_bytes)?,
        mount_point,
        None,
    ))
}

fn find_attached_image(
    plist: &Value,
    mount_point: &Path,
    mounted_dev: Option<&str>,
) -> Option<AttachedImageInfo> {
    let target_mount = normalize_path(mount_point);
    attached_images(plist)
        .find(|(entry, _)| {
            let entities = entry.get("system-entities").and_then(Value::as_array);
            entities.into_iter().flatten().any(|entity| {
                let field = |name| entity.as_dictionary()?.get(name)?.as_string();
                // The kernel knows which device is mounted. The registry's path can be out of date.
                match mounted_dev {
                    Some(dev) => field("dev-entry") == Some(dev),
                    None => field("mount-point")
                        .is_some_and(|mp| normalize_path(Path::new(mp)) == target_mount),
                }
            })
        })
        .map(|(_, info)| info)
}

fn attached_images(plist: &Value) -> impl Iterator<Item = (&Dictionary, AttachedImageInfo)> {
    plist
        .as_dictionary()
        .and_then(|d| d.get("images"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let dict = entry.as_dictionary()?;
            let path = |name| Some(PathBuf::from(dict.get(name)?.as_string()?));
            let mut slice_disk = None;
            let whole_disk = find_whole_disk(entry, &mut slice_disk)
                .or(slice_disk)
                .map(|d| format!("/dev/{d}"));
            let info = AttachedImageInfo {
                image_path: path("image-path")?,
                shadow_path: path("shadow-path"),
                whole_disk,
            };
            Some((dict, info))
        })
}

/// The disk an image is attached as right now, whether or not its volume is mounted.
fn attached_disk(expected: &ExpectedBacking) -> Result<Option<String>> {
    // While another image is being attached or detached, `hdiutil` can leave this one out of a list.
    for _ in 0..3 {
        let snapshot = read_attached_images()?;
        let info = attached_images(&snapshot).find(|(_, info)| info.matches(expected));
        if let Some((_, info)) = info {
            return info.whole_disk.map(Some).ok_or_else(|| {
                BayouError::Backend(format!(
                    "attached image {} has no disk device",
                    expected.base_image.display()
                ))
            });
        }
    }
    Ok(None)
}

fn read_attached_images() -> Result<Value> {
    let output = run(Command::new(HDIUTIL).args(["info", "-plist"]))?;
    parse_attached_images(&output.stdout)
}

fn parse_attached_images(bytes: &[u8]) -> Result<Value> {
    Value::from_reader_xml(bytes)
        .map_err(|e| BayouError::Backend(format!("invalid hdiutil info plist: {e}")))
}

/// Query `hdiutil info -plist` to identify the disk image mounted at `mount_point`, matching by
/// either `mount-point` or the kernel's `statfs` device node and briefly retrying on transient
/// IOKit/DiskArbitration registry lag during concurrent attach/detach activity.
fn lookup_attached_image_for_mount(mount_point: &Path) -> Result<Option<AttachedImageInfo>> {
    let mounted_dev = statfs_mount_device(mount_point);
    for attempt in 0..4 {
        let snapshot = read_attached_images()?;
        if let Some(info) = find_attached_image(&snapshot, mount_point, mounted_dev.as_deref()) {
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

    unsafe extern "C" {
        fn getattrlist(
            path: *const libc::c_char,
            alist: *mut fast_git::AttrList,
            attribute_buffer: *mut libc::c_void,
            buffer_size: libc::size_t,
            options: libc::c_uint,
        ) -> libc::c_int;
    }

    let path = c_path(mount_point).ok()?;
    let mut al = fast_git::AttrList {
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
    // SAFETY: `path`, `al`, and `buf` are valid for the duration of the syscall.
    let rc = unsafe {
        getattrlist(
            path.as_ptr(),
            &mut al,
            buf.as_mut_ptr().cast(),
            buf.len(),
            FSOPT_NOFOLLOW,
        )
    };
    (rc == 0 && ne_u32(&buf, 0) >= 20).then(|| (ne_i64(&buf, 4), ne_i64(&buf, 12)))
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
const OFF_BSD_UID: usize = 20;
const SIZEOF_PROC_VNODEPATHINFO: usize = 2352;
const OFF_VPI_CDIR_DEV: usize = 0;
const OFF_VPI_RDIR_DEV: usize = 1176;
const SIZEOF_VNODE_FDINFOWITHPATH: usize = 1200;
const OFF_FDVPI_DEV: usize = 24;

fn read_pid_uid(pid: libc::pid_t) -> Option<u32> {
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
    (n >= SIZEOF_PROC_BSDINFO as libc::c_int).then(|| ne_u32(&buf, OFF_BSD_UID))
}

/// Leave out parts of macOS, such as Finder or Spotlight. Those let go of a volume when `diskutil`
/// asks, and if one doesn't, `diskutil` names it.
fn user_programs(pids: Vec<libc::pid_t>) -> Vec<OpenProcess> {
    let is_system_service = |pid: &libc::pid_t| {
        pid_path(*pid).is_some_and(|path| {
            path.starts_with("/System/Library") || path.starts_with("/usr/libexec")
        })
    };
    pids.into_iter()
        .filter(|pid| !is_system_service(pid))
        .map(open_process)
        .collect()
}

fn pid_path(pid: libc::pid_t) -> Option<PathBuf> {
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buf` is writable for the length passed.
    let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    let len = usize::try_from(len).ok().filter(|len| *len > 0)?;
    Some(PathBuf::from(OsStr::from_bytes(&buf[..len])))
}

fn open_process(pid: libc::pid_t) -> OpenProcess {
    let mut buf = [0u8; 64];
    // SAFETY: `buf` is writable for the length passed.
    let len = unsafe { libc::proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    let name = String::from_utf8_lossy(&buf[..usize::try_from(len).unwrap_or(0)]).into_owned();
    OpenProcess {
        pid: pid.unsigned_abs(),
        name: if name.is_empty() {
            "another program".to_owned()
        } else {
            name
        },
    }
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
    if vn >= SIZEOF_PROC_VNODEPATHINFO as libc::c_int
        && (ne_u32(&vpi, OFF_VPI_CDIR_DEV) == target_dev
            || ne_u32(&vpi, OFF_VPI_RDIR_DEV) == target_dev)
    {
        return true;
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
    let mut fdvpi = [0u8; SIZEOF_VNODE_FDINFOWITHPATH];
    for base in (0..(got as usize) / 8 * 8).step_by(8) {
        if ne_u32(fd_buf, base + 4) != PROX_FDTYPE_VNODE {
            continue;
        }
        // SAFETY: `fdvpi` matches `sizeof(struct vnode_fdinfowithpath)`.
        let fn_len = unsafe {
            proc_pidfdinfo(
                pid,
                ne_i32(fd_buf, base),
                PROC_PIDFDVNODEPATHINFO,
                fdvpi.as_mut_ptr().cast(),
                fdvpi.len() as libc::c_int,
            )
        };
        if fn_len >= SIZEOF_VNODE_FDINFOWITHPATH as libc::c_int
            && ne_u32(&fdvpi, OFF_FDVPI_DEV) == target_dev
        {
            return true;
        }
    }
    false
}

fn pids_with_open_files(target_dev: u32) -> Vec<libc::pid_t> {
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

    // SAFETY: `geteuid` is always safe.
    let my_euid = unsafe { libc::geteuid() };
    let mut fd_buf = vec![0u8; 4096];
    let mut matched = Vec::new();

    for pid in pids_raw {
        if pid <= 1 || (my_euid != 0 && read_pid_uid(pid) != Some(my_euid)) {
            continue;
        }
        if pid_uses_mount_dev(pid, target_dev, &mut fd_buf) {
            matched.push(pid);
        }
    }

    matched.sort_unstable();
    matched.dedup();
    matched
}

fn pids_from_lsof(mount_point: &Path) -> Vec<libc::pid_t> {
    let Ok(output) = Command::new("/usr/sbin/lsof")
        .args(["-t", "+f", "--"])
        .arg(mount_point)
        .output()
    else {
        return Vec::new();
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut pids: Vec<libc::pid_t> = stdout
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .filter(|&pid| pid > 1)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// The processes using the volume `dev`, or none once it is no longer mounted at `mount_point`. The
/// folder left there is on the main disk, which nearly every process uses.
fn processes_using_volume(mount_point: &Path, dev: u32) -> Vec<libc::pid_t> {
    let mut pids = pids_with_open_files(dev);
    // `lsof` also finds programs that only run from the volume or map a file on it.
    pids.extend(pids_from_lsof(mount_point));
    pids.sort_unstable();
    pids.dedup();
    // Look last, because the volume can go away while its processes are being listed.
    if mounted_dev(mount_point) != Some(dev) {
        pids.clear();
    }
    pids
}

fn timespecs(meta: &fs::Metadata) -> [libc::timespec; 2] {
    [
        libc::timespec {
            tv_sec: meta.atime(),
            tv_nsec: meta.atime_nsec(),
        },
        libc::timespec {
            tv_sec: meta.mtime(),
            tv_nsec: meta.mtime_nsec(),
        },
    ]
}

/// Parallel native directory tree copier preserving permissions, symlinks, and exact nanosecond
/// timestamps while skipping `.git`, `.metadata_never_index`, `.bayou-base-index`, and excluded paths.
fn copy_tree_filtered(src_root: &Path, dst_root: &Path, excludes: &[PathBuf]) -> Result<()> {
    struct CopyJob {
        src_dir: PathBuf,
        dst_dir: PathBuf,
        rel_dir: PathBuf,
    }
    struct DirFixup {
        dst_dir: PathBuf,
        mode: u32,
        times: [libc::timespec; 2],
    }

    let dir_fixups: Mutex<Vec<DirFixup>> = Mutex::new(Vec::new());
    fast_git::parallel_bfs(
        fast_git::worker_count(16),
        CopyJob {
            src_dir: src_root.to_path_buf(),
            dst_dir: dst_root.to_path_buf(),
            rel_dir: PathBuf::new(),
        },
        || (vec![0u8; 64 * 1024], Vec::<DirFixup>::new()),
        |job, (copy_buf, local_fixups)| -> Result<Vec<CopyJob>> {
            let mut sub_jobs = Vec::new();
            for entry in fs::read_dir(&job.src_dir)? {
                let entry = entry?;
                let name = entry.file_name();
                let rel = if job.rel_dir.as_os_str().is_empty() {
                    PathBuf::from(&name)
                } else {
                    job.rel_dir.join(&name)
                };
                if matches!(
                    rel.to_str(),
                    Some(".git" | ".metadata_never_index" | ".bayou-base-index")
                ) || excludes.iter().any(|ex| ex == &rel)
                {
                    continue;
                }

                let src_path = entry.path();
                let dst_path = job.dst_dir.join(&name);
                let meta = fs::symlink_metadata(&src_path)?;
                let ft = meta.file_type();
                let times = timespecs(&meta);
                if ft.is_dir() {
                    // Create writable during copy so read-only source dirs can be populated;
                    // final permissions and mtime are applied bottom-up after all copies finish.
                    match fs::DirBuilder::new().mode(0o700).create(&dst_path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(e.into()),
                    }
                    local_fixups.push(DirFixup {
                        dst_dir: dst_path.clone(),
                        mode: meta.mode() & 0o7777,
                        times,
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
                        times,
                        copy_buf,
                    )?;
                } else if ft.is_symlink() {
                    symlink(fs::read_link(&src_path)?, &dst_path)?;
                    set_path_times_nofollow(&dst_path, times)?;
                }
            }
            Ok(sub_jobs)
        },
        |(_, local_fixups)| {
            if !local_fixups.is_empty() {
                dir_fixups.lock().unwrap().extend(local_fixups);
            }
        },
    )?;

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
        set_path_times_nofollow(&fix.dst_dir, fix.times)?;
        let path = c_path(&fix.dst_dir)?;
        // SAFETY: Valid NUL-terminated directory path.
        if unsafe { libc::chmod(path.as_ptr(), fix.mode as libc::mode_t) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    Ok(())
}

fn copy_regular_file_preserving(
    src: &Path,
    dst: &Path,
    mode: u32,
    times: [libc::timespec; 2],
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
    // SAFETY: `raw_fd` is an open file descriptor and `times` points to two initialized `timespec`s.
    if unsafe { libc::fchmod(raw_fd, mode as libc::mode_t) } != 0
        || unsafe { libc::futimens(raw_fd, times.as_ptr()) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_path_times_nofollow(path: &Path, times: [libc::timespec; 2]) -> io::Result<()> {
    let path = c_path(path)?;
    // SAFETY: Valid NUL-terminated path and two-element `timespec` array.
    if unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            path.as_ptr(),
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
    use std::cell::RefCell;
    use tempfile::TempDir;

    #[test]
    fn parse_macos_version_checks_major() {
        assert_eq!(parse_macos_major_version("27.3\n"), Some(27));
        assert_eq!(parse_macos_major_version("26.0.1"), Some(26));
        assert_eq!(parse_macos_major_version("15.4"), Some(15));
        assert_eq!(parse_macos_major_version("invalid"), None);
    }

    #[test]
    fn parse_attached_disk_separates_the_image_from_its_volume() {
        // Entity order and keys as printed by `diskutil image --plist attach --noMount`.
        let entity = |device: &str, extra: &str| {
            format!("<dict><key>dev-entry</key><string>{device}</string>{extra}</dict>")
        };
        let plist = |entities: &str| {
            format!(
                "<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>\
                 <key>system-entities</key><array>{entities}</array></dict></plist>"
            )
        };
        let image = entity("disk27", "") + &entity("disk27s1", "") + &entity("disk28", "");
        let volume = entity(
            "disk28s1",
            "<key>filesystem-type</key><string>apfs</string>",
        );
        assert_eq!(
            parse_attached_disk(plist(&(image.clone() + &volume)).as_bytes()).unwrap(),
            AttachedDisk {
                whole: "/dev/disk27".into(),
                volume: Some("/dev/disk28s1".into()),
            }
        );
        assert_eq!(
            parse_attached_disk(plist(&image).as_bytes())
                .unwrap()
                .volume,
            None
        );
        assert!(parse_attached_disk(plist("").as_bytes()).is_err());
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
                "--noMount",
                "--nobrowse",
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
    fn another_volume_is_not_mistaken_for_the_one_that_was_checked() {
        let dir = TempDir::new().unwrap();
        let preboot = Path::new("/System/Volumes/Preboot");
        let device = statfs_mount_device(preboot).unwrap();
        assert!(still_mounted(&device, preboot).unwrap());
        assert!(still_mounted("/dev/disk9999s1", preboot).is_err());
        assert!(!still_mounted(&device, dir.path()).unwrap());
    }

    #[test]
    #[expect(clippy::disallowed_methods, reason = "stops the program it started")]
    fn no_process_is_blamed_for_a_volume_that_is_gone() {
        let left_behind = TempDir::new().unwrap();
        let main_disk = fs::metadata(left_behind.path()).unwrap().dev() as u32;
        let mut unrelated = Command::new("/bin/sleep")
            .arg("60")
            .current_dir(left_behind.path())
            .spawn()
            .unwrap();
        let on_main_disk = pids_with_open_files(main_disk);
        let blamed = processes_using_volume(left_behind.path(), main_disk);
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();

        assert!(on_main_disk.contains(&(unrelated.id() as libc::pid_t)));
        assert!(blamed.is_empty(), "{blamed:?}");
    }

    #[test]
    fn a_failed_eject_never_reaches_a_disk_that_took_over_the_number() {
        let disk4 = OsStr::new("/dev/disk4");
        let calls = RefCell::new(Vec::new());
        let refuse = |_: &str, action: &str, disk: &OsStr| {
            calls
                .borrow_mut()
                .push(format!("{action} {}", disk.display()));
            Err(refusal(
                "hdiutil: couldn't unmount \"disk4\" - Resource busy",
            ))
        };

        // The image was ejected by someone else, so /dev/disk4 can be anything by now.
        detach_with(disk4, refuse, || Ok(None)).unwrap();
        assert_eq!(calls.take(), ["detach /dev/disk4"]);

        // It is attached under another number.
        detach_with(disk4, refuse, || Ok(Some("/dev/disk7".into()))).unwrap_err();
        assert_eq!(
            calls.take(),
            ["detach /dev/disk4", "eject /dev/disk7", "eject /dev/disk7"]
        );

        // Not knowing where it is means leaving everything alone.
        let unknown = detach_with(disk4, refuse, || Err(refusal("hdiutil: info failed")));
        assert_eq!(calls.take(), ["detach /dev/disk4"]);
        // That says nothing about whether anything uses it.
        assert_eq!(unknown.unwrap_err().kind(), "command_failed");
    }

    #[test]
    fn a_volume_keeps_its_disk_number_while_it_is_checked() {
        let tmp = tempfile::TempDir::new().unwrap();
        let backend = AsifShadowBackend;
        let base_image = tmp.path().join("base.asif");
        backend
            .create_blank_image(&base_image, "1g", "bayou-held")
            .unwrap();
        let spec = AttachSpec {
            base_image,
            readonly_shadows: Vec::new(),
            writable_shadow: None,
            mount_point: tmp.path().join("mount"),
            read_only: false,
        };
        let backing = ExpectedBacking::from_attach_spec(&spec);
        backend.attach(&spec).unwrap();
        let device = backend.mounted_device(&spec.mount_point).unwrap();
        let inspect = tmp.path().join("inspect");
        let freeze = || {
            backend
                .freeze_mount_readonly(&device, &backing, &spec.mount_point, &inspect)
                .unwrap()
        };

        // Nothing is reading it, but its number must not go to another disk now.
        let frozen = freeze().unwrap();
        backend.eject(&backing).unwrap_err();
        assert!(attached_disk(&backing).unwrap().is_some());

        assert_eq!(backend.restore_frozen_mount(frozen, &spec).unwrap(), None);
        assert_eq!(
            backend.mounted_device(&spec.mount_point).as_ref(),
            Some(&device)
        );
        fs::write(spec.mount_point.join("file"), "writable again").unwrap();

        // One that was moved away is neither frozen nor taken for unmounted.
        let moved = tmp.path().join("moved");
        fs::rename(&spec.mount_point, &moved).unwrap();
        assert!(freeze().is_none());
        assert!(!backend.unmount(&device, &spec.mount_point).unwrap());
        fs::rename(&moved, &spec.mount_point).unwrap();

        backend.release_frozen_mount(freeze().unwrap()).unwrap();
        backend.eject(&backing).unwrap();
        assert_eq!(attached_disk(&backing).unwrap(), None);
    }

    #[test]
    fn detaching_follows_a_volume_that_was_moved_away() {
        let tmp = tempfile::TempDir::new().unwrap();
        let backend = AsifShadowBackend;
        let base_image = tmp.path().join("base.asif");
        backend
            .create_blank_image(&base_image, "1g", "bayou-moved")
            .unwrap();
        let spec = AttachSpec {
            base_image,
            readonly_shadows: Vec::new(),
            writable_shadow: None,
            mount_point: tmp.path().join("mount"),
            read_only: false,
        };
        let backing = ExpectedBacking::from_attach_spec(&spec);
        backend.attach(&spec).unwrap();
        let moved = tmp.path().join("moved");
        fs::rename(&spec.mount_point, &moved).unwrap();

        backend.detach(&backing, &spec.mount_point).unwrap();
        assert!(!backend.is_mounted(&moved));
        assert_eq!(attached_disk(&backing).unwrap(), None);
    }

    #[test]
    fn an_image_is_recognised_after_its_folder_was_deleted() {
        let tmp = tempfile::TempDir::new().unwrap();
        let real = fs::canonicalize(tmp.path()).unwrap().join("real");
        fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        symlink(&real, &link).unwrap();
        for gone in ["base.asif", "bases/repo/base.asif"] {
            assert!(same_path(&link.join(gone), &real.join(gone)), "{gone}");
            assert!(!same_path(&link.join(gone), &real.join("other/base.asif")));
        }
    }

    fn refusal(stderr: &str) -> BayouError {
        BayouError::CommandFailed {
            cmd: "diskutil unmount".into(),
            code: Some(1),
            stderr: stderr.into(),
        }
    }

    #[test]
    fn a_refused_unmount_names_the_program_in_the_way() {
        // What macOS 27.4 says for `diskutil eject`, for `diskutil unmount`, and for `diskutil unmount`
        // on a volume that was mounted a moment ago.
        for (stderr, expected) in [
            (
                "Unmount of disk4 failed: at least one volume could not be unmounted\n\
                 Unmount was dissented by PID 87 (/bin/zsh)\nDissenter parent PPID 1 (/sbin/launchd)",
                "in use by PID 87 (/bin/zsh)",
            ),
            (
                "Volume bayou-app on disk4s1 failed to unmount: dissented by PID 87 (/bin/zsh)\n\
                 Dissenter parent PPID 1 (/sbin/launchd)",
                "in use by PID 87 (/bin/zsh)",
            ),
            (
                "Unmount failed for /tmp/a",
                "still in use (Unmount failed for /tmp/a)",
            ),
        ] {
            let error = in_use_according_to_macos(refusal(stderr));
            let BayouError::BusyWorkspace { detail, .. } = error else {
                panic!("not reported as busy: {error}");
            };
            assert_eq!(detail, expected);
        }
        let other = in_use_according_to_macos(BayouError::Backend("no such disk".into()));
        assert!(matches!(other, BayouError::Backend(_)));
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
        use std::os::unix::fs::PermissionsExt;
        let set_mode =
            |p: &Path, mode: u32| fs::set_permissions(p, fs::Permissions::from_mode(mode));

        let src = TempDir::new().unwrap();
        let dst = TempDir::new().unwrap();

        fs::write(src.path().join("exec.sh"), "#!/bin/sh\necho hi\n").unwrap();
        set_mode(&src.path().join("exec.sh"), 0o755).unwrap();
        fs::write(src.path().join("readonly.txt"), "immutable\n").unwrap();
        set_mode(&src.path().join("readonly.txt"), 0o444).unwrap();

        let ro_dir = src.path().join("locked_dir");
        fs::create_dir(&ro_dir).unwrap();
        fs::write(ro_dir.join("inner.txt"), "nested\n").unwrap();
        set_mode(&ro_dir, 0o555).unwrap();

        symlink("exec.sh", src.path().join("link_ok")).unwrap();
        symlink("nonexistent_target", src.path().join("link_dangling")).unwrap();
        fs::write(src.path().join(".bayou-base-index"), "skip-me").unwrap();

        let seed_res = AsifShadowBackend::new().seed_directory(src.path(), dst.path(), &[]);

        // Restore writable perms before assertions so TempDir cleanup always succeeds.
        let _ = set_mode(&ro_dir, 0o755);
        let _ = set_mode(&dst.path().join("locked_dir"), 0o755);
        let _ = set_mode(&src.path().join("readonly.txt"), 0o644);
        let _ = set_mode(&dst.path().join("readonly.txt"), 0o644);

        seed_res.unwrap();
        assert!(!dst.path().join(".bayou-base-index").exists());
        let src_exec = fs::metadata(src.path().join("exec.sh")).unwrap();
        let dst_exec = fs::metadata(dst.path().join("exec.sh")).unwrap();
        assert_eq!(dst_exec.mode() & 0o777, 0o755);
        assert_eq!(
            (src_exec.mtime(), src_exec.mtime_nsec()),
            (dst_exec.mtime(), dst_exec.mtime_nsec())
        );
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
