use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use crate::error::{BayouError, Result};
use crate::model::WorkspaceGitStatus;

/// Internal tool/bookkeeping ref prefixes that never represent unpushed user branches, tags,
/// or notes (e.g. Kite's `refs/kite/pre_land`, `refs/kite/keepalive/*`, `refs/kite/land_state`).
pub const IGNORED_REF_PREFIXES: &[&str] = &[
    "refs/remotes/",
    "refs/kite/",
    "refs/original/",
    "refs/bisect/",
    "refs/prefetch/",
    "refs/bayou/",
];

pub const IGNORED_EXACT_REFS: &[&str] = &["refs/stash"];

const ROOT_EXCLUDED_NAMES: &[&[u8]] = &[
    b".metadata_never_index",
    b".bayou-base-index",
    b".fseventsd",
    b".Spotlight-V100",
    b".Trashes",
    b".TemporaryItems",
];

#[derive(Debug, Clone)]
pub struct IndexEntry<'a> {
    pub path: Cow<'a, [u8]>,
    pub stat_offset: usize,
    pub ctime_s: u32,
    pub ctime_ns: u32,
    pub mtime_s: u32,
    pub mtime_ns: u32,
    pub dev: u32,
    pub ino: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u32,
    pub oid: [u8; 32],
    pub stage: u8,
    pub assume_unchanged: bool,
    pub skip_worktree: bool,
    pub intent_to_add: bool,
}

#[derive(Debug)]
pub struct ParsedIndex<'a> {
    pub version: u32,
    pub hash_len: usize,
    pub entries: Vec<IndexEntry<'a>>,
    /// Root cache-tree `(entry_count, tree_oid_hex)` from the `TREE` extension, if valid.
    pub root_tree: Option<(usize, String)>,
}

/// Pure-Rust implementation of `git check-ref-format --branch <name>` (validating `refs/heads/<name>`).
pub fn is_valid_branch_name_fast(name: &str) -> bool {
    if name.is_empty()
        || name == "@"
        || name == "HEAD"
        || name.starts_with('-')
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.contains("..")
        || name.contains("//")
        || name.contains("@{")
    {
        return false;
    }
    for byte in name.bytes() {
        if byte < 0x20
            || byte == 0x7f
            || matches!(byte, b' ' | b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
        {
            return false;
        }
    }
    for component in name.split('/') {
        if component.is_empty()
            || component.starts_with('.')
            || component.ends_with(".lock")
            || component == "."
            || component == ".."
        {
            return false;
        }
    }
    true
}

/// Parse Git's binary index file (versions 2, 3, and 4; SHA-1 and SHA-256).
/// Returns `Ok(None)` when the index uses split-index (`link`), sparse directories (`sdir`), or
/// an unsupported version so callers fall back cleanly to standard `git` commands.
pub fn parse_git_index<'a>(bytes: &'a [u8], hash_len: usize) -> Option<ParsedIndex<'a>> {
    if hash_len != 20 && hash_len != 32 {
        return None;
    }
    if bytes.len() < 12 + hash_len || &bytes[0..4] != b"DIRC" {
        return None;
    }
    let version = read_be_u32(bytes, 4)?;
    if !(2..=4).contains(&version) {
        return None;
    }
    let entry_count = read_be_u32(bytes, 8)? as usize;
    let body_end = bytes.len().checked_sub(hash_len)?;

    let mut pos = 12usize;
    let mut entries = Vec::with_capacity(entry_count.min(1_500_000));
    let mut prev_path: Vec<u8> = Vec::new();

    for _ in 0..entry_count {
        let entry_start = pos;
        let stat_offset = pos;
        let fixed_end = pos.checked_add(40 + hash_len + 2)?;
        if fixed_end > body_end {
            return None;
        }

        let ctime_s = read_be_u32(bytes, pos)?;
        let ctime_ns = read_be_u32(bytes, pos + 4)?;
        let mtime_s = read_be_u32(bytes, pos + 8)?;
        let mtime_ns = read_be_u32(bytes, pos + 12)?;
        let dev = read_be_u32(bytes, pos + 16)?;
        let ino = read_be_u32(bytes, pos + 20)?;
        let mode = read_be_u32(bytes, pos + 24)?;
        let uid = read_be_u32(bytes, pos + 28)?;
        let gid = read_be_u32(bytes, pos + 32)?;
        let size = read_be_u32(bytes, pos + 36)?;
        let mut oid = [0u8; 32];
        oid[..hash_len].copy_from_slice(&bytes[pos + 40..pos + 40 + hash_len]);
        let flags = read_be_u16(bytes, pos + 40 + hash_len)?;
        pos = fixed_end;

        let assume_unchanged = (flags & 0x8000) != 0;
        let extended = (flags & 0x4000) != 0;
        let stage = ((flags >> 12) & 0x3) as u8;
        let mut skip_worktree = false;
        let mut intent_to_add = false;

        if extended {
            if version < 3 || pos + 2 > body_end {
                return None;
            }
            let ext_flags = read_be_u16(bytes, pos)?;
            pos += 2;
            skip_worktree = (ext_flags & 0x4000) != 0;
            intent_to_add = (ext_flags & 0x2000) != 0;
        }

        let path = if version == 4 {
            let strip = read_git_varint(bytes, &mut pos, body_end)?;
            let keep = prev_path.len().checked_sub(strip)?;
            if pos >= body_end {
                return None;
            }
            let nul_rel = bytes[pos..body_end].iter().position(|&b| b == 0)?;
            let suffix = &bytes[pos..pos + nul_rel];
            pos += nul_rel + 1;
            let mut full = Vec::with_capacity(keep + suffix.len());
            full.extend_from_slice(&prev_path[..keep]);
            full.extend_from_slice(suffix);
            prev_path.clone_from(&full);
            Cow::Owned(full)
        } else {
            if pos >= body_end {
                return None;
            }
            let nul_rel = bytes[pos..body_end].iter().position(|&b| b == 0)?;
            let name = &bytes[pos..pos + nul_rel];
            let raw_len = (pos + nul_rel + 1) - entry_start;
            let padded_len = (raw_len + 7) & !7;
            pos = entry_start + padded_len;
            if pos > body_end {
                return None;
            }
            Cow::Borrowed(name)
        };

        entries.push(IndexEntry {
            path,
            stat_offset,
            ctime_s,
            ctime_ns,
            mtime_s,
            mtime_ns,
            dev,
            ino,
            mode,
            uid,
            gid,
            size,
            oid,
            stage,
            assume_unchanged,
            skip_worktree,
            intent_to_add,
        });
    }

    // Parse index extensions before trailing checksum.
    let mut root_tree = None;
    while pos + 8 <= body_end {
        let sig = &bytes[pos..pos + 4];
        let ext_len = read_be_u32(bytes, pos + 4)? as usize;
        pos += 8;
        let ext_end = pos.checked_add(ext_len)?;
        if ext_end > body_end {
            return None;
        }
        let ext_data = &bytes[pos..ext_end];
        pos = ext_end;

        // Fall back to real git for split-index or sparse-directory indexes.
        if sig == b"link" || sig == b"sdir" {
            return None;
        }
        if sig == b"TREE" {
            root_tree = parse_cache_tree_root(ext_data, hash_len);
        }
    }

    if pos != body_end {
        return None;
    }

    Some(ParsedIndex {
        version,
        hash_len,
        entries,
        root_tree,
    })
}

fn parse_cache_tree_root(data: &[u8], hash_len: usize) -> Option<(usize, String)> {
    // Root entry starts with empty NUL-terminated path `""\0`, then `<entry_count> <subtrees>\n`.
    if data.first().copied()? != 0 {
        return None;
    }
    let rest = &data[1..];
    let nl = rest.iter().position(|&b| b == b'\n')?;
    let header = std::str::from_utf8(&rest[..nl]).ok()?;
    let entry_count: i64 = header.split(' ').next()?.parse().ok()?;
    if entry_count < 0 {
        return None;
    }
    let oid_start = 1 + nl + 1;
    let oid_end = oid_start + hash_len;
    if oid_end > data.len() {
        return None;
    }
    Some((entry_count as usize, hex_encode(&data[oid_start..oid_end])))
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(slice))
}

fn read_be_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice: [u8; 2] = bytes.get(offset..offset + 2)?.try_into().ok()?;
    Some(u16::from_be_bytes(slice))
}

fn read_git_varint(bytes: &[u8], pos: &mut usize, limit: usize) -> Option<usize> {
    if *pos >= limit {
        return None;
    }
    let mut b = *bytes.get(*pos)?;
    *pos += 1;
    let mut val = (b & 0x7f) as usize;
    while (b & 0x80) != 0 {
        if *pos >= limit {
            return None;
        }
        val = val.checked_add(1)?;
        b = *bytes.get(*pos)?;
        *pos += 1;
        val = val.checked_shl(7)?.checked_add((b & 0x7f) as usize)?;
    }
    Some(val)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(target_os = "macos")]
fn compute_hash(data: &[u8], hash_len: usize) -> Option<Vec<u8>> {
    #[repr(C)]
    struct CcSha1Ctx {
        opaque: [u8; 96],
    }
    #[repr(C)]
    struct CcSha256Ctx {
        opaque: [u8; 104],
    }

    unsafe extern "C" {
        fn CC_SHA1_Init(c: *mut CcSha1Ctx) -> libc::c_int;
        fn CC_SHA1_Update(c: *mut CcSha1Ctx, data: *const libc::c_void, len: u32) -> libc::c_int;
        fn CC_SHA1_Final(md: *mut u8, c: *mut CcSha1Ctx) -> libc::c_int;
        fn CC_SHA256_Init(c: *mut CcSha256Ctx) -> libc::c_int;
        fn CC_SHA256_Update(
            c: *mut CcSha256Ctx,
            data: *const libc::c_void,
            len: u32,
        ) -> libc::c_int;
        fn CC_SHA256_Final(md: *mut u8, c: *mut CcSha256Ctx) -> libc::c_int;
    }

    const CHUNK: usize = 1 << 30; // 1 GiB safe chunks for CC_LONG (u32)
    match hash_len {
        20 => {
            let mut ctx = CcSha1Ctx { opaque: [0u8; 96] };
            let mut out = vec![0u8; 20];
            // SAFETY: Valid initialized CommonCrypto SHA-1 context and output buffer.
            unsafe {
                CC_SHA1_Init(&mut ctx);
                for chunk in data.chunks(CHUNK) {
                    CC_SHA1_Update(&mut ctx, chunk.as_ptr().cast(), chunk.len() as u32);
                }
                CC_SHA1_Final(out.as_mut_ptr(), &mut ctx);
            }
            Some(out)
        }
        32 => {
            let mut ctx = CcSha256Ctx { opaque: [0u8; 104] };
            let mut out = vec![0u8; 32];
            // SAFETY: Valid initialized CommonCrypto SHA-256 context and output buffer.
            unsafe {
                CC_SHA256_Init(&mut ctx);
                for chunk in data.chunks(CHUNK) {
                    CC_SHA256_Update(&mut ctx, chunk.as_ptr().cast(), chunk.len() as u32);
                }
                CC_SHA256_Final(out.as_mut_ptr(), &mut ctx);
            }
            Some(out)
        }
        _ => None,
    }
}

#[cfg(not(target_os = "macos"))]
fn compute_hash(_data: &[u8], _hash_len: usize) -> Option<Vec<u8>> {
    None
}

/// Fast macOS APFS zero-copy file clone via `clonefile(2)` (falls back to `fs::copy`).
pub fn clone_or_copy_file(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        if let (Ok(c_src), Ok(c_dst)) = (
            CString::new(src.as_os_str().as_bytes()),
            CString::new(dst.as_os_str().as_bytes()),
        ) {
            // SAFETY: Both CStrings are valid NUL-terminated paths.
            if unsafe { libc::clonefile(c_src.as_ptr(), c_dst.as_ptr(), 0) } == 0 {
                return Ok(());
            }
        }
    }
    fs::copy(src, dst)?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct DirEntryStat<'a> {
    name: &'a [u8],
    obj_type: ObjType,
    dev: u64,
    ino: u64,
    mtime_s: i64,
    mtime_ns: i64,
    ctime_s: i64,
    ctime_ns: i64,
    uid: u32,
    gid: u32,
    mode_bits: u32,
    size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObjType {
    Reg,
    Dir,
    Link,
    Other,
}

#[cfg(target_os = "macos")]
fn for_each_dir_entry(
    dir_path: &Path,
    buf: &mut [u8],
    mut f: impl FnMut(DirEntryStat<'_>),
) -> io::Result<()> {
    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_NAME: u32 = 0x0000_0001;
    const ATTR_CMN_DEVID: u32 = 0x0000_0002;
    const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
    const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
    const ATTR_CMN_CHGTIME: u32 = 0x0000_0800;
    const ATTR_CMN_OWNERID: u32 = 0x0000_8000;
    const ATTR_CMN_GRPID: u32 = 0x0001_0000;
    const ATTR_CMN_ACCESSMASK: u32 = 0x0002_0000;
    const ATTR_CMN_FILEID: u32 = 0x0200_0000;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;
    const FSOPT_NOFOLLOW: u64 = 0x0000_0001;

    const VREG: u32 = 1;
    const VDIR: u32 = 2;
    const VLNK: u32 = 5;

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
        fn getattrlistbulk(
            dirfd: libc::c_int,
            alist: *mut AttrList,
            attribute_buffer: *mut libc::c_void,
            buffer_size: libc::size_t,
            options: u64,
        ) -> libc::c_int;
    }

    let c_path = CString::new(dir_path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL byte in directory path"))?;
    // SAFETY: `c_path` is a valid NUL-terminated path.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }

    struct FdGuard(libc::c_int);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            // SAFETY: Owned open file descriptor.
            unsafe {
                libc::close(self.0);
            }
        }
    }
    let _fd_guard = FdGuard(fd);

    let mut al = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_NAME
            | ATTR_CMN_DEVID
            | ATTR_CMN_OBJTYPE
            | ATTR_CMN_MODTIME
            | ATTR_CMN_CHGTIME
            | ATTR_CMN_OWNERID
            | ATTR_CMN_GRPID
            | ATTR_CMN_ACCESSMASK
            | ATTR_CMN_FILEID,
        volattr: 0,
        dirattr: 0,
        fileattr: ATTR_FILE_DATALENGTH,
        forkattr: 0,
    };

    loop {
        // SAFETY: `fd` is open, `al` and `buf` are valid for the call duration.
        let count = unsafe {
            getattrlistbulk(
                fd,
                &mut al,
                buf.as_mut_ptr().cast(),
                buf.len(),
                FSOPT_NOFOLLOW,
            )
        };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        if count == 0 {
            break;
        }

        let mut offset = 0usize;
        for _ in 0..count {
            if offset + 4 > buf.len() {
                break;
            }
            let entry_len =
                u32::from_ne_bytes(buf[offset..offset + 4].try_into().unwrap()) as usize;
            if entry_len < 24 || offset + entry_len > buf.len() {
                break;
            }
            let entry = &buf[offset..offset + entry_len];
            offset += entry_len;

            let mut cur = 4usize;
            let ret_common = u32::from_ne_bytes(entry[cur..cur + 4].try_into().unwrap());
            let ret_file = u32::from_ne_bytes(entry[cur + 12..cur + 16].try_into().unwrap());
            cur += 20; // attribute_set_t = 5 x u32

            let mut name: &[u8] = b"";
            let mut dev = 0u64;
            let mut obj_type = ObjType::Other;
            let mut mtime_s = 0i64;
            let mut mtime_ns = 0i64;
            let mut ctime_s = 0i64;
            let mut ctime_ns = 0i64;
            let mut uid = 0u32;
            let mut gid = 0u32;
            let mut mode_bits = 0u32;
            let mut ino = 0u64;
            let mut size = 0u64;

            if (ret_common & ATTR_CMN_NAME) != 0 && cur + 8 <= entry.len() {
                let data_off = i32::from_ne_bytes(entry[cur..cur + 4].try_into().unwrap());
                let data_len =
                    u32::from_ne_bytes(entry[cur + 4..cur + 8].try_into().unwrap()) as usize;
                let name_start = (cur as isize + data_off as isize) as usize;
                if data_off >= 0 && name_start + data_len <= entry.len() {
                    let raw = &entry[name_start..name_start + data_len];
                    name = match raw.iter().position(|&b| b == 0) {
                        Some(nul) => &raw[..nul],
                        None => raw,
                    };
                }
                cur += 8;
            }
            if (ret_common & ATTR_CMN_DEVID) != 0 && cur + 4 <= entry.len() {
                dev = i32::from_ne_bytes(entry[cur..cur + 4].try_into().unwrap()) as u64;
                cur += 4;
            }
            if (ret_common & ATTR_CMN_OBJTYPE) != 0 && cur + 4 <= entry.len() {
                let raw_t = u32::from_ne_bytes(entry[cur..cur + 4].try_into().unwrap());
                obj_type = match raw_t {
                    VREG => ObjType::Reg,
                    VDIR => ObjType::Dir,
                    VLNK => ObjType::Link,
                    _ => ObjType::Other,
                };
                cur += 4;
            }
            if (ret_common & ATTR_CMN_MODTIME) != 0 && cur + 16 <= entry.len() {
                mtime_s = i64::from_ne_bytes(entry[cur..cur + 8].try_into().unwrap());
                mtime_ns = i64::from_ne_bytes(entry[cur + 8..cur + 16].try_into().unwrap());
                cur += 16;
            }
            if (ret_common & ATTR_CMN_CHGTIME) != 0 && cur + 16 <= entry.len() {
                ctime_s = i64::from_ne_bytes(entry[cur..cur + 8].try_into().unwrap());
                ctime_ns = i64::from_ne_bytes(entry[cur + 8..cur + 16].try_into().unwrap());
                cur += 16;
            }
            if (ret_common & ATTR_CMN_OWNERID) != 0 && cur + 4 <= entry.len() {
                uid = u32::from_ne_bytes(entry[cur..cur + 4].try_into().unwrap());
                cur += 4;
            }
            if (ret_common & ATTR_CMN_GRPID) != 0 && cur + 4 <= entry.len() {
                gid = u32::from_ne_bytes(entry[cur..cur + 4].try_into().unwrap());
                cur += 4;
            }
            if (ret_common & ATTR_CMN_ACCESSMASK) != 0 && cur + 4 <= entry.len() {
                mode_bits = u32::from_ne_bytes(entry[cur..cur + 4].try_into().unwrap());
                cur += 4;
            }
            if (ret_common & ATTR_CMN_FILEID) != 0 && cur + 8 <= entry.len() {
                ino = u64::from_ne_bytes(entry[cur..cur + 8].try_into().unwrap());
                cur += 8;
            }
            if (ret_file & ATTR_FILE_DATALENGTH) != 0 && cur + 8 <= entry.len() {
                let raw_sz = i64::from_ne_bytes(entry[cur..cur + 8].try_into().unwrap());
                size = raw_sz.max(0) as u64;
            } else if obj_type == ObjType::Link && !name.is_empty() {
                // `ATTR_FILE_DATALENGTH` is only populated for regular files; fetch symlink length via lstat.
                let link_path = dir_path.join(OsStr::from_bytes(name));
                if let Ok(meta) = fs::symlink_metadata(&link_path) {
                    size = meta.size();
                }
            }

            if !name.is_empty() && name != b"." && name != b".." {
                f(DirEntryStat {
                    name,
                    obj_type,
                    dev,
                    ino,
                    mtime_s,
                    mtime_ns,
                    ctime_s,
                    ctime_ns,
                    uid,
                    gid,
                    mode_bits,
                    size,
                });
            }
        }
    }

    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn for_each_dir_entry(
    dir_path: &Path,
    _buf: &mut [u8],
    mut f: impl FnMut(DirEntryStat<'_>),
) -> io::Result<()> {
    for entry in fs::read_dir(dir_path)? {
        let entry = entry?;
        let name = entry.file_name().into_vec();
        let meta = fs::symlink_metadata(entry.path())?;
        let ft = meta.file_type();
        let obj_type = if ft.is_file() {
            ObjType::Reg
        } else if ft.is_dir() {
            ObjType::Dir
        } else if ft.is_symlink() {
            ObjType::Link
        } else {
            ObjType::Other
        };
        f(DirEntryStat {
            name: &name,
            obj_type,
            dev: meta.dev(),
            ino: meta.ino(),
            mtime_s: meta.mtime(),
            mtime_ns: meta.mtime_nsec(),
            ctime_s: meta.ctime(),
            ctime_ns: meta.ctime_nsec(),
            uid: meta.uid(),
            gid: meta.gid(),
            mode_bits: meta.permissions().mode(),
            size: meta.size(),
        });
    }
    Ok(())
}

struct DirIndex<'a> {
    /// Directory relative path -> sorted `(entry_name, &IndexEntry)` list (binary-searched with zero per-file hashing).
    files_by_dir: HashMap<&'a [u8], Vec<(&'a [u8], &'a IndexEntry<'a>)>>,
    /// All relative directory paths that contain tracked entries (directly or nested).
    tracked_dirs: HashSet<&'a [u8]>,
}

fn lookup_sorted_entry<'a>(
    entries: &[(&'a [u8], &'a IndexEntry<'a>)],
    name: &[u8],
) -> Option<&'a IndexEntry<'a>> {
    entries
        .binary_search_by_key(&name, |(n, _)| *n)
        .ok()
        .map(|idx| entries[idx].1)
}

fn build_dir_index<'a>(entries: &'a [IndexEntry<'a>]) -> DirIndex<'a> {
    let mut files_by_dir: HashMap<&'a [u8], Vec<(&'a [u8], &'a IndexEntry<'a>)>> = HashMap::new();
    let mut tracked_dirs: HashSet<&'a [u8]> = HashSet::new();
    tracked_dirs.insert(b"");

    for entry in entries {
        if entry.stage != 0 {
            continue;
        }
        let path_bytes: &'a [u8] = entry.path.as_ref();
        let (dir, name) = match path_bytes.iter().rposition(|&b| b == b'/') {
            Some(pos) => (&path_bytes[..pos], &path_bytes[pos + 1..]),
            None => (&b""[..], path_bytes),
        };

        files_by_dir.entry(dir).or_default().push((name, entry));

        if !dir.is_empty() && !tracked_dirs.contains(dir) {
            let mut cur = dir;
            while !cur.is_empty() {
                if !tracked_dirs.insert(cur) {
                    break;
                }
                cur = match cur.iter().rposition(|&b| b == b'/') {
                    Some(p) => &cur[..p],
                    None => b"",
                };
            }
        }
    }

    // Git's index is already sorted lexicographically; verify and sort only if out of order.
    for list in files_by_dir.values_mut() {
        if list.windows(2).any(|w| w[0].0 > w[1].0) {
            list.sort_unstable_by_key(|(name, _)| *name);
        }
    }

    DirIndex {
        files_by_dir,
        tracked_dirs,
    }
}

/// Stamp exact current APFS `(ctime, mtime, dev, ino, uid, gid, size)` into a pristine base index
/// in parallel across CPU cores, avoiding a full-tree `git update-index --refresh` re-hash.
/// Requires `expected_tree_oid` to match the index's validated `TREE` root cache-tree OID so a
/// concurrent `git add` or `git commit` on the host during seeding can never leak into the base.
/// Returns `Ok(true)` if every entry matched on disk and the index was atomically updated, or
/// `Ok(false)` if any entry is missing/mismatched or unsupported (caller falls back to `git`).
pub fn stamp_index_stats(
    mount_point: &Path,
    index_path: &Path,
    hash_len: usize,
    expected_tree_oid: Option<&str>,
) -> Result<bool> {
    let Some(expected_tree) = expected_tree_oid else {
        return Ok(false);
    };
    let mut bytes = fs::read(index_path)?;
    let Some(body_len) = bytes.len().checked_sub(hash_len) else {
        return Ok(false);
    };
    let Some(expected_cksum) = compute_hash(&bytes[..body_len], hash_len) else {
        return Ok(false);
    };
    let trailing = &bytes[body_len..];
    // Accept both standard index checksum and all-zero `index.skipHash=true` checksum.
    if trailing != expected_cksum.as_slice() && !trailing.iter().all(|&b| b == 0) {
        return Ok(false);
    }

    let all_updates = {
        let Some(parsed) = parse_git_index(&bytes, hash_len) else {
            return Ok(false);
        };
        let tree_matches = parsed
            .root_tree
            .as_ref()
            .is_some_and(|(cnt, rt)| *cnt == parsed.entries.len() && rt == expected_tree);
        if !tree_matches {
            return Ok(false);
        }
        if parsed.entries.iter().any(|e| {
            e.stage != 0
                || e.mode == 0o160000
                || e.assume_unchanged
                || e.skip_worktree
                || e.intent_to_add
        }) {
            return Ok(false);
        }

        let dir_index = build_dir_index(&parsed.entries);
        let dirs: Vec<&[u8]> = dir_index.files_by_dir.keys().copied().collect();
        let next_dir = std::sync::atomic::AtomicUsize::new(0);
        let updates: Mutex<Vec<(usize, [u8; 40])>> =
            Mutex::new(Vec::with_capacity(parsed.entries.len()));
        let mismatch = std::sync::atomic::AtomicBool::new(false);

        let worker_count = std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 16))
            .unwrap_or(4);

        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    let mut buf = vec![0u8; 64 * 1024];
                    let mut local_updates = Vec::new();
                    loop {
                        if mismatch.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        }
                        let idx = next_dir.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if idx >= dirs.len() {
                            break;
                        }
                        let dir_rel = dirs[idx];
                        let Some(expected_list) = dir_index.files_by_dir.get(dir_rel) else {
                            continue;
                        };
                        let full_dir = if dir_rel.is_empty() {
                            mount_point.to_path_buf()
                        } else {
                            mount_point.join(Path::new(OsStr::from_bytes(dir_rel)))
                        };
                        let mut seen = 0usize;
                        let mut failed = false;
                        let res = for_each_dir_entry(&full_dir, &mut buf, |d| {
                            if failed {
                                return;
                            }
                            let Some(entry) = lookup_sorted_entry(expected_list, d.name) else {
                                return;
                            };
                            let type_ok = match entry.mode {
                                0o100644 => {
                                    d.obj_type == ObjType::Reg && (d.mode_bits & 0o111) == 0
                                }
                                0o100755 => {
                                    d.obj_type == ObjType::Reg && (d.mode_bits & 0o111) != 0
                                }
                                0o120000 => d.obj_type == ObjType::Link,
                                _ => false,
                            };
                            // Verify size and mtime still match the clean host index entry so a
                            // concurrent edit during seeding falls back to `git checkout`.
                            let meta_matches_host = (d.size as u32) == entry.size
                                && (d.mtime_s as u32) == entry.mtime_s
                                && (d.mtime_ns as u32) == entry.mtime_ns;
                            if !type_ok || !meta_matches_host {
                                failed = true;
                                return;
                            }
                            seen += 1;
                            let mut stat_buf = [0u8; 40];
                            stat_buf[0..4].copy_from_slice(&(d.ctime_s as u32).to_be_bytes());
                            stat_buf[4..8].copy_from_slice(&(d.ctime_ns as u32).to_be_bytes());
                            stat_buf[8..12].copy_from_slice(&(d.mtime_s as u32).to_be_bytes());
                            stat_buf[12..16].copy_from_slice(&(d.mtime_ns as u32).to_be_bytes());
                            stat_buf[16..20].copy_from_slice(&(d.dev as u32).to_be_bytes());
                            stat_buf[20..24].copy_from_slice(&(d.ino as u32).to_be_bytes());
                            stat_buf[24..28].copy_from_slice(&entry.mode.to_be_bytes());
                            stat_buf[28..32].copy_from_slice(&d.uid.to_be_bytes());
                            stat_buf[32..36].copy_from_slice(&d.gid.to_be_bytes());
                            stat_buf[36..40].copy_from_slice(&(d.size as u32).to_be_bytes());
                            local_updates.push((entry.stat_offset, stat_buf));
                        });
                        if res.is_err() || failed || seen != expected_list.len() {
                            mismatch.store(true, std::sync::atomic::Ordering::Relaxed);
                            break;
                        }
                    }
                    if !local_updates.is_empty() {
                        updates.lock().unwrap().extend(local_updates);
                    }
                });
            }
        });

        if mismatch.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(false);
        }

        let all_updates = updates.into_inner().unwrap();
        if all_updates.len() != parsed.entries.len() {
            return Ok(false);
        }
        all_updates
    };

    for (offset, stat_buf) in all_updates {
        bytes[offset..offset + 40].copy_from_slice(&stat_buf);
    }

    let Some(new_cksum) = compute_hash(&bytes[..body_len], hash_len) else {
        return Ok(false);
    };
    bytes[body_len..].copy_from_slice(&new_cksum);

    // Write atomically in place so index mtime is strictly newer than all stamped files.
    let tmp_path = index_path.with_added_extension(format!("stamp.{}", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut f = fs::File::create(&tmp_path)?;
        f.write_all(&bytes)?;
        f.flush()?;
        fs::rename(&tmp_path, index_path)
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res?;
    Ok(true)
}

#[derive(Debug)]
struct DirtyCandidate {
    path: Vec<u8>,
    mode: u32,
    oid_hex: String,
}

#[derive(Debug)]
struct UntrackedCandidate {
    path: Vec<u8>,
    is_dir: bool,
}

/// Fast native strict workspace inspector.
/// Uses direct binary `.git/index` parsing + 16-core `getattrlistbulk(2)` to inspect up to
/// 1,000,000 files without spawning `git status`, `git ls-files -v`, or `git ls-files --stage`,
/// while preserving strict `ctime_ns` + `ino` + `assume-unchanged` + `skip-worktree` +
/// unreadable-directory + gitlink + submodule + stash + tag + unpushed-commit safety checks.
///
/// Returns `Ok(None)` when the workspace uses an unsupported index format (e.g. split-index or
/// sparse-directory index) so the caller can fall back transparently to standard `git`.
pub fn inspect_workspace_fast(
    mount_point: &Path,
    base_commit: &str,
    base_tree_oid: Option<&str>,
    strict: bool,
    git_cmd_builder: fn(&Path) -> Command,
) -> Result<Option<WorkspaceGitStatus>> {
    let git_dir = mount_point.join(".git");
    if !git_dir.is_dir() || git_dir.join("reftable").is_dir() {
        return Ok(None);
    }

    let hash_len = match base_commit.len() {
        40 => 20,
        64 => 32,
        _ => return Ok(None),
    };

    let Some((head_sha, current_branch)) = read_head_fast(&git_dir) else {
        return Ok(None);
    };

    let index_path = git_dir.join("index");
    let Ok(index_meta) = fs::metadata(&index_path) else {
        return Ok(None);
    };
    let index_mtime = (index_meta.mtime(), index_meta.mtime_nsec());
    let Ok(index_bytes) = fs::read(&index_path) else {
        return Ok(None);
    };
    let Some(parsed) = parse_git_index(&index_bytes, hash_len) else {
        return Ok(None);
    };

    // 1. Staged changes & conflicts check.
    let mut dirty_files = 0usize;
    let mut has_stage_or_ita = false;
    let mut gitlink_paths: Vec<Vec<u8>> = Vec::new();
    for entry in &parsed.entries {
        if entry.stage != 0 || entry.intent_to_add {
            has_stage_or_ita = true;
        }
        if entry.mode == 0o160000 {
            gitlink_paths.push(entry.path.to_vec());
        }
    }

    if has_stage_or_ita {
        dirty_files += count_staged_diffs(mount_point, git_cmd_builder)?.max(1);
    } else {
        let head_tree = if head_sha == base_commit {
            if let Some(tree) = base_tree_oid {
                Some(tree.to_string())
            } else {
                resolve_head_tree(mount_point, git_cmd_builder)?
            }
        } else {
            resolve_head_tree(mount_point, git_cmd_builder)?
        };
        let staged_clean = head_tree
            .as_deref()
            .zip(parsed.root_tree.as_ref())
            .is_some_and(|(ht, (cnt, rt))| *cnt == parsed.entries.len() && ht == rt.as_str());
        if !staged_clean {
            dirty_files += count_staged_diffs(mount_point, git_cmd_builder)?;
        }
    }

    // 2. Parallel working-tree scan via `getattrlistbulk(2)`.
    let mount_dev = fs::metadata(mount_point)?.dev();
    let dir_index = build_dir_index(&parsed.entries);

    struct WalkState<'a> {
        queue: VecDeque<&'a [u8]>,
        active_workers: usize,
        failed: bool,
    }

    let walk = Mutex::new(WalkState {
        queue: VecDeque::from([&b""[..]]),
        active_workers: 0,
        failed: false,
    });
    let cvar = std::sync::Condvar::new();
    let visited_dirs: Mutex<HashSet<&[u8]>> =
        Mutex::new(HashSet::with_capacity(dir_index.files_by_dir.len()));
    let missing_tracked = Mutex::new(0usize);
    let dirty_candidates: Mutex<Vec<DirtyCandidate>> = Mutex::new(Vec::new());
    let untracked_candidates: Mutex<Vec<UntrackedCandidate>> = Mutex::new(Vec::new());
    let fatal_err: Mutex<Option<BayouError>> = Mutex::new(None);

    let worker_count = if dir_index.tracked_dirs.len() <= 8 {
        1
    } else {
        std::thread::available_parallelism()
            .map(|n| n.get().clamp(1, 16))
            .unwrap_or(4)
    };

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                let mut buf = vec![0u8; 64 * 1024];
                let mut child_buf = Vec::with_capacity(256);
                let mut local_visited = Vec::new();
                let mut local_missing = 0usize;
                let mut local_dirty = Vec::new();
                let mut local_untracked = Vec::new();

                loop {
                    let dir_rel = {
                        let mut st = walk.lock().unwrap();
                        loop {
                            if st.failed {
                                break None;
                            }
                            if let Some(d) = st.queue.pop_front() {
                                st.active_workers += 1;
                                break Some(d);
                            }
                            if st.active_workers == 0 {
                                break None;
                            }
                            st = cvar.wait(st).unwrap();
                        }
                    };
                    let Some(dir_rel) = dir_rel else {
                        break;
                    };

                    let full_dir = if dir_rel.is_empty() {
                        mount_point.to_path_buf()
                    } else {
                        mount_point.join(Path::new(OsStr::from_bytes(dir_rel)))
                    };

                    let expected_files = dir_index.files_by_dir.get(dir_rel);
                    let mut seen_count = 0usize;
                    let mut new_subdirs = Vec::new();

                    match for_each_dir_entry(&full_dir, &mut buf, |d| {
                        if dir_rel.is_empty() && d.name == b".git" {
                            return;
                        }

                        if let Some(entry) =
                            expected_files.and_then(|list| lookup_sorted_entry(list, d.name))
                        {
                            seen_count += 1;
                            if entry.mode == 0o160000 {
                                // A gitlink must remain an empty directory (initialized submodules
                                // are checked via `count_submodules_fast`). Replacing it with a
                                // regular file/symlink is a typechange (` T`), and placing files
                                // inside an uninitialized gitlink dir is untracked work.
                                if d.obj_type != ObjType::Dir || d.dev != mount_dev {
                                    local_dirty.push(DirtyCandidate {
                                        path: entry.path.to_vec(),
                                        mode: entry.mode,
                                        oid_hex: hex_encode(&entry.oid[..hash_len]),
                                    });
                                } else {
                                    local_untracked.push(UntrackedCandidate {
                                        path: entry.path.to_vec(),
                                        is_dir: true,
                                    });
                                }
                                return;
                            }
                            if d.dev != mount_dev
                                || !stat_matches_index_entry(&d, entry, index_mtime, strict)
                            {
                                local_dirty.push(DirtyCandidate {
                                    path: entry.path.to_vec(),
                                    mode: entry.mode,
                                    oid_hex: hex_encode(&entry.oid[..hash_len]),
                                });
                            }
                            return;
                        }

                        // Skip known macOS / bayou root excludes when not tracked.
                        if dir_rel.is_empty() && ROOT_EXCLUDED_NAMES.contains(&d.name) {
                            return;
                        }

                        child_buf.clear();
                        if !dir_rel.is_empty() {
                            child_buf.extend_from_slice(dir_rel);
                            child_buf.push(b'/');
                        }
                        child_buf.extend_from_slice(d.name);

                        if d.obj_type == ObjType::Dir
                            && let Some(&tracked_slice) =
                                dir_index.tracked_dirs.get(child_buf.as_slice())
                        {
                            if d.dev != mount_dev {
                                local_untracked.push(UntrackedCandidate {
                                    path: child_buf.clone(),
                                    is_dir: true,
                                });
                            } else {
                                new_subdirs.push(tracked_slice);
                            }
                        } else {
                            local_untracked.push(UntrackedCandidate {
                                path: child_buf.clone(),
                                is_dir: d.obj_type == ObjType::Dir,
                            });
                        }
                    }) {
                        Ok(()) => {
                            if expected_files.is_some() {
                                local_visited.push(dir_rel);
                            }
                            if let Some(expected_list) = expected_files
                                && seen_count < expected_list.len()
                            {
                                local_missing += expected_list.len() - seen_count;
                            }

                            let mut st = walk.lock().unwrap();
                            for sub in new_subdirs {
                                st.queue.push_back(sub);
                            }
                            st.active_workers -= 1;
                            cvar.notify_all();
                        }
                        Err(err) => {
                            let mut ferr = fatal_err.lock().unwrap();
                            if ferr.is_none() {
                                *ferr = Some(BayouError::Git(format!(
                                    "cannot inspect directory '{}': {err}",
                                    full_dir.display()
                                )));
                            }
                            let mut st = walk.lock().unwrap();
                            st.failed = true;
                            st.active_workers -= 1;
                            cvar.notify_all();
                            break;
                        }
                    }
                }

                if !local_visited.is_empty() {
                    visited_dirs.lock().unwrap().extend(local_visited);
                }
                if local_missing > 0 {
                    *missing_tracked.lock().unwrap() += local_missing;
                }
                if !local_dirty.is_empty() {
                    dirty_candidates.lock().unwrap().extend(local_dirty);
                }
                if !local_untracked.is_empty() {
                    untracked_candidates.lock().unwrap().extend(local_untracked);
                }
            });
        }
    });

    if let Some(err) = fatal_err.into_inner().unwrap() {
        return Err(err);
    }

    let visited = visited_dirs.into_inner().unwrap();
    for (dir_rel, expected_list) in &dir_index.files_by_dir {
        if !visited.contains(dir_rel) {
            dirty_files += expected_list.len();
        }
    }
    dirty_files += missing_tracked.into_inner().unwrap();

    // 3. Content-verify the small candidate set of stat-mismatched/racy tracked files using real git.
    let candidates = dirty_candidates.into_inner().unwrap();
    if !candidates.is_empty() {
        dirty_files += verify_dirty_candidates(mount_point, &candidates, git_cmd_builder)?;
    }

    // 4. Filter untracked candidates through `.gitignore` / `.git/info/exclude` (pruning ignored dirs!).
    let untracked_files = count_non_ignored_untracked(
        mount_point,
        untracked_candidates.into_inner().unwrap(),
        git_cmd_builder,
    )?;

    // 5. Refs, commits ahead, stashes, tags, submodules, in-progress ops, linked worktrees.
    let (commits_ahead_of_base, commits_outside_head, stash_count, local_tags) = inspect_refs_fast(
        mount_point,
        &git_dir,
        &head_sha,
        base_commit,
        git_cmd_builder,
    )?;

    let initialized_submodules =
        count_submodules_fast(mount_point, &git_dir, &gitlink_paths, git_cmd_builder)?;
    let in_progress_git_op = has_in_progress_git_operation(&git_dir);
    let linked_worktrees = count_linked_worktrees(&git_dir)?;

    Ok(Some(WorkspaceGitStatus {
        head_sha,
        current_branch,
        dirty_files,
        untracked_files,
        commits_ahead_of_base,
        commits_outside_head,
        stash_count,
        local_tags,
        initialized_submodules,
        in_progress_git_op,
        linked_worktrees,
    }))
}

fn stat_matches_index_entry(
    d: &DirEntryStat,
    entry: &IndexEntry,
    index_mtime: (i64, i64),
    strict: bool,
) -> bool {
    let type_ok = match entry.mode {
        0o100644 => d.obj_type == ObjType::Reg && (d.mode_bits & 0o111) == 0,
        0o100755 => d.obj_type == ObjType::Reg && (d.mode_bits & 0o111) != 0,
        0o120000 => d.obj_type == ObjType::Link,
        _ => return false,
    };
    if !type_ok {
        return false;
    }
    if (d.size as u32) != entry.size || (d.ino as u32) != entry.ino {
        return false;
    }
    if (d.mtime_s as u32) != entry.mtime_s || (d.mtime_ns as u32) != entry.mtime_ns {
        return false;
    }
    if strict {
        if (d.ctime_s as u32) != entry.ctime_s
            || (d.ctime_ns as u32) != entry.ctime_ns
            || d.uid != entry.uid
            || d.gid != entry.gid
        {
            return false;
        }
        // Racy-git guard: if file was modified/changed at or after index mtime, verify its content.
        if (d.mtime_s, d.mtime_ns) >= index_mtime || (d.ctime_s, d.ctime_ns) >= index_mtime {
            return false;
        }
    }
    true
}

fn join_rel(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir.is_empty() {
        name.to_vec()
    } else {
        let mut out = Vec::with_capacity(dir.len() + 1 + name.len());
        out.extend_from_slice(dir);
        out.push(b'/');
        out.extend_from_slice(name);
        out
    }
}

fn verify_dirty_candidates(
    mount_point: &Path,
    candidates: &[DirtyCandidate],
    git_cmd_builder: fn(&Path) -> Command,
) -> Result<usize> {
    let check_one = |cand: &DirtyCandidate| -> bool {
        let rel = PathBuf::from(OsString::from_vec(cand.path.clone()));
        let full = mount_point.join(&rel);
        let Ok(meta) = fs::symlink_metadata(&full) else {
            return true;
        };
        let matches = match cand.mode {
            0o120000 => {
                if !meta.file_type().is_symlink() {
                    false
                } else if let Ok(target) = fs::read_link(&full)
                    && let Ok(out) = git_cmd_builder(mount_point)
                        .args(["cat-file", "blob", &cand.oid_hex])
                        .output()
                    && out.status.success()
                {
                    target.as_os_str().as_bytes() == out.stdout.as_slice()
                } else {
                    false
                }
            }
            0o100644 | 0o100755 => {
                let want_exec = cand.mode == 0o100755;
                let is_exec = (meta.permissions().mode() & 0o111) != 0;
                if !meta.file_type().is_file() || want_exec != is_exec {
                    false
                } else {
                    git_cmd_builder(mount_point)
                        .args(["hash-object", "--path"])
                        .arg(&rel)
                        .arg("--")
                        .arg(&full)
                        .output()
                        .ok()
                        .filter(|o| o.status.success())
                        .is_some_and(|o| {
                            let s = o.stdout.strip_suffix(b"\n").unwrap_or(&o.stdout);
                            String::from_utf8_lossy(s) == cand.oid_hex
                        })
                }
            }
            _ => false,
        };
        !matches
    };

    if candidates.len() <= 4 {
        return Ok(candidates.iter().filter(|c| check_one(c)).count());
    }

    let worker_count = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(4)
        .min(candidates.len());
    let next_idx = std::sync::atomic::AtomicUsize::new(0);
    let dirty_total = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                let mut local = 0usize;
                loop {
                    let i = next_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= candidates.len() {
                        break;
                    }
                    if check_one(&candidates[i]) {
                        local += 1;
                    }
                }
                if local > 0 {
                    dirty_total.fetch_add(local, std::sync::atomic::Ordering::Relaxed);
                }
            });
        }
    });
    Ok(dirty_total.into_inner())
}

fn count_non_ignored_untracked(
    mount_point: &Path,
    mut wave: Vec<UntrackedCandidate>,
    git_cmd_builder: fn(&Path) -> Command,
) -> Result<usize> {
    let mut untracked_count = 0usize;

    while !wave.is_empty() {
        let ignored = batch_check_ignore(mount_point, &wave, git_cmd_builder)?;
        let mut next_wave = Vec::new();

        for item in wave {
            let query = if item.is_dir {
                let mut q = item.path.clone();
                q.push(b'/');
                q
            } else {
                item.path.clone()
            };
            if ignored.contains(&query) || ignored.contains(&item.path) {
                continue;
            }
            if !item.is_dir {
                untracked_count += 1;
                continue;
            }
            // Non-ignored untracked directory: recurse to see if it holds any non-ignored file
            // (matches Git: empty directories or directories containing only ignored files are clean).
            let full_dir = mount_point.join(Path::new(OsStr::from_bytes(&item.path)));
            let mut dir_buf = vec![0u8; 64 * 1024];
            for_each_dir_entry(&full_dir, &mut dir_buf, |child| {
                if child.name == b".git" {
                    // Nested embedded git repository inside an untracked dir is unsaved work.
                    untracked_count += 1;
                    return;
                }
                next_wave.push(UntrackedCandidate {
                    path: join_rel(&item.path, child.name),
                    is_dir: child.obj_type == ObjType::Dir,
                });
            })
            .map_err(|err| {
                BayouError::Git(format!(
                    "cannot inspect untracked directory '{}': {err}",
                    full_dir.display()
                ))
            })?;
        }

        wave = next_wave;
    }

    Ok(untracked_count)
}

fn batch_check_ignore(
    mount_point: &Path,
    items: &[UntrackedCandidate],
    git_cmd_builder: fn(&Path) -> Command,
) -> Result<HashSet<Vec<u8>>> {
    let mut cmd = git_cmd_builder(mount_point);
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .args(["check-ignore", "--no-index", "--stdin", "-z"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    let stdin_pipe = child.stdin.take();
    // Write stdin on a dedicated thread while draining stdout/stderr concurrently so large
    // batches (>8,000 ignored paths) never deadlock when the OS stdout pipe buffer fills.
    let (write_res, wait_res) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || -> io::Result<()> {
            if let Some(mut stdin) = stdin_pipe {
                let mut writer = io::BufWriter::with_capacity(64 * 1024, &mut stdin);
                for item in items {
                    writer.write_all(&item.path)?;
                    if item.is_dir {
                        writer.write_all(b"/")?;
                    }
                    writer.write_all(b"\0")?;
                }
                writer.flush()?;
            }
            Ok(())
        });
        let wait_res = child.wait_with_output();
        let write_res = writer.join().unwrap_or(Ok(()));
        (write_res, wait_res)
    });
    let output = wait_res?;
    if let Err(err) = write_res
        && err.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(err.into());
    }
    // `git check-ignore` exits 0 if at least one path is ignored, 1 if none are ignored.
    if !matches!(output.status.code(), Some(0 | 1)) {
        return Err(BayouError::CommandFailed {
            cmd: "git check-ignore --stdin -z".into(),
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().into(),
        });
    }
    let mut ignored = HashSet::new();
    for entry in output.stdout.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        ignored.insert(entry.to_vec());
    }
    Ok(ignored)
}

fn resolve_head_tree(
    mount_point: &Path,
    git_cmd_builder: fn(&Path) -> Command,
) -> Result<Option<String>> {
    let out = git_cmd_builder(mount_point)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["rev-parse", "--verify", "HEAD^{tree}"])
        .output()?;
    if !out.status.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout));
    Ok(Some(text.into_owned()))
}

fn count_staged_diffs(mount_point: &Path, git_cmd_builder: fn(&Path) -> Command) -> Result<usize> {
    let out = git_cmd_builder(mount_point)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["diff-index", "--cached", "--name-only", "-z", "HEAD"])
        .output()?;
    if !out.status.success() {
        return Err(BayouError::CommandFailed {
            cmd: "git diff-index --cached".into(),
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().into(),
        });
    }
    Ok(out
        .stdout
        .split(|&b| b == 0)
        .filter(|e| !e.is_empty())
        .count())
}

fn read_head_fast(git_dir: &Path) -> Option<(String, Option<String>)> {
    let raw = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let trimmed = raw.trim();
    if let Some(target) = trimmed.strip_prefix("ref:") {
        let ref_name = target.trim();
        let sha = resolve_ref_file(git_dir, ref_name, 8)?;
        let branch = ref_name.strip_prefix("refs/heads/").map(str::to_owned);
        Some((sha, branch))
    } else if is_hex_oid(trimmed) {
        Some((trimmed.to_string(), None))
    } else {
        None
    }
}

fn resolve_ref_file(git_dir: &Path, ref_name: &str, depth: usize) -> Option<String> {
    if depth == 0 {
        return None;
    }
    if let Ok(raw) = fs::read_to_string(git_dir.join(ref_name)) {
        let trimmed = raw.trim();
        if is_hex_oid(trimmed) {
            return Some(trimmed.to_string());
        }
        if let Some(sym) = trimmed.strip_prefix("ref:") {
            return resolve_ref_file(git_dir, sym.trim(), depth - 1);
        }
    }
    if let Ok(packed) = fs::read_to_string(git_dir.join("packed-refs")) {
        for line in packed.lines() {
            if line.starts_with('#') || line.starts_with('^') {
                continue;
            }
            if let Some((oid, name)) = line.split_once(' ')
                && name == ref_name
                && is_hex_oid(oid)
            {
                return Some(oid.to_string());
            }
        }
    }
    None
}

fn is_hex_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_ignored_bookkeeping_ref(ref_name: &str) -> bool {
    IGNORED_EXACT_REFS.contains(&ref_name)
        || IGNORED_REF_PREFIXES
            .iter()
            .any(|prefix| ref_name.starts_with(prefix))
}

fn collect_all_refs(git_dir: &Path) -> (HashMap<String, String>, bool) {
    let mut refs = HashMap::new();
    let mut saw_unparseable_user_ref = false;
    // Packed refs first (loose refs override packed refs).
    if let Ok(packed) = fs::read_to_string(git_dir.join("packed-refs")) {
        for line in packed.lines() {
            if line.starts_with('#') || line.starts_with('^') {
                continue;
            }
            if let Some((oid, name)) = line.split_once(' ')
                && is_hex_oid(oid)
            {
                refs.insert(name.to_string(), oid.to_string());
            }
        }
    }
    walk_loose_refs(
        git_dir,
        &git_dir.join("refs"),
        "refs",
        &mut refs,
        &mut saw_unparseable_user_ref,
    );
    (refs, saw_unparseable_user_ref)
}

fn walk_loose_refs(
    git_dir: &Path,
    dir: &Path,
    prefix: &str,
    out: &mut HashMap<String, String>,
    saw_unparseable_user_ref: &mut bool,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let full_ref = format!("{prefix}/{name}");
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            walk_loose_refs(git_dir, &path, &full_ref, out, saw_unparseable_user_ref);
        } else if ft.is_file() {
            if let Ok(raw) = fs::read_to_string(&path) {
                let trimmed = raw.trim();
                if is_hex_oid(trimmed) {
                    out.insert(full_ref, trimmed.to_string());
                } else if let Some(sym) = trimmed.strip_prefix("ref:") {
                    if let Some(resolved) = resolve_ref_file(git_dir, sym.trim(), 8) {
                        out.insert(full_ref, resolved);
                    } else if !is_ignored_bookkeeping_ref(&full_ref) {
                        *saw_unparseable_user_ref = true;
                    }
                } else if !is_ignored_bookkeeping_ref(&full_ref) {
                    *saw_unparseable_user_ref = true;
                }
            } else if !is_ignored_bookkeeping_ref(&full_ref) {
                *saw_unparseable_user_ref = true;
            }
        }
    }
}

fn inspect_refs_fast(
    mount_point: &Path,
    git_dir: &Path,
    head_sha: &str,
    base_commit: &str,
    git_cmd_builder: fn(&Path) -> Command,
) -> Result<(usize, usize, usize, usize)> {
    let (all_refs, saw_unparseable_user_ref) = collect_all_refs(git_dir);

    let stash_count = if all_refs.contains_key("refs/stash") {
        let out = git_cmd_builder(mount_point)
            .args(["rev-list", "--walk-reflogs", "--count", "refs/stash"])
            .output()?;
        if out.status.success() {
            let parsed: usize =
                String::from_utf8_lossy(out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout))
                    .parse()
                    .unwrap_or(1);
            parsed.max(1)
        } else {
            1
        }
    } else {
        0
    };

    let local_tags = all_refs
        .keys()
        .filter(|name| name.starts_with("refs/tags/"))
        .count();

    let mut covered_oids: HashSet<&str> = HashSet::new();
    covered_oids.insert(base_commit);
    for (name, oid) in &all_refs {
        if name.starts_with("refs/remotes/") {
            covered_oids.insert(oid.as_str());
        }
    }

    let mut needs_rev_list = saw_unparseable_user_ref || !covered_oids.contains(head_sha);
    if !needs_rev_list {
        for (name, oid) in &all_refs {
            if !is_ignored_bookkeeping_ref(name) && !covered_oids.contains(oid.as_str()) {
                needs_rev_list = true;
                break;
            }
        }
    }

    if !needs_rev_list {
        return Ok((0, 0, stash_count, local_tags));
    }

    // Slow path: at least one local ref or HEAD differs from base & remote tracking tips.
    let commits_ahead_of_base =
        rev_list_count_unpushed(mount_point, base_commit, false, git_cmd_builder)?;
    let commits_outside_head =
        rev_list_count_unpushed(mount_point, base_commit, true, git_cmd_builder)?;
    Ok((
        commits_ahead_of_base,
        commits_outside_head,
        stash_count,
        local_tags,
    ))
}

pub fn rev_list_count_unpushed(
    mount_point: &Path,
    base_commit: &str,
    exclude_head: bool,
    git_cmd_builder: fn(&Path) -> Command,
) -> Result<usize> {
    let mut cmd = git_cmd_builder(mount_point);
    cmd.args(["rev-list", "--count"]);
    if !exclude_head {
        cmd.arg("HEAD");
    }
    for exact in IGNORED_EXACT_REFS {
        cmd.arg(format!("--exclude={exact}"));
    }
    for prefix in IGNORED_REF_PREFIXES {
        cmd.arg(format!("--exclude={prefix}*"));
    }
    cmd.args(["--all", "--not"]);
    if exclude_head {
        cmd.arg("HEAD");
    }
    cmd.args([base_commit, "--remotes"]);

    let out = cmd.output()?;
    if !out.status.success() {
        return Err(BayouError::CommandFailed {
            cmd: "git rev-list --count".into(),
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().into(),
        });
    }
    let text = String::from_utf8_lossy(out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout));
    text.parse()
        .map_err(|error| BayouError::Git(format!("invalid commit count: {error}")))
}

fn count_submodules_fast(
    mount_point: &Path,
    git_dir: &Path,
    gitlink_paths: &[Vec<u8>],
    git_cmd_builder: fn(&Path) -> Command,
) -> Result<usize> {
    let mut count = 0usize;
    let modules_dir = git_dir.join("modules");
    if modules_dir.exists() {
        count = fs::read_dir(&modules_dir)?
            .filter_map(std::result::Result::ok)
            .count();
    }
    if mount_point.join(".gitmodules").exists() {
        let out = git_cmd_builder(mount_point)
            .args(["submodule", "status", "--recursive"])
            .output()?;
        if out.status.success() {
            let active = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| !l.trim().is_empty() && !l.starts_with('-'))
                .count();
            count = count.max(active);
        }
    }
    let mut populated_gitlinks = 0usize;
    for raw in gitlink_paths {
        let rel = PathBuf::from(OsString::from_vec(raw.clone()));
        if mount_point.join(rel).join(".git").exists() {
            populated_gitlinks += 1;
        }
    }
    Ok(count.max(populated_gitlinks))
}

fn has_in_progress_git_operation(git_dir: &Path) -> bool {
    [
        "rebase-merge",
        "rebase-apply",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "sequencer",
    ]
    .iter()
    .any(|marker| git_dir.join(marker).exists())
}

fn count_linked_worktrees(git_dir: &Path) -> Result<usize> {
    let wt_dir = git_dir.join("worktrees");
    match fs::read_dir(&wt_dir) {
        Ok(entries) => Ok(entries.filter_map(std::result::Result::ok).count()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err.into()),
    }
}

/// Format a value safely for a Git `.git/config` entry.
/// Returns `None` for values containing `\r` or control bytes (which Git's config syntax cannot
/// represent via backslash escapes), letting callers fall back to `git config --file`.
pub fn escape_git_config_value(value: &str) -> Option<String> {
    if value.contains('\r') || value.bytes().any(|b| b < 0x20 && b != b'\t' && b != b'\n') {
        return None;
    }
    let needs_quotes = value.is_empty()
        || value.starts_with(char::is_whitespace)
        || value.ends_with(char::is_whitespace)
        || value.contains(['#', ';', '"', '\\', '\n', '\t']);
    if !needs_quotes {
        return Some(value.to_string());
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_branch_name_validator_matches_git_rules() {
        assert!(is_valid_branch_name_fast("main"));
        assert!(is_valid_branch_name_fast("feat/billing-fix"));
        assert!(is_valid_branch_name_fast("v1.2.3_rc-1"));
        assert!(!is_valid_branch_name_fast(""));
        assert!(!is_valid_branch_name_fast("@"));
        assert!(!is_valid_branch_name_fast("HEAD"));
        assert!(!is_valid_branch_name_fast("-bad"));
        assert!(!is_valid_branch_name_fast("bad..name"));
        assert!(!is_valid_branch_name_fast("bad//name"));
        assert!(!is_valid_branch_name_fast("bad.lock"));
        assert!(!is_valid_branch_name_fast("foo/.bar"));
        assert!(!is_valid_branch_name_fast("has space"));
        assert!(!is_valid_branch_name_fast("feat@{1}"));
    }

    #[test]
    fn ignored_bookkeeping_refs_skip_kite_and_keep_user_refs() {
        assert!(is_ignored_bookkeeping_ref("refs/kite/pre_land"));
        assert!(is_ignored_bookkeeping_ref("refs/kite/land_state"));
        assert!(is_ignored_bookkeeping_ref("refs/kite/keepalive/12345"));
        assert!(is_ignored_bookkeeping_ref("refs/remotes/origin/main"));
        assert!(is_ignored_bookkeeping_ref("refs/stash"));
        assert!(!is_ignored_bookkeeping_ref("refs/heads/main"));
        assert!(!is_ignored_bookkeeping_ref("refs/tags/v1.0"));
        assert!(!is_ignored_bookkeeping_ref("refs/notes/commits"));
        assert!(!is_ignored_bookkeeping_ref("refs/custom/exp"));
    }

    #[test]
    fn truncated_v4_index_returns_none_without_panicking() {
        // Header: DIRC, version 4, 1 entry, fixed 62 bytes ending right at body_end, plus 20-byte checksum.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"DIRC");
        bytes.extend_from_slice(&4u32.to_be_bytes());
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&[0u8; 62]); // exact fixed entry size, zero bytes left for varint/path
        bytes.extend_from_slice(&[0u8; 20]); // trailing checksum
        assert!(parse_git_index(&bytes, 20).is_none());

        // Same for v2 truncated right before path NUL terminator.
        bytes[7] = 2;
        assert!(parse_git_index(&bytes, 20).is_none());
    }

    #[test]
    fn escape_git_config_value_rejects_carriage_return_for_fallback() {
        assert_eq!(
            escape_git_config_value("Jane Doe").as_deref(),
            Some("Jane Doe")
        );
        assert_eq!(
            escape_git_config_value("a # b").as_deref(),
            Some("\"a # b\"")
        );
        assert!(escape_git_config_value("Jane Doe\r").is_none());
    }
}
