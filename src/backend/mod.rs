use std::fs::File;
use std::path::{Path, PathBuf};

use crate::error::{BayouError, Result};

#[cfg(target_os = "macos")]
pub mod macos_asif;

#[derive(Debug, Clone)]
pub struct AttachSpec {
    pub base_image: PathBuf,
    /// Ordered read-only shadow layers stacked on top of `base_image`.
    pub readonly_shadows: Vec<PathBuf>,
    /// Optional active writable shadow layer (top of stack).
    pub writable_shadow: Option<PathBuf>,
    pub mount_point: PathBuf,
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedVolume {
    pub device: String,
    pub mount_point: PathBuf,
}

/// A program that is using a volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenProcess {
    pub pid: u32,
    pub name: String,
}

/// Name the programs using a volume, as in `in use by node (pid 412), zsh (pid 87)`.
pub fn in_use_by(processes: &[OpenProcess]) -> String {
    const SHOWN: usize = 5;
    let mut names: Vec<String> = processes
        .iter()
        .take(SHOWN)
        .map(|process| format!("{} (pid {})", process.name, process.pid))
        .collect();
    if processes.len() > SHOWN {
        names.push(format!("{} more", processes.len() - SHOWN));
    }
    format!("in use by {}", names.join(", "))
}

/// The device of a mounted volume, held open. Its disk can't be ejected before this is dropped, so
/// `path` can't come to mean another disk.
#[derive(Debug)]
pub struct HeldDevice {
    pub path: String,
    pub file: File,
}

/// Handle representing a live workspace mount that has been unmounted from its original path and
/// remounted strictly read-only at a private `inspect_mount` without detaching the underlying
/// block device. Callers must conclude with `release_frozen_mount` or `restore_frozen_mount`.
#[derive(Debug)]
pub struct FrozenMountHandle {
    pub device: HeldDevice,
    pub original_mount: PathBuf,
    pub inspect_mount: PathBuf,
    pub backing: ExpectedBacking,
}

/// Identifies the expected backing image and topmost shadow layer for a bayou mount.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedBacking {
    pub base_image: PathBuf,
    /// Topmost attached shadow layer (writable shadow if writable, else last read-only shadow).
    pub top_shadow: Option<PathBuf>,
}

impl ExpectedBacking {
    pub fn from_attach_spec(spec: &AttachSpec) -> Self {
        let top_shadow = if !spec.read_only {
            spec.writable_shadow
                .clone()
                .or_else(|| spec.readonly_shadows.last().cloned())
        } else {
            spec.readonly_shadows.last().cloned()
        };
        Self {
            base_image: spec.base_image.clone(),
            top_shadow,
        }
    }

    pub fn workspace(base_image: PathBuf, shadow_path: PathBuf) -> Self {
        Self {
            base_image,
            top_shadow: Some(shadow_path),
        }
    }

    pub fn base_only(base_image: PathBuf) -> Self {
        Self {
            base_image,
            top_shadow: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountStatus {
    /// Nothing is mounted at `mount_point`.
    NotMounted,
    /// `mount_point` is mounted and backed by the exact expected image and shadow layer.
    MountedExpected,
    /// A different volume or backing image/shadow is currently mounted at `mount_point`.
    MountedForeign,
}

/// Platform storage backend abstraction.
/// macOS 26+ uses `AsifShadowBackend` (`diskutil image` ASIF + stacked `--shadow`);
/// Linux (`BtrfsBackend` / `OverlayFsBackend`) plugs into this same trait later.
///
/// A backend must never stop another program or take a volume away from one, whatever the user asked
/// for. Unmounting a volume that is in use fails with `BusyWorkspace`, which names what is using it.
pub trait StorageBackend: Send + Sync {
    /// Verify the current OS/tools support this backend.
    fn check_support(&self) -> Result<()>;

    /// Create a blank sparse base image (unmounted) with `logical_size` (e.g. `"100g"`).
    fn create_blank_image(
        &self,
        image_path: &Path,
        logical_size: &str,
        volume_name: &str,
    ) -> Result<()>;

    /// Populate a mounted base volume from a host directory (preserving timestamps, symlinks,
    /// permissions, skipping `.git` and any excluded paths) and disable Spotlight indexing.
    fn seed_directory(
        &self,
        src_dir: &Path,
        dst_mount: &Path,
        exclude_paths: &[String],
    ) -> Result<()>;

    /// Attach an image (plus optional stacked shadow layers) at `spec.mount_point`.
    fn attach(&self, spec: &AttachSpec) -> Result<AttachedVolume>;

    /// Move a mounted volume to `to`, an unused name in the same folder, without unmounting it.
    fn rename_mount(&self, from: &Path, to: &Path) -> Result<()>;

    /// Eject the image with this backing wherever it is mounted, or even if it is not. Succeeds if
    /// it is not attached.
    fn eject(&self, expected: &ExpectedBacking) -> Result<()>;

    /// Hold the device mounted at `mount_point`. Do this before checking `mount_status`: if that is
    /// still the device later on, it is the volume that was checked. `None` if the backend can't
    /// unmount a volume without detaching its image.
    fn hold_device(&self, _mount_point: &Path) -> Option<HeldDevice> {
        None
    }

    /// Unmount `device` but leave its image attached for `eject`. Fails if something else is mounted at
    /// `mount_point`, and returns `false` if nothing is: the volume may have been moved, and be in use.
    fn unmount(&self, _device: HeldDevice, mount_point: &Path) -> Result<bool> {
        Err(BayouError::Backend(format!(
            "cannot unmount {} without detaching it",
            mount_point.display()
        )))
    }

    /// Detach a mounted volume after verifying it is backed by `expected`.
    fn detach(&self, expected: &ExpectedBacking, mount_point: &Path) -> Result<()>;

    /// Compact `base_image` plus an ordered chain of `shadows` into a single flattened image at
    /// `dest_image`, leaving `base_image` and all `shadows` untouched for active mounts.
    fn compact(&self, base_image: &Path, shadows: &[PathBuf], dest_image: &Path) -> Result<()>;

    /// Fast copy-on-write clone of a single backing file (e.g. shadow checkpoint) without
    /// modifying or removing `src`.
    fn clone_backing_file(&self, src: &Path, dst: &Path) -> Result<()>;

    /// Return true if `mount_point` currently refers to any mounted filesystem boundary.
    fn is_mounted(&self, mount_point: &Path) -> bool;

    /// Verify whether `mount_point` is unmounted, mounted with `expected` backing, or occupied by
    /// a foreign volume.
    fn mount_status(&self, mount_point: &Path, expected: &ExpectedBacking) -> Result<MountStatus>;

    /// Read-only listing snapshot. Destructive operations must use a fresh `mount_status`
    /// check instead. Backends can share expensive registry reads across all mounts.
    fn mount_statuses(&self, mounts: &[(&Path, ExpectedBacking)]) -> Vec<Result<MountStatus>> {
        mounts
            .iter()
            .map(|(path, expected)| self.mount_status(path, expected))
            .collect()
    }

    /// Programs with a file open or their working directory on the volume at `mount_point`, including
    /// the shell Bayou was run from.
    fn open_processes(&self, mount_point: &Path) -> Vec<OpenProcess>;

    /// Physical allocated bytes on disk (`st_blocks * 512`), or 0 if the file does not exist.
    fn physical_bytes(&self, path: &Path) -> u64;

    /// Best-effort exclusion of `root` from OS backup/snapshot systems (e.g. Time Machine).
    fn exclude_from_backups(&self, root: &Path);

    /// Return the volume-level nanosecond modification timestamp `(tv_sec, tv_nsec)` if supported
    /// by the underlying filesystem (macOS APFS `ATTR_VOL_INFO | ATTR_CMN_MODTIME`).
    /// Used as a strictly monotonic write-epoch to skip redundant scans on untouched volumes.
    fn volume_modtime(&self, _mount_point: &Path) -> Option<(i64, i64)> {
        None
    }

    /// Optionally freeze a live workspace mount in place: unmount `mount_point` cleanly without
    /// detaching the underlying block device, then remount the same volume strictly read-only at
    /// `inspect_mount`. Returns `Ok(None)` if unsupported or if nothing is mounted at `mount_point`
    /// (caller falls back to detach + attach).
    /// Fails if something other than `device` is mounted at `mount_point`. A failure can leave the
    /// volume unmounted.
    fn freeze_mount_readonly(
        &self,
        _device: HeldDevice,
        _expected: &ExpectedBacking,
        _mount_point: &Path,
        _inspect_mount: &Path,
    ) -> Result<Option<FrozenMountHandle>> {
        Ok(None)
    }

    /// Unmount a frozen volume and remove its empty mount folders, but leave its image attached for
    /// `eject`.
    fn release_frozen_mount(&self, _handle: FrozenMountHandle) -> Result<()> {
        Ok(())
    }

    /// Restore a frozen mount handle back to `original_mount` read-write (used when frozen
    /// verification detects unsaved work and cancels burn). Returns `Some(new_device)` if a full
    /// re-attach was needed.
    fn restore_frozen_mount(
        &self,
        _handle: FrozenMountHandle,
        _restore_spec: &AttachSpec,
    ) -> Result<Option<String>> {
        Ok(None)
    }
}

#[cfg(target_os = "macos")]
pub fn default_backend() -> macos_asif::AsifShadowBackend {
    macos_asif::AsifShadowBackend::new()
}
