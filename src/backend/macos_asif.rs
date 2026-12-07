use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use plist::Value;

use crate::backend::{AttachSpec, AttachedVolume, ExpectedBacking, MountStatus, StorageBackend};
use crate::error::{BayouError, Result};

const DISKUTIL: &str = "/usr/sbin/diskutil";
const HDIUTIL: &str = "/usr/bin/hdiutil";
const CP: &str = "/bin/cp";

#[derive(Debug, Default, Clone)]
pub struct AsifShadowBackend;

impl AsifShadowBackend {
    pub fn new() -> Self {
        Self
    }
}

impl StorageBackend for AsifShadowBackend {
    fn check_support(&self) -> Result<()> {
        let output = run(Command::new("/usr/bin/sw_vers").arg("-productVersion"))
            .map_err(|error| BayouError::UnsupportedPlatform(error.to_string()))?;
        let version = String::from_utf8_lossy(&output.stdout);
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

        if kill_open_processes {
            terminate_open_processes(mount_point);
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
            if run(Command::new(CP)
                .args(["-c", "--"])
                .arg(base_image)
                .arg(&current))
            .is_err()
            {
                fs::copy(base_image, &current)?;
            }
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
        if run(Command::new(CP).args(["-c", "--"]).arg(src).arg(dst)).is_err() {
            fs::copy(src, dst)?;
        }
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
        let output = run(Command::new(HDIUTIL).args(["info", "-plist"]))?;
        match find_attached_image_for_mount(&output.stdout, mount_point)? {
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
        let _ = Command::new("/usr/bin/tmutil")
            .arg("addexclusion")
            .arg(root)
            .output();
    }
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
    let mut args = ["image", "--plist", "attach", "--nobrowse", "--mountPoint"]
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

fn find_attached_image_for_mount(
    plist_bytes: &[u8],
    mount_point: &Path,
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
            ent.as_dictionary()
                .and_then(|d| d.get("mount-point"))
                .and_then(Value::as_string)
                .is_some_and(|mp| normalize_path(Path::new(mp)) == target_mount)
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

fn verify_expected_mounted_disk(
    mount_point: &Path,
    expected: &ExpectedBacking,
) -> Result<OsString> {
    let output = run(Command::new(HDIUTIL).args(["info", "-plist"]))?;
    let Some(info) = find_attached_image_for_mount(&output.stdout, mount_point)? else {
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

fn ancestor_pids() -> Vec<libc::pid_t> {
    let mut ancestors = Vec::new();
    let mut cur = std::process::id() as libc::pid_t;
    for _ in 0..64 {
        if cur <= 1 || ancestors.contains(&cur) {
            break;
        }
        ancestors.push(cur);
        let Ok(out) = Command::new("/bin/ps")
            .args(["-o", "ppid=", "-p", &cur.to_string()])
            .output()
        else {
            break;
        };
        let Some(ppid) = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<libc::pid_t>()
            .ok()
        else {
            break;
        };
        if ppid == cur {
            break;
        }
        cur = ppid;
    }
    ancestors
}

fn list_non_ancestor_open_pids(mount_point: &Path) -> Vec<libc::pid_t> {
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

/// Copies `src_dir` into `dst_dir`, using fast subtree `cp -pR` unless an exclusion falls inside
/// a directory, in which case we recurse only along excluded prefixes.
fn copy_tree_filtered(
    src_dir: &Path,
    dst_dir: &Path,
    rel_prefix: &Path,
    excludes: &[PathBuf],
) -> Result<()> {
    for entry in fs::read_dir(src_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let rel = if rel_prefix.as_os_str().is_empty() {
            PathBuf::from(&name)
        } else {
            rel_prefix.join(&name)
        };

        if rel == Path::new(".git")
            || rel == Path::new(".metadata_never_index")
            || excludes.iter().any(|ex| ex == &rel)
        {
            continue;
        }

        let src_path = entry.path();
        let dst_path = dst_dir.join(&name);
        let has_nested_exclude = excludes.iter().any(|ex| ex.starts_with(&rel) && ex != &rel);

        if has_nested_exclude && entry.file_type()?.is_dir() {
            fs::create_dir_all(&dst_path)?;
            copy_tree_filtered(&src_path, &dst_path, &rel, excludes)?;
        } else {
            run(Command::new(CP)
                .args(["-pR", "--"])
                .arg(&src_path)
                .arg(&dst_path))?;
        }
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
}
