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

/// Return true if an index entry uses a special flag or gitlink mode that requires falling back
/// from fast stat-stamping to standard `git`.
pub fn has_special_index_flags(e: &IndexEntry<'_>) -> bool {
    e.stage != 0 || e.mode == 0o160000 || e.assume_unchanged || e.skip_worktree || e.intent_to_add
}

/// Pure-Rust implementation of `git check-ref-format --branch <name>` (validating `refs/heads/<name>`).
pub fn is_valid_branch_name_fast(name: &str) -> bool {
    if name.is_empty()
        || matches!(name, "@" | "HEAD")
        || name.starts_with(['-', '/'])
        || name.ends_with(['/', '.'])
        || ["..", "//", "@{"].iter().any(|bad| name.contains(bad))
        || name.bytes().any(|b| {
            b < 0x20
                || b == 0x7f
                || matches!(b, b' ' | b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
        })
    {
        return false;
    }
    name.split('/').all(|c| {
        !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock") && !matches!(c, "." | "..")
    })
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
    Some(u32::from_be_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn read_be_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

#[cfg(target_os = "macos")]
pub(crate) fn ne_u32(b: &[u8], o: usize) -> u32 {
    u32::from_ne_bytes(b[o..o + 4].try_into().unwrap())
}

#[cfg(target_os = "macos")]
pub(crate) fn ne_i32(b: &[u8], o: usize) -> i32 {
    i32::from_ne_bytes(b[o..o + 4].try_into().unwrap())
}

#[cfg(target_os = "macos")]
fn ne_u64(b: &[u8], o: usize) -> u64 {
    u64::from_ne_bytes(b[o..o + 8].try_into().unwrap())
}

#[cfg(target_os = "macos")]
pub(crate) fn ne_i64(b: &[u8], o: usize) -> i64 {
    i64::from_ne_bytes(b[o..o + 8].try_into().unwrap())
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

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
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
    struct CcSha1Ctx([u8; 96]);
    #[repr(C)]
    struct CcSha256Ctx([u8; 104]);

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
    macro_rules! cc_digest {
        ($ctx:expr, $len:expr, $init:ident, $update:ident, $final:ident) => {{
            let mut ctx = $ctx;
            let mut out = vec![0u8; $len];
            // SAFETY: Valid initialized CommonCrypto context and output buffer.
            unsafe {
                $init(&mut ctx);
                for chunk in data.chunks(CHUNK) {
                    $update(&mut ctx, chunk.as_ptr().cast(), chunk.len() as u32);
                }
                $final(out.as_mut_ptr(), &mut ctx);
            }
            Some(out)
        }};
    }
    match hash_len {
        20 => cc_digest!(
            CcSha1Ctx([0; 96]),
            20,
            CC_SHA1_Init,
            CC_SHA1_Update,
            CC_SHA1_Final
        ),
        32 => cc_digest!(
            CcSha256Ctx([0; 104]),
            32,
            CC_SHA256_Init,
            CC_SHA256_Update,
            CC_SHA256_Final
        ),
        _ => None,
    }
}

/// Clamped hardware worker thread count for parallel filesystem traversals.
pub(crate) fn worker_count(max_workers: usize) -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, max_workers))
        .unwrap_or(4.min(max_workers))
}

/// Bounded-worker parallel breadth-first traversal starting from `initial`, cancelling remaining
/// workers on the first error and merging per-worker local state via `finish_local`.
pub(crate) fn parallel_bfs<J: Send, L>(
    workers: usize,
    initial: J,
    init_local: impl Fn() -> L + Sync,
    step: impl Fn(J, &mut L) -> Result<Vec<J>> + Sync,
    finish_local: impl Fn(L) + Sync,
) -> Result<()> {
    struct State<J> {
        queue: VecDeque<J>,
        active: usize,
        failed: bool,
    }
    let state = Mutex::new(State {
        queue: VecDeque::from([initial]),
        active: 0,
        failed: false,
    });
    let cvar = std::sync::Condvar::new();
    let first_err: Mutex<Option<BayouError>> = Mutex::new(None);

    std::thread::scope(|scope| {
        for _ in 0..workers.max(1) {
            scope.spawn(|| {
                let mut local = init_local();
                loop {
                    let job = {
                        let mut st = state.lock().unwrap();
                        loop {
                            if st.failed {
                                break None;
                            }
                            if let Some(j) = st.queue.pop_front() {
                                st.active += 1;
                                break Some(j);
                            }
                            if st.active == 0 {
                                break None;
                            }
                            st = cvar.wait(st).unwrap();
                        }
                    };
                    let Some(job) = job else { break };
                    let res = step(job, &mut local);
                    let mut st = state.lock().unwrap();
                    match res {
                        Ok(next) => st.queue.extend(next),
                        Err(err) => {
                            first_err.lock().unwrap().get_or_insert(err);
                            st.failed = true;
                        }
                    }
                    st.active -= 1;
                    // Finishing a leaf while other workers are busy creates no work for sleepers.
                    if st.failed || st.active == 0 || !st.queue.is_empty() {
                        cvar.notify_all();
                    }
                    if st.failed {
                        break;
                    }
                }
                finish_local(local);
            });
        }
    });
    match first_err.into_inner().unwrap() {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

pub(crate) fn parallel_slice<T: Sync, L>(
    items: &[T],
    workers: usize,
    init_local: impl Fn() -> L + Sync,
    mut_step: impl Fn(&T, &mut L) -> bool + Sync,
    finish_local: impl Fn(L) + Sync,
) {
    if workers <= 1 {
        let mut local = init_local();
        for item in items {
            if !mut_step(item, &mut local) {
                break;
            }
        }
        finish_local(local);
        return;
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let mut local = init_local();
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    if i >= items.len() || !mut_step(&items[i], &mut local) {
                        break;
                    }
                }
                finish_local(local);
            });
        }
    });
}

fn join_mount_rel(mount_point: &Path, dir_rel: &[u8]) -> PathBuf {
    if dir_rel.is_empty() {
        mount_point.to_path_buf()
    } else {
        mount_point.join(Path::new(OsStr::from_bytes(dir_rel)))
    }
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

#[derive(Debug, Default, Clone, Copy)]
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

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ObjType {
    Reg,
    Dir,
    Link,
    #[default]
    Other,
}

#[cfg(target_os = "macos")]
#[repr(C)]
pub(crate) struct AttrList {
    pub bitmapcount: u16,
    pub reserved: u16,
    pub commonattr: u32,
    pub volattr: u32,
    pub dirattr: u32,
    pub fileattr: u32,
    pub forkattr: u32,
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

    fn read_attr<'a, T>(
        entry: &'a [u8],
        mask: u32,
        flag: u32,
        cur: &mut usize,
        size: usize,
        parse: impl FnOnce(&'a [u8], usize) -> T,
    ) -> Option<T> {
        if (mask & flag) != 0 && *cur + size <= entry.len() {
            let val = parse(entry, *cur);
            *cur += size;
            Some(val)
        } else {
            None
        }
    }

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
            let entry_len = ne_u32(buf, offset) as usize;
            if entry_len < 24 || offset + entry_len > buf.len() {
                break;
            }
            let entry = &buf[offset..offset + entry_len];
            offset += entry_len;

            let ret_common = ne_u32(entry, 4);
            let ret_file = ne_u32(entry, 16);
            let mut cur = 24usize; // 4-byte len + 20-byte attribute_set_t

            let mut stat = DirEntryStat::default();

            if let Some(name) = read_attr(entry, ret_common, ATTR_CMN_NAME, &mut cur, 8, |e, c| {
                let off = ne_i32(e, c);
                let len = ne_u32(e, c + 4) as usize;
                let start = (c as isize + off as isize) as usize;
                if off >= 0 && start + len <= e.len() {
                    let raw = &e[start..start + len];
                    raw.iter().position(|&b| b == 0).map_or(raw, |n| &raw[..n])
                } else {
                    b""
                }
            }) {
                stat.name = name;
            }
            if let Some(v) = read_attr(entry, ret_common, ATTR_CMN_DEVID, &mut cur, 4, ne_i32) {
                stat.dev = v as u64;
            }
            if let Some(v) = read_attr(entry, ret_common, ATTR_CMN_OBJTYPE, &mut cur, 4, ne_u32) {
                stat.obj_type = match v {
                    VREG => ObjType::Reg,
                    VDIR => ObjType::Dir,
                    VLNK => ObjType::Link,
                    _ => ObjType::Other,
                };
            }
            if let Some((s, ns)) =
                read_attr(entry, ret_common, ATTR_CMN_MODTIME, &mut cur, 16, |e, c| {
                    (ne_i64(e, c), ne_i64(e, c + 8))
                })
            {
                (stat.mtime_s, stat.mtime_ns) = (s, ns);
            }
            if let Some((s, ns)) =
                read_attr(entry, ret_common, ATTR_CMN_CHGTIME, &mut cur, 16, |e, c| {
                    (ne_i64(e, c), ne_i64(e, c + 8))
                })
            {
                (stat.ctime_s, stat.ctime_ns) = (s, ns);
            }
            if let Some(v) = read_attr(entry, ret_common, ATTR_CMN_OWNERID, &mut cur, 4, ne_u32) {
                stat.uid = v;
            }
            if let Some(v) = read_attr(entry, ret_common, ATTR_CMN_GRPID, &mut cur, 4, ne_u32) {
                stat.gid = v;
            }
            if let Some(v) = read_attr(entry, ret_common, ATTR_CMN_ACCESSMASK, &mut cur, 4, ne_u32)
            {
                stat.mode_bits = v;
            }
            if let Some(v) = read_attr(entry, ret_common, ATTR_CMN_FILEID, &mut cur, 8, ne_u64) {
                stat.ino = v;
            }
            if let Some(v) = read_attr(entry, ret_file, ATTR_FILE_DATALENGTH, &mut cur, 8, ne_i64) {
                stat.size = v.max(0) as u64;
            } else if stat.obj_type == ObjType::Link
                && !stat.name.is_empty()
                && let Ok(meta) = fs::symlink_metadata(dir_path.join(OsStr::from_bytes(stat.name)))
            {
                // `ATTR_FILE_DATALENGTH` is only populated for regular files; fetch symlink length via lstat.
                stat.size = meta.size();
            }

            if !stat.name.is_empty() && stat.name != b"." && stat.name != b".." {
                f(stat);
            }
        }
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
        if parsed.entries.iter().any(has_special_index_flags) {
            return Ok(false);
        }

        let dir_index = build_dir_index(&parsed.entries);
        let dirs: Vec<&[u8]> = dir_index.files_by_dir.keys().copied().collect();
        let updates: Mutex<Vec<(usize, [u8; 40])>> =
            Mutex::new(Vec::with_capacity(parsed.entries.len()));
        let mismatch = std::sync::atomic::AtomicBool::new(false);

        parallel_slice(
            &dirs,
            worker_count(16),
            || (vec![0u8; 64 * 1024], Vec::<(usize, [u8; 40])>::new()),
            |&dir_rel, (buf, local_updates)| {
                if mismatch.load(std::sync::atomic::Ordering::Relaxed) {
                    return false;
                }
                let Some(expected_list) = dir_index.files_by_dir.get(dir_rel) else {
                    return true;
                };
                let full_dir = join_mount_rel(mount_point, dir_rel);
                let mut seen = 0usize;
                let mut failed = false;
                let res = for_each_dir_entry(&full_dir, buf, |d| {
                    if failed {
                        return;
                    }
                    let Some(entry) = lookup_sorted_entry(expected_list, d.name) else {
                        return;
                    };
                    // Verify type, size, and mtime still match the clean host index entry
                    // so a concurrent edit during seeding falls back to `git checkout`.
                    if !mode_matches_stat(entry.mode, &d)
                        || (d.size as u32) != entry.size
                        || (d.mtime_s as u32) != entry.mtime_s
                        || (d.mtime_ns as u32) != entry.mtime_ns
                    {
                        failed = true;
                        return;
                    }
                    seen += 1;
                    let mut stat_buf = [0u8; 40];
                    let fields = [
                        d.ctime_s as u32,
                        d.ctime_ns as u32,
                        d.mtime_s as u32,
                        d.mtime_ns as u32,
                        d.dev as u32,
                        d.ino as u32,
                        entry.mode,
                        d.uid,
                        d.gid,
                        d.size as u32,
                    ];
                    for (chunk, val) in stat_buf.as_chunks_mut::<4>().0.iter_mut().zip(fields) {
                        *chunk = val.to_be_bytes();
                    }
                    local_updates.push((entry.stat_offset, stat_buf));
                });
                if res.is_err() || failed || seen != expected_list.len() {
                    mismatch.store(true, std::sync::atomic::Ordering::Relaxed);
                    return false;
                }
                true
            },
            |(_, local_updates)| {
                if !local_updates.is_empty() {
                    updates.lock().unwrap().extend(local_updates);
                }
            },
        );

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
    inspect_workspace_fast_with_workers(
        mount_point,
        base_commit,
        base_tree_oid,
        None,
        strict,
        git_cmd_builder,
        worker_count(16),
    )
}

pub(crate) fn inspect_workspace_fast_with_workers(
    mount_point: &Path,
    base_commit: &str,
    base_tree_oid: Option<&str>,
    host_repo: Option<&Path>,
    strict: bool,
    git_cmd_builder: fn(&Path) -> Command,
    workers: usize,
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
    let visited_dirs: Mutex<HashSet<&[u8]>> =
        Mutex::new(HashSet::with_capacity(dir_index.files_by_dir.len()));
    let missing_tracked = Mutex::new(0usize);
    let dirty_candidates: Mutex<Vec<DirtyCandidate>> = Mutex::new(Vec::new());
    let untracked_candidates: Mutex<Vec<UntrackedCandidate>> = Mutex::new(Vec::new());

    struct WalkLocal<'a> {
        buf: Vec<u8>,
        child_buf: Vec<u8>,
        visited: Vec<&'a [u8]>,
        missing: usize,
        dirty: Vec<DirtyCandidate>,
        untracked: Vec<UntrackedCandidate>,
    }

    let workers = if dir_index.tracked_dirs.len() <= 8 {
        1
    } else {
        workers
    };
    parallel_bfs(
        workers,
        &b""[..],
        || WalkLocal {
            buf: vec![0u8; 64 * 1024],
            child_buf: Vec::with_capacity(256),
            visited: Vec::new(),
            missing: 0,
            dirty: Vec::new(),
            untracked: Vec::new(),
        },
        |dir_rel, local| {
            let full_dir = join_mount_rel(mount_point, dir_rel);
            let expected_files = dir_index.files_by_dir.get(dir_rel);
            let mut seen_count = 0usize;
            let mut new_subdirs = Vec::new();

            for_each_dir_entry(&full_dir, &mut local.buf, |d| {
                if dir_rel.is_empty() && d.name == b".git" {
                    return;
                }
                if let Some(entry) =
                    expected_files.and_then(|list| lookup_sorted_entry(list, d.name))
                {
                    seen_count += 1;
                    if entry.mode == 0o160000 {
                        // A gitlink must remain an empty directory (initialized submodules are
                        // checked via `count_initialized_submodules`). Replacing it with a file
                        // or symlink is a typechange (` T`), and inner files are untracked work.
                        if d.obj_type != ObjType::Dir || d.dev != mount_dev {
                            local.dirty.push(DirtyCandidate {
                                path: entry.path.to_vec(),
                                mode: entry.mode,
                                oid_hex: hex_encode(&entry.oid[..hash_len]),
                            });
                        } else {
                            local.untracked.push(UntrackedCandidate {
                                path: entry.path.to_vec(),
                                is_dir: true,
                            });
                        }
                        return;
                    }
                    if d.dev != mount_dev
                        || !stat_matches_index_entry(&d, entry, index_mtime, strict)
                    {
                        local.dirty.push(DirtyCandidate {
                            path: entry.path.to_vec(),
                            mode: entry.mode,
                            oid_hex: hex_encode(&entry.oid[..hash_len]),
                        });
                    }
                    return;
                }
                if dir_rel.is_empty() && ROOT_EXCLUDED_NAMES.contains(&d.name) {
                    return;
                }

                local.child_buf.clear();
                if !dir_rel.is_empty() {
                    local.child_buf.extend_from_slice(dir_rel);
                    local.child_buf.push(b'/');
                }
                local.child_buf.extend_from_slice(d.name);

                if d.obj_type == ObjType::Dir
                    && let Some(&tracked_slice) =
                        dir_index.tracked_dirs.get(local.child_buf.as_slice())
                {
                    if d.dev != mount_dev {
                        local.untracked.push(UntrackedCandidate {
                            path: local.child_buf.clone(),
                            is_dir: true,
                        });
                    } else {
                        new_subdirs.push(tracked_slice);
                    }
                } else {
                    local.untracked.push(UntrackedCandidate {
                        path: local.child_buf.clone(),
                        is_dir: d.obj_type == ObjType::Dir,
                    });
                }
            })
            .map_err(|err| {
                BayouError::Git(format!(
                    "cannot inspect directory '{}': {err}",
                    full_dir.display()
                ))
            })?;

            if expected_files.is_some() {
                local.visited.push(dir_rel);
            }
            if let Some(expected_list) = expected_files
                && seen_count < expected_list.len()
            {
                local.missing += expected_list.len() - seen_count;
            }
            Ok(new_subdirs)
        },
        |local| {
            if !local.visited.is_empty() {
                visited_dirs.lock().unwrap().extend(local.visited);
            }
            if local.missing > 0 {
                *missing_tracked.lock().unwrap() += local.missing;
            }
            if !local.dirty.is_empty() {
                dirty_candidates.lock().unwrap().extend(local.dirty);
            }
            if !local.untracked.is_empty() {
                untracked_candidates.lock().unwrap().extend(local.untracked);
            }
        },
    )?;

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
        dirty_files += verify_dirty_candidates(mount_point, &candidates, strict, git_cmd_builder)?;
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
        host_repo,
        git_cmd_builder,
    )?;

    let initialized_submodules =
        count_initialized_submodules(mount_point, &git_dir, &gitlink_paths, git_cmd_builder)?;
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

fn mode_matches_stat(mode: u32, d: &DirEntryStat) -> bool {
    match mode {
        0o100644 => d.obj_type == ObjType::Reg && (d.mode_bits & 0o111) == 0,
        0o100755 => d.obj_type == ObjType::Reg && (d.mode_bits & 0o111) != 0,
        0o120000 => d.obj_type == ObjType::Link,
        _ => false,
    }
}

fn stat_matches_index_entry(
    d: &DirEntryStat,
    entry: &IndexEntry,
    index_mtime: (i64, i64),
    strict: bool,
) -> bool {
    if !mode_matches_stat(entry.mode, d)
        || (d.size as u32) != entry.size
        || (d.ino as u32) != entry.ino
        || (d.mtime_s as u32) != entry.mtime_s
        || (d.mtime_ns as u32) != entry.mtime_ns
    {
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

/// Verify whether a worktree path matches the expected Git index mode and blob/symlink OID.
pub fn entry_matches_worktree(
    mount_point: &Path,
    path_bytes: &[u8],
    mode: u32,
    oid_hex: &str,
    git_cmd_builder: fn(&Path) -> Command,
) -> bool {
    let rel = PathBuf::from(OsString::from_vec(path_bytes.to_vec()));
    let full = mount_point.join(&rel);
    let Ok(meta) = fs::symlink_metadata(&full) else {
        return false;
    };
    match mode {
        0o120000 => {
            meta.file_type().is_symlink()
                && fs::read_link(&full).is_ok_and(|target| {
                    git_cmd_builder(mount_point)
                        .args(["cat-file", "blob", oid_hex])
                        .output()
                        .ok()
                        .filter(|o| o.status.success())
                        .is_some_and(|o| target.as_os_str().as_bytes() == o.stdout.as_slice())
                })
        }
        0o100644 | 0o100755 => {
            let want_exec = mode == 0o100755;
            let is_exec = (meta.permissions().mode() & 0o111) != 0;
            meta.file_type().is_file()
                && want_exec == is_exec
                && git_cmd_builder(mount_point)
                    .args(["hash-object", "--path"])
                    .arg(&rel)
                    .arg("--")
                    .arg(&full)
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .is_some_and(|o| {
                        let s = o.stdout.strip_suffix(b"\n").unwrap_or(&o.stdout);
                        String::from_utf8_lossy(s) == oid_hex
                    })
        }
        _ => false,
    }
}

// Bound argv bytes including argument pointers. Keep room for the environment
// and fall back to individual checks if Git cannot process a batch.
fn hash_batches(candidates: &[DirtyCandidate]) -> Vec<&[DirtyCandidate]> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut bytes = 0;
    for (i, c) in candidates.iter().enumerate() {
        let size = c.path.len() + 1 + std::mem::size_of::<usize>();
        if i > start && bytes + size > 64 * 1024 {
            batches.push(&candidates[start..i]);
            start = i;
            bytes = 0;
        }
        bytes += size;
    }
    if start < candidates.len() {
        batches.push(&candidates[start..]);
    }
    batches
}

fn verify_dirty_candidates(
    mount_point: &Path,
    candidates: &[DirtyCandidate],
    strict: bool,
    git_cmd_builder: fn(&Path) -> Command,
) -> Result<usize> {
    let is_dirty = |c: &DirtyCandidate| {
        !entry_matches_worktree(mount_point, &c.path, c.mode, &c.oid_hex, git_cmd_builder)
    };
    if candidates.len() <= 4 {
        return Ok(candidates.iter().filter(|c| is_dirty(c)).count());
    }
    // Keep strict pre-burn checks independent. For listings a timestamp-only
    // rewrite can invalidate thousands of entries, so hash regular files together.
    let batches = if strict {
        candidates.chunks(1).collect()
    } else {
        hash_batches(candidates)
    };
    let dirty_total = std::sync::atomic::AtomicUsize::new(0);
    parallel_slice(
        &batches,
        worker_count(if strict { 8 } else { 4 }).min(batches.len()),
        || 0usize,
        |batch, local| {
            if let [c] = *batch {
                *local += usize::from(is_dirty(c));
                return true;
            }
            let mut regular = Vec::new();
            for c in *batch {
                let full = join_mount_rel(mount_point, &c.path);
                let can_batch = matches!(c.mode, 0o100644 | 0o100755)
                    && fs::symlink_metadata(full).is_ok_and(|m| {
                        m.is_file() && ((m.mode() & 0o111 != 0) == (c.mode == 0o100755))
                    });
                if can_batch {
                    regular.push(c);
                } else if is_dirty(c) {
                    *local += 1;
                }
            }
            if !regular.is_empty() {
                *local += count_changed_blobs(mount_point, &regular, git_cmd_builder)
                    .unwrap_or_else(|| regular.iter().filter(|c| is_dirty(c)).count());
            }
            true
        },
        |local| {
            dirty_total.fetch_add(local, std::sync::atomic::Ordering::Relaxed);
        },
    );
    Ok(dirty_total.into_inner())
}

// Git applies the attributes and clean filters for each path. A failed filter,
// vanished file or partial response must trigger the per-path fallback.
fn count_changed_blobs(
    mount_point: &Path,
    regular: &[&DirtyCandidate],
    git_cmd_builder: fn(&Path) -> Command,
) -> Option<usize> {
    let output = git_cmd_builder(mount_point)
        .args(["hash-object", "--"])
        .args(regular.iter().map(|c| OsStr::from_bytes(&c.path)))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut hashes = output.stdout.strip_suffix(b"\n")?.split(|b| *b == b'\n');
    let mut dirty = 0;
    for c in regular {
        dirty += usize::from(hashes.next()? != c.oid_hex.as_bytes());
    }
    hashes.next().is_none().then_some(dirty)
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

fn run_git_stdout(
    mount_point: &Path,
    args: &[&str],
    git_cmd_builder: fn(&Path) -> Command,
) -> Result<Vec<u8>> {
    run_git_with_input(mount_point, args, git_cmd_builder, &[])
}

fn run_git_with_input(
    mount_point: &Path,
    args: &[&str],
    git_cmd_builder: fn(&Path) -> Command,
    input: &[u8],
) -> Result<Vec<u8>> {
    let mut cmd = git_cmd_builder(mount_point);
    cmd.env("GIT_OPTIONAL_LOCKS", "0").args(args);
    let out = if input.is_empty() {
        cmd.output()?
    } else {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().unwrap();
        std::thread::scope(|scope| -> io::Result<_> {
            let writer = scope.spawn(move || stdin.write_all(input));
            let output = child.wait_with_output()?;
            let written = writer.join().unwrap();
            if output.status.success() {
                written?;
            }
            Ok(output)
        })?
    };
    if !out.status.success() {
        return Err(BayouError::CommandFailed {
            cmd: format!("git {}", args.join(" ")),
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().into(),
        });
    }
    Ok(out.stdout)
}

fn resolve_head_tree(
    mount_point: &Path,
    git_cmd_builder: fn(&Path) -> Command,
) -> Result<Option<String>> {
    Ok(run_git_stdout(
        mount_point,
        &["rev-parse", "--verify", "HEAD^{tree}"],
        git_cmd_builder,
    )
    .ok()
    .map(|out| {
        let s = out.strip_suffix(b"\n").unwrap_or(&out);
        String::from_utf8_lossy(s).into_owned()
    }))
}

fn count_staged_diffs(mount_point: &Path, git_cmd_builder: fn(&Path) -> Command) -> Result<usize> {
    let stdout = run_git_stdout(
        mount_point,
        &["diff-index", "--cached", "--name-only", "-z", "HEAD"],
        git_cmd_builder,
    )?;
    Ok(stdout.split(|&b| b == 0).filter(|e| !e.is_empty()).count())
}

fn resolve_ref_text(git_dir: &Path, raw: &str, depth: usize) -> Option<String> {
    let trimmed = raw.trim();
    if is_hex_oid(trimmed) {
        Some(trimmed.to_string())
    } else {
        trimmed
            .strip_prefix("ref:")
            .and_then(|sym| resolve_ref_file(git_dir, sym.trim(), depth))
    }
}

fn read_head_fast(git_dir: &Path) -> Option<(String, Option<String>)> {
    let raw = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let sha = resolve_ref_text(git_dir, &raw, 8)?;
    let branch = raw
        .trim()
        .strip_prefix("ref:")
        .and_then(|t| t.trim().strip_prefix("refs/heads/"))
        .map(str::to_owned);
    Some((sha, branch))
}

fn for_each_packed_ref(git_dir: &Path, mut f: impl FnMut(&str, &str)) -> bool {
    let packed = match fs::read_to_string(git_dir.join("packed-refs")) {
        Ok(packed) => packed,
        Err(err) => return err.kind() == io::ErrorKind::NotFound,
    };
    for line in packed.lines() {
        if !line.starts_with(['#', '^'])
            && let Some((oid, name)) = line.split_once(' ')
            && is_hex_oid(oid)
        {
            f(name, oid);
        }
    }
    true
}

fn resolve_ref_file(git_dir: &Path, ref_name: &str, depth: usize) -> Option<String> {
    if depth == 0 {
        return None;
    }
    if let Ok(raw) = fs::read_to_string(git_dir.join(ref_name))
        && let Some(oid) = resolve_ref_text(git_dir, &raw, depth - 1)
    {
        return Some(oid);
    }
    let mut found = None;
    for_each_packed_ref(git_dir, |name, oid| {
        if name == ref_name {
            found = Some(oid.to_string());
        }
    });
    found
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
    // Packed refs first (loose refs override packed refs).
    let mut saw_unparseable_user_ref = !for_each_packed_ref(git_dir, |name, oid| {
        refs.insert(name.to_string(), oid.to_string());
    });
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
            *saw_unparseable_user_ref = true;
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
            let resolved = fs::read_to_string(&path)
                .ok()
                .and_then(|raw| resolve_ref_text(git_dir, &raw, 8));
            if let Some(oid) = resolved {
                out.insert(full_ref, oid);
            } else if !is_ignored_bookkeeping_ref(&full_ref) {
                *saw_unparseable_user_ref = true;
            }
        }
    }
}

pub(crate) const BASE_TAGS: &str = "info/bayou-base-tags";

pub(crate) fn list_tags(repo: &Path, git_cmd_builder: fn(&Path) -> Command) -> Result<Vec<u8>> {
    run_git_stdout(
        repo,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/tags/",
        ],
        git_cmd_builder,
    )
}

// Keep names as bytes and compare the actual ref OID, so editing an annotated tag
// is still local work even if it peels to the same commit.
fn tag_refs(bytes: &[u8]) -> impl Iterator<Item = (&[u8], &str)> {
    bytes.split(|&b| b == b'\n').filter_map(|line| {
        let mut fields = line.splitn(2, |&b| b == b' ');
        let oid = std::str::from_utf8(fields.next()?).ok()?;
        let name = fields.next()?;
        is_hex_oid(oid).then_some((name, oid))
    })
}

fn base_tags(git_dir: &Path, git_cmd_builder: fn(&Path) -> Command) -> Result<Vec<u8>> {
    match fs::read(git_dir.join(BASE_TAGS)) {
        Err(err) if err.kind() == io::ErrorKind::NotADirectory => return Ok(Vec::new()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        result => return Ok(result?),
    }
    // Older workspaces have just the absolute host objects path written by
    // initialize_git_dir. With no identifiable host, treat every tag as local.
    if let Ok(raw) = fs::read(git_dir.join("objects/info/alternates")) {
        let path = Path::new(OsStr::from_bytes(raw.strip_suffix(b"\n").unwrap_or(&raw)));
        if path.is_absolute()
            && path.ends_with("objects")
            && let Some(host) = path.parent()
            && host != git_dir
            && host.join("HEAD").is_file()
        {
            return list_tags(host, git_cmd_builder);
        }
    }
    Ok(Vec::new())
}

#[derive(Default)]
pub(crate) struct WorkspaceTags {
    pub local: usize,
    inherited: HashSet<String>,
}

impl WorkspaceTags {
    pub fn read(
        mount_point: &Path,
        host_repo: Option<&Path>,
        git_cmd_builder: fn(&Path) -> Command,
    ) -> Result<Self> {
        let refs = list_tags(mount_point, git_cmd_builder)?;
        Self::classify(
            &mount_point.join(".git"),
            tag_refs(&refs),
            host_repo,
            git_cmd_builder,
        )
    }

    fn classify<'a>(
        git_dir: &Path,
        tags: impl Iterator<Item = (&'a [u8], &'a str)>,
        host_repo: Option<&Path>,
        git_cmd_builder: fn(&Path) -> Command,
    ) -> Result<Self> {
        let mut tags = tags.peekable();
        let mut result = Self::default();
        if tags.peek().is_none() {
            return Ok(result);
        }
        let snapshot = base_tags(git_dir, git_cmd_builder)?;
        let base: HashMap<_, _> = tag_refs(&snapshot).collect();
        let mut unmatched = Vec::new();
        for (name, oid) in tags {
            if let Some(&original) = base.get(name) {
                // Even if a tag moved, its original history is still covered.
                result.inherited.insert(original.to_owned());
                if oid == original {
                    continue;
                }
            }
            unmatched.push((name, oid));
        }
        // Only query the host when a workspace fetched tags after its creation.
        if !unmatched.is_empty()
            && let Some(host) = host_repo
        {
            let current = list_tags(host, git_cmd_builder)?;
            let current: HashMap<_, _> = tag_refs(&current).collect();
            for (name, oid) in unmatched {
                if current.get(name) == Some(&oid) {
                    result.inherited.insert(oid.to_owned());
                } else {
                    result.local += 1;
                }
            }
        } else {
            result.local = unmatched.len();
        }
        Ok(result)
    }

    // Thousands of tags can exceed ARG_MAX. Send negative revisions via stdin.
    fn exclusions(&self) -> Vec<u8> {
        let mut input = Vec::new();
        for oid in &self.inherited {
            input.push(b'^');
            input.extend_from_slice(oid.as_bytes());
            input.push(b'\n');
        }
        input
    }

    pub fn count_unpushed(
        &self,
        mount: &Path,
        base: &str,
        host_repo: Option<&Path>,
        git: fn(&Path) -> Command,
    ) -> Result<(usize, usize)> {
        let mut input = self.exclusions();
        // The host may have fetched or pushed a branch since this workspace was created.
        if let Some(host) = host_repo {
            input.extend(run_git_stdout(
                host,
                &["for-each-ref", "--format=^%(objectname)", "refs/remotes/"],
                git,
            )?);
        }
        let count = |exclude_head| rev_list(mount, base, exclude_head, git, &input);
        let ahead = count(false)?;
        Ok((ahead, if ahead == 0 { 0 } else { count(true)? }))
    }
}

fn inspect_refs_fast(
    mount_point: &Path,
    git_dir: &Path,
    head_sha: &str,
    base_commit: &str,
    host_repo: Option<&Path>,
    git_cmd_builder: fn(&Path) -> Command,
) -> Result<(usize, usize, usize, usize)> {
    let (all_refs, saw_unparseable_user_ref) = collect_all_refs(git_dir);

    let stash_count = if all_refs.contains_key("refs/stash") {
        run_git_stdout(
            mount_point,
            &["rev-list", "--walk-reflogs", "--count", "refs/stash"],
            git_cmd_builder,
        )
        .ok()
        .and_then(|out| {
            String::from_utf8_lossy(out.strip_suffix(b"\n").unwrap_or(&out))
                .parse::<usize>()
                .ok()
        })
        .unwrap_or(1)
        .max(1)
    } else {
        0
    };

    let tags = if saw_unparseable_user_ref {
        WorkspaceTags::read(mount_point, host_repo, git_cmd_builder)?
    } else {
        let refs = all_refs
            .iter()
            .filter(|(name, _)| name.starts_with("refs/tags/"))
            .map(|(name, oid)| (name.as_bytes(), oid.as_str()));
        WorkspaceTags::classify(git_dir, refs, host_repo, git_cmd_builder)?
    };

    let mut covered_oids: HashSet<&str> = HashSet::new();
    covered_oids.insert(base_commit);
    covered_oids.extend(tags.inherited.iter().map(String::as_str));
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
        return Ok((0, 0, stash_count, tags.local));
    }

    let (ahead, outside) =
        tags.count_unpushed(mount_point, base_commit, host_repo, git_cmd_builder)?;
    Ok((ahead, outside, stash_count, tags.local))
}

pub fn rev_list_count_unpushed(
    mount_point: &Path,
    base_commit: &str,
    exclude_head: bool,
    git_cmd_builder: fn(&Path) -> Command,
) -> Result<usize> {
    let input = WorkspaceTags::read(mount_point, None, git_cmd_builder)?.exclusions();
    rev_list(
        mount_point,
        base_commit,
        exclude_head,
        git_cmd_builder,
        &input,
    )
}

fn rev_list(
    mount_point: &Path,
    base_commit: &str,
    exclude_head: bool,
    git_cmd_builder: fn(&Path) -> Command,
    exclusions: &[u8],
) -> Result<usize> {
    let mut args: Vec<String> = vec!["rev-list".into(), "--count".into()];
    if !exclude_head {
        args.push("HEAD".into());
    }
    args.extend(IGNORED_EXACT_REFS.iter().map(|r| format!("--exclude={r}")));
    args.extend(
        IGNORED_REF_PREFIXES
            .iter()
            .map(|p| format!("--exclude={p}*")),
    );
    args.extend(["--all".into(), "--not".into()]);
    if exclude_head {
        args.push("HEAD".into());
    }
    args.extend([base_commit.into(), "--remotes".into()]);
    if !exclusions.is_empty() {
        args.push("--stdin".into());
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let stdout = run_git_with_input(mount_point, &arg_refs, git_cmd_builder, exclusions)?;
    let text = String::from_utf8_lossy(stdout.strip_suffix(b"\n").unwrap_or(&stdout));
    text.parse()
        .map_err(|error| BayouError::Git(format!("invalid commit count: {error}")))
}

/// Count initialized submodules and populated embedded Git repositories (`160000` gitlinks with
/// their own inner `.git` directory/file) inside a workspace.
pub fn count_initialized_submodules(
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
        let stdout = run_git_stdout(
            mount_point,
            &["submodule", "status", "--recursive"],
            git_cmd_builder,
        )?;
        let active = String::from_utf8_lossy(&stdout)
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('-'))
            .count();
        count = count.max(active);
    }
    let populated_gitlinks = gitlink_paths
        .iter()
        .filter(|raw| {
            mount_point
                .join(Path::new(OsStr::from_bytes(raw)))
                .join(".git")
                .exists()
        })
        .count();
    Ok(count.max(populated_gitlinks))
}

/// Detect any in-progress Git sequencer/rebase/merge/cherry-pick/revert/bisect operation.
pub fn has_in_progress_git_operation(git_dir: &Path) -> bool {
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

/// Count linked Git worktrees registered under `.git/worktrees/*`.
pub fn count_linked_worktrees(git_dir: &Path) -> Result<usize> {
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
    fn batched_hashing_keeps_filters_modes_and_unusual_paths() {
        use std::os::unix::fs::symlink;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COMMANDS: AtomicUsize = AtomicUsize::new(0);
        fn git(dir: &Path) -> Command {
            let mut cmd = Command::new("git");
            cmd.arg("-C")
                .arg(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1");
            cmd
        }
        fn counted_git(dir: &Path) -> Command {
            COMMANDS.fetch_add(1, Ordering::Relaxed);
            git(dir)
        }
        for format in ["sha1", "sha256"] {
            let tmp = tempfile::TempDir::new().unwrap();
            let root = tmp.path();
            let run = |args: &[&str]| {
                let out = git(root).args(args).output().unwrap();
                assert!(out.status.success(), "{:?}: {:?}", args, out);
            };
            run(&["init", &format!("--object-format={format}")]);
            run(&["config", "filter.upper.clean", "tr a-z A-Z"]);
            fs::write(
                root.join(".gitattributes"),
                "*.txt text eol=lf\n*.filtered filter=upper\n",
            )
            .unwrap();
            for i in 0..70 {
                fs::write(root.join(format!("file-{i}.txt")), "clean\n").unwrap();
            }
            for name in [
                b"space name".as_slice(),
                b"line\nbreak",
                b"quote\"name",
                b"-option",
                b":colon",
            ] {
                fs::write(root.join(OsStr::from_bytes(name)), "clean\n").unwrap();
            }
            // APFS rejects invalid UTF-8 filenames; exercise byte paths on other filesystems.
            #[cfg(not(target_os = "macos"))]
            fs::write(root.join(OsStr::from_bytes(b"non-utf8-\xff")), "clean\n").unwrap();
            fs::write(root.join("value.filtered"), "lowercase\n").unwrap();
            symlink("file-0.txt", root.join("link")).unwrap();
            run(&["add", "."]);
            let bytes = fs::read(root.join(".git/index")).unwrap();
            let index = parse_git_index(&bytes, if format == "sha256" { 32 } else { 20 }).unwrap();
            let candidates: Vec<_> = index
                .entries
                .iter()
                .map(|e| DirtyCandidate {
                    path: e.path.to_vec(),
                    mode: e.mode,
                    oid_hex: hex_encode(&e.oid[..index.hash_len]),
                })
                .collect();
            fs::write(root.join("file-0.txt"), "changed\n").unwrap();
            fs::set_permissions(root.join("file-1.txt"), fs::Permissions::from_mode(0o755))
                .unwrap();
            fs::remove_file(root.join("file-2.txt")).unwrap();
            fs::write(root.join("file-3.txt"), "clean\r\n").unwrap();
            fs::remove_file(root.join("link")).unwrap();
            symlink("file-1.txt", root.join("link")).unwrap();
            COMMANDS.store(0, Ordering::Relaxed);
            assert_eq!(
                verify_dirty_candidates(root, &candidates, false, counted_git).unwrap(),
                4
            );
            assert!(
                COMMANDS.load(Ordering::Relaxed) <= 8,
                "content checks must be batched"
            );
            assert_eq!(
                verify_dirty_candidates(root, &candidates, true, git).unwrap(),
                4
            );
            run(&["config", "filter.upper.required", "true"]);
            run(&["config", "filter.upper.clean", "false"]);
            assert_eq!(
                verify_dirty_candidates(root, &candidates, false, git).unwrap(),
                5
            );
        }
    }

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
