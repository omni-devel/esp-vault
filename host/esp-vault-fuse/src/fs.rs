use esp_vault_core::protocol::{CHUNK_SIZE, READ_BATCH_CHUNKS, WRITE_BATCH_CHUNKS};
use esp_vault_core::{VaultClient, VaultEntry, VaultError};
use fuser::{
    FileAttr, FileType, Filesystem, KernelConfig, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request,
    TimeOrNow, FUSE_ROOT_ID,
};
use libc::{EACCES, EEXIST, EINVAL, EIO, ENOENT, ENOTDIR, ENOTEMPTY};
use parking_lot::{Condvar, Mutex, MutexGuard};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use zeroize::Zeroize;

const TTL: Duration = Duration::from_secs(10);


/// Number of metadata operations (mkdir/unlink/rename/setattr/index reload) currently waiting
/// for the single shared UART link. Bulk transfers yield to them so the (single-threaded)
/// FUSE event loop is never stuck behind a long file copy and the desktop never freezes.
static META_PENDING: AtomicUsize = AtomicUsize::new(0);

/// Monotonic counter bumped on every real/virtual file I/O operation served by
/// any mounted volume. The daemon/GUI compares it between polls so even a very
/// short read/write always refreshes the session lock timer.
static GLOBAL_IO_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Active FUSE read/write streams across ALL mounted volumes. When >1, bulk reads
/// use smaller READ_CHUNKS batches so concurrent files and writes share the single
/// UART link fairly instead of one 64 KiB read batch starving everyone else.
static GLOBAL_ACTIVE_IO: AtomicUsize = AtomicUsize::new(0);

fn read_batch_size() -> usize {
    let active = GLOBAL_ACTIVE_IO.load(Ordering::Relaxed);
    if active > 3 {
        1
    } else if active > 1 {
        2
    } else {
        READ_BATCH_CHUNKS
    }
}

/// Applies `data` at byte offset `off` into a sorted list of non-overlapping
/// per-chunk patch ranges, splitting/overwriting old ranges as needed.
fn apply_overlay_ranges(ranges: &mut Vec<(usize, Vec<u8>)>, off: usize, data: &[u8]) {
    if data.is_empty() { return; }
    let new_start = off;
    let new_end = off + data.len();
    let mut out: Vec<(usize, Vec<u8>)> = Vec::new();
    for (s, mut b) in ranges.drain(..) {
        let e = s + b.len();
        if e <= new_start || s >= new_end {
            out.push((s, b));
        } else {
            if s < new_start { out.push((s, b[..new_start - s].to_vec())); }
            if e > new_end { out.push((new_end, b[new_end - s..].to_vec())); }
            b.zeroize();
        }
    }
    out.push((new_start, data.to_vec()));
    out.sort_by_key(|(s, _)| *s);
    let mut merged: Vec<(usize, Vec<u8>)> = Vec::new();
    for (s, mut b) in out {
        if let Some((ps, pb)) = merged.last_mut() {
            if *ps + pb.len() == s {
                pb.extend_from_slice(&b);
                b.zeroize();
                continue;
            }
        }
        merged.push((s, b));
    }
    *ranges = merged;
}

fn truncate_overlay_ranges(ranges: &mut Vec<(usize, Vec<u8>)>, max_len: usize) {
    let mut out: Vec<(usize, Vec<u8>)> = Vec::new();
    for (s, mut b) in ranges.drain(..) {
        if s >= max_len { b.zeroize(); continue; }
        let keep = (max_len - s).min(b.len());
        if keep < b.len() {
            for x in &mut b[keep..] { *x = 0; }
            b.truncate(keep);
        }
        if keep > 0 { out.push((s, b)); } else { b.zeroize(); }
    }
    *ranges = out;
}

const UNLOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_LOCKED_WAITERS: usize = 32;
const MAX_LOCKED_SPOOL_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LockedCallerPolicy {
    /// Interactive user process (CLI, Nautilus, SSH, VirtualBox, Monero, etc.):
    /// trigger unlock prompt and freeze asynchronously until unlock or cancel.
    FreezeAndPrompt,
    /// Desktop compositor / shell (e.g. gnome-shell saving a screenshot into ~/Pictures):
    /// trigger unlock prompt if a display is ready, but fail fast so the compositor
    /// never freezes (otherwise the user cannot see or type into the unlock dialog!).
    FailFastWithPrompt,
    /// Background desktop/session/login daemon, volume monitor, portal, indexer, or self:
    /// fail fast silently without popping up dialogs or blocking login.
    FailFastSilent,
}

/// Classifies a FUSE caller PID so interactive user apps freeze cleanly until unlock
/// while compositors, login/session daemons, volume monitors, and indexers NEVER hang.
fn classify_locked_caller(pid: u32) -> LockedCallerPolicy {
    if pid == 0 {
        return LockedCallerPolicy::FailFastSilent;
    }
    let Ok(comm_raw) = std::fs::read_to_string(format!("/proc/{}/comm", pid)) else {
        return LockedCallerPolicy::FailFastSilent;
    };
    let c = comm_raw.trim();

    // Compositors & window managers: never block them, or the unlock prompt cannot be drawn/focused.
    if matches!(
        c,
        "gnome-shell"
            | "mutter"
            | "kwin"
            | "kwin_wayland"
            | "kwin_x11"
            | "plasmashell"
            | "sway"
            | "hyprland"
            | "Hyprland"
            | "wayfire"
            | "river"
            | "niri"
            | "i3"
            | "xfwm4"
            | "cinnamon"
            | "labwc"
            | "weston"
    ) {
        return LockedCallerPolicy::FailFastWithPrompt;
    }

    // Login/session infrastructure, volume monitors, portals, thumbnailers, indexers, and self.
    // Note: Linux `/proc/<pid>/comm` is truncated to 15 chars.
    if c.starts_with("esp-vault")
        || c.starts_with("systemd")
        || c.starts_with("dbus-")
        || c.starts_with("gnome-session")
        || c.starts_with("mate-session")
        || c.starts_with("gsd-")
        || c.starts_with("gvfs")
        || c.starts_with("xdg-desktop-por")
        || c.starts_with("xdg-document-po")
        || c.starts_with("xdg-permission-")
        || c.starts_with("xdg-user-dirs")
        || c.starts_with("localsearch")
        || c.starts_with("tracker")
        || c.starts_with("baloo")
        || c.starts_with("gnome-keyring")
        || c.starts_with("at-spi")
        || c.starts_with("evolution-")
        || c.starts_with("gdk-pixbuf-thum")
        || c.starts_with("ffmpegthumbnail")
        || c.starts_with("evince-thumbnai")
        || matches!(
            c,
            "Xwayland"
                | "Xorg"
                | "gdm"
                | "gdm3"
                | "gdm-wayland-ses"
                | "gdm-x-session"
                | "sddm"
                | "lightdm"
                | "bwrap"
                | "glycin"
                | "glycin-image-rs"
                | "tumblerd"
                | "updatedb"
                | "plocate"
                | "mlocate"
                | "pipewire"
                | "wireplumber"
                | "pulseaudio"
                | "goa-daemon"
                | "upowerd"
                | "udisksd"
                | "polkitd"
                | "colord"
                | "rtkit-daemon"
        )
    {
        return LockedCallerPolicy::FailFastSilent;
    }

    LockedCallerPolicy::FreezeAndPrompt
}

/// Desktop indexers (GNOME LocalSearch/Tracker) must not read decrypted vault
/// contents: besides leaking plaintext into their index, they would saturate
/// the UART with background scans. Deny their open/read/readdir cheaply.
fn is_background_indexer(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if let Ok(comm) = std::fs::read_to_string(format!("/proc/{}/comm", pid)) {
        let c = comm.trim();
        return c.starts_with("localsearch") || c.starts_with("tracker");
    }
    false
}

/// Locks the UART client for a bulk chunk transfer, politely yielding while any
/// latency-critical metadata operation is waiting (bounded to 400 ms).
fn lock_bulk(client: &Arc<Mutex<VaultClient>>) -> MutexGuard<'_, VaultClient> {
    let start = Instant::now();
    while META_PENDING.load(Ordering::Acquire) > 0 && start.elapsed() < Duration::from_millis(400)
    {
        std::thread::sleep(Duration::from_micros(500));
    }
    client.lock()
}

/// Locks the UART client for a latency-critical metadata operation (gets the link
/// right after the in-flight chunk instead of waiting behind the whole transfer).
fn lock_meta(client: &Arc<Mutex<VaultClient>>) -> MutexGuard<'_, VaultClient> {
    META_PENDING.fetch_add(1, Ordering::AcqRel);
    let g = client.lock();
    META_PENDING.fetch_sub(1, Ordering::AcqRel);
    g
}

/// Reads a whole file chunk-by-chunk, releasing the UART lock (fairly) between chunks
/// so concurrent directory browsing and other I/O interleave instead of stalling.
fn read_file_chunked(
    client: &Arc<Mutex<VaultClient>>,
    file_id: u32,
) -> Result<Vec<u8>, VaultError> {
    let mut data = Vec::new();
    let mut chunk_idx = 0u32;
    loop {
        let batch = read_batch_size();
        let res = {
            let mut c = lock_bulk(client);
            let r = c.read_chunks(file_id, chunk_idx, batch);
            MutexGuard::unlock_fair(c);
            r
        };
        let chunks = res?;
        if chunks.is_empty() {
            break;
        }
        let mut is_last = false;
        let mut got = 0u32;
        for (chunk, _total, last) in chunks {
            data.extend_from_slice(&chunk);
            got += 1;
            if last {
                is_last = true;
                break;
            }
        }
        if is_last {
            break;
        }
        chunk_idx = chunk_idx.wrapping_add(got.max(1));
    }
    Ok(data)
}

/// Writes a whole file chunk-by-chunk (begin/chunks/end), releasing the UART lock between
/// chunks. The caller must already hold the shared `write_gate`.
fn write_file_chunked(
    client: &Arc<Mutex<VaultClient>>,
    path: &str,
    mode: u32,
    mtime: u64,
    data: &[u8],
) -> Result<u32, VaultError> {
    let file_id = {
        let mut c = lock_bulk(client);
        let r = c.write_begin(path, mode, mtime);
        MutexGuard::unlock_fair(c);
        r?
    };
    let abort = |file_id: u32| {
        let mut c = lock_bulk(client);
        let r = c.write_abort(file_id);
        MutexGuard::unlock_fair(c);
        let _ = r;
    };
    for (batch_idx, batch) in data.chunks(CHUNK_SIZE * WRITE_BATCH_CHUNKS).enumerate() {
        let chunk_idx = (batch_idx * WRITE_BATCH_CHUNKS) as u32;
        let mut c = lock_bulk(client);
        let r = c.write_chunks(file_id, chunk_idx, batch);
        MutexGuard::unlock_fair(c);
        if let Err(e) = r {
            abort(file_id);
            return Err(e);
        }
    }
    let mut c = lock_bulk(client);
    let r = c.write_end(file_id, data.len() as u32);
    MutexGuard::unlock_fair(c);
    if let Err(e) = r {
        abort(file_id);
        return Err(e);
    }
    Ok(file_id)
}

/// Serializes device-side rewrites across all mounted volumes (ESP32 has one
/// global rewrite session), without holding the UART lock between bounded steps.
static REWRITE_GATE: StdMutex<()> = StdMutex::new(());

/// Runs a device-side EVF1 rekey/rewrite. On firmware with CAP_REWRITE_STEP
/// (v2.3.1+) every frame is bounded to a few chunks and the UART lock is released
/// between frames, so concurrent reads, writes and heartbeats interleave freely and
/// the device never stalls long enough to trip the host-link timeout. Older firmware
/// falls back to the legacy blocking single-call rewrite under `write_gate`.
fn execute_rewrite(
    client: &Arc<Mutex<VaultClient>>,
    write_gate: &Arc<StdMutex<()>>,
    control: &Arc<VaultFsControl>,
    file_id: u32,
    new_size: u32,
    mode: u32,
    mtime: u64,
    patches: &[(u32, usize, Vec<u8>)],
) -> Result<(), VaultError> {
    let stepped = {
        let c = client.lock();
        c.supports_rewrite_step()
    };
    if !stepped {
        let _gate = write_gate.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = lock_bulk(client);
        let r = c.rewrite_file(file_id, new_size, mode, mtime, patches);
        MutexGuard::unlock_fair(c);
        return r;
    }

    let _rewrite_gate = REWRITE_GATE.lock().unwrap_or_else(|e| e.into_inner());
    let total_chunks = ((new_size as usize) + CHUNK_SIZE - 1) / CHUNK_SIZE;
    let mut next_chunk = 0u32;
    // Batch device-side copies when we are the only active I/O stream (fewer UART/USB
    // roundtrips -> much faster VDI rewrites), but drop to 1 chunk per step as soon as
    // another reader/writer is active so they never wait long for the UART lock.
    let step_limit = |gap: usize| -> u16 {
        let max_step = if GLOBAL_ACTIVE_IO.load(Ordering::Relaxed) > 1 { 1 } else { 8 };
        (gap.max(1).min(max_step as usize)) as u16
    };
    let res: Result<(), VaultError> = (|| {
        {
            let mut c = lock_bulk(client);
            let r = c.rewrite_begin_file(file_id, new_size, mode, mtime);
            MutexGuard::unlock_fair(c);
            r?;
        }
        control.touch_io();

        for (i, (chunk_idx, offset, buf)) in patches.iter().enumerate() {
            let ci = *chunk_idx as usize;
            if ci >= total_chunks || *offset + buf.len() > CHUNK_SIZE || buf.is_empty() {
                return Err(VaultError::DeviceIo);
            }
            let chunk_len = if ci + 1 == total_chunks {
                new_size as usize - ci * CHUNK_SIZE
            } else {
                CHUNK_SIZE
            };
            if *offset + buf.len() > chunk_len {
                return Err(VaultError::DeviceIo);
            }
            while next_chunk < *chunk_idx {
                if !control.is_unlocked() {
                    return Err(VaultError::Locked);
                }
                let want = step_limit((*chunk_idx - next_chunk) as usize);
                let r = {
                    let mut c = lock_bulk(client);
                    let x = c.rewrite_copy_old(file_id, want);
                    MutexGuard::unlock_fair(c);
                    x
                };
                let got = r?;
                if got <= next_chunk {
                    return Err(VaultError::MalformedResponse(
                        "REWRITE_COPY did not advance".into(),
                    ));
                }
                next_chunk = got;
                control.touch_io();
            }
            let last_for_chunk = patches
                .get(i + 1)
                .map(|(next_idx, _, _)| *next_idx != *chunk_idx)
                .unwrap_or(true);
            if !control.is_unlocked() {
                return Err(VaultError::Locked);
            }
            let r = {
                let mut c = lock_bulk(client);
                let x = c.rewrite_patch_chunk(file_id, *chunk_idx, *offset, buf, last_for_chunk);
                MutexGuard::unlock_fair(c);
                x
            };
            r?;
            if last_for_chunk {
                next_chunk = *chunk_idx + 1;
            }
            control.touch_io();
        }

        let mut last_next = next_chunk;
        let mut stalled = 0u32;
        loop {
            if !control.is_unlocked() {
                return Err(VaultError::Locked);
            }
            let want = step_limit(8);
            let r = {
                let mut c = lock_bulk(client);
                let x = c.rewrite_end_step(file_id, want);
                MutexGuard::unlock_fair(c);
                x
            };
            let (done, next) = r?;
            control.touch_io();
            if done {
                break;
            }
            if next == last_next {
                stalled += 1;
                if stalled > 8 {
                    return Err(VaultError::DeviceIo);
                }
            } else {
                stalled = 0;
            }
            last_next = next;
        }
        Ok(())
    })();

    if res.is_err() && control.is_unlocked() {
        let mut c = lock_bulk(client);
        let _ = c.rewrite_abort_file(file_id);
        MutexGuard::unlock_fair(c);
    }
    res
}

/// Invoked when a locked mountpoint is accessed.
/// Returns `true` if a live graphical unlock prompt is visible (or already open),
/// or `false` if no graphical session is ready yet, prompt spawn failed, or cooldown is active.
pub type UnlockCallback = Arc<dyn Fn() -> bool + Send + Sync>;

/// RAII guard that marks an active FUSE read/write transfer so the daemon
/// never auto-locks the vault mid-transfer and automatically extends the session.
pub struct IoActivityGuard {
    control: Arc<VaultFsControl>,
}

impl Drop for IoActivityGuard {
    fn drop(&mut self) {
        self.control.touch_io();
        self.control.active_io.fetch_sub(1, Ordering::AcqRel);
        GLOBAL_ACTIVE_IO.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Shared lock & telemetry handle allowing lock-free `statfs`, blocking-until-unlock
/// on locked mountpoint access, I/O activity tracking, and instant lock/unlock transitions.
pub struct VaultFsControl {
    unlocked: AtomicBool,
    needs_wipe: AtomicBool,
    needs_spool_wipe: AtomicBool,
    needs_reload: AtomicBool,
    active_io: AtomicUsize,
    last_io_unix: AtomicU64,
    sd_total_bytes: AtomicU64,
    sd_used_bytes: AtomicU64,
    preloaded_entries: Mutex<Option<Vec<VaultEntry>>>,
    wait_gen: Mutex<u64>,
    wait_cv: Condvar,
}

impl VaultFsControl {
    pub fn new(initially_unlocked: bool) -> Self {
        Self {
            unlocked: AtomicBool::new(initially_unlocked),
            needs_wipe: AtomicBool::new(false),
            needs_spool_wipe: AtomicBool::new(false),
            needs_reload: AtomicBool::new(false),
            active_io: AtomicUsize::new(0),
            last_io_unix: AtomicU64::new(0),
            sd_total_bytes: AtomicU64::new(512 * 1024 * 1024),
            sd_used_bytes: AtomicU64::new(0),
            preloaded_entries: Mutex::new(None),
            wait_gen: Mutex::new(0),
            wait_cv: Condvar::new(),
        }
    }

    pub fn begin_io(self: &Arc<Self>) -> IoActivityGuard {
        self.active_io.fetch_add(1, Ordering::AcqRel);
        GLOBAL_ACTIVE_IO.fetch_add(1, Ordering::AcqRel);
        self.touch_io();
        IoActivityGuard {
            control: Arc::clone(self),
        }
    }

    pub fn touch_io(&self) {
        self.last_io_unix.store(now_unix(), Ordering::Relaxed);
        GLOBAL_IO_GENERATION.fetch_add(1, Ordering::AcqRel);
    }

    pub fn io_generation(&self) -> u64 {
        GLOBAL_IO_GENERATION.load(Ordering::Acquire)
    }

    pub fn is_io_active(&self) -> bool {
        self.active_io.load(Ordering::Acquire) > 0
    }

    pub fn last_io_unix(&self) -> u64 {
        self.last_io_unix.load(Ordering::Relaxed)
    }

    pub fn update_sd_usage(&self, total_bytes: u64, used_bytes: u64) {
        if total_bytes > 0 {
            self.sd_total_bytes.store(total_bytes, Ordering::Relaxed);
            self.sd_used_bytes.store(used_bytes, Ordering::Relaxed);
        }
    }

    pub fn preload_entries(&self, entries: Vec<VaultEntry>) {
        *self.preloaded_entries.lock() = Some(entries);
    }

    pub fn is_unlocked(&self) -> bool {
        self.unlocked.load(Ordering::Acquire)
    }

    pub fn set_unlocked(&self) {
        self.needs_wipe.store(false, Ordering::Release);
        self.needs_spool_wipe.store(false, Ordering::Release);
        self.needs_reload.store(true, Ordering::Release);
        self.unlocked.store(true, Ordering::Release);
        let mut g = self.wait_gen.lock();
        *g = g.wrapping_add(1);
        self.wait_cv.notify_all();
    }

    /// Wakes all frozen FUSE operations immediately (e.g., user cancelled password prompt
    /// or unplugged ESP32) so they return `EACCES` instead of hanging until timeout.
    pub fn cancel_waiters(&self) {
        self.needs_spool_wipe.store(true, Ordering::Release);
        let mut g = self.wait_gen.lock();
        *g = g.wrapping_add(1);
        self.wait_cv.notify_all();
    }

    pub fn set_locked(&self) {
        self.unlocked.store(false, Ordering::Release);
        self.needs_reload.store(false, Ordering::Release);
        *self.preloaded_entries.lock() = None;
        self.needs_wipe.store(true, Ordering::Release);
        self.needs_spool_wipe.store(true, Ordering::Release);
        self.cancel_waiters();
    }

    /// Captures the current waiter generation BEFORE invoking the unlock callback.
    pub fn wait_generation(&self) -> u64 {
        *self.wait_gen.lock()
    }

    /// Blocks the calling FUSE operation until the vault is unlocked, cancelled, or `timeout` elapses.
    pub fn wait_until_unlocked(&self, start_gen: u64, timeout: Duration) -> bool {
        if self.is_unlocked() {
            return true;
        }
        let deadline = Instant::now() + timeout;
        let mut g = self.wait_gen.lock();
        loop {
            if self.is_unlocked() {
                return true;
            }
            if *g != start_gen {
                // Cancelled (prompt closed without unlocking, or device disconnected)
                return false;
            }
            if self.wait_cv.wait_until(&mut g, deadline).timed_out() {
                return self.is_unlocked();
            }
        }
    }
}

struct Node {
    ino: u64,
    parent: u64,
    name: String,
    rel_path: String,
    device_id: Arc<AtomicU32>,
    is_dir: bool,
    mode: u32,
    size: u32,
    mtime: u64,
    data: Option<Vec<u8>>, // dirty/edited working buffer for new files (zeroized on Drop)
    dirty: bool,
    // Sparse plaintext chunk overlay for random writes to existing device files.
    // Each buffer is a full CHUNK_SIZE plaintext chunk (zero-padded); flushed via
    // device-side EVF1 rekey so unchanged chunks never cross the UART.
    overlay: BTreeMap<u32, Vec<(usize, Vec<u8>)>>,
    overlay_active: bool,
    overlay_base_size: u32,
}

impl Drop for Node {
    fn drop(&mut self) {
        if let Some(ref mut d) = self.data {
            d.zeroize();
        }
        for (_, ranges) in std::mem::take(&mut self.overlay) {
            for (_, mut buf) in ranges {
                buf.zeroize();
            }
        }
    }
}

enum WriteJob {
    Chunk {
        chunk_idx: u32,
        data: Vec<u8>,
        reply: Option<(ReplyWrite, u32)>,
    },
    Sync {
        reply: ReplyEmpty,
    },
    FinishSync {
        total_bytes: u32,
        done_tx: SyncSender<Result<(), VaultError>>,
    },
    FinishAsync {
        total_bytes: u32,
        reply: ReplyEmpty,
    },
}

const STREAM_PREVIEW_BYTES: usize = 32 * 1024;

struct OpenHandle {
    ino: u64,
    writable: bool,
    owner_tgid: u32,
}

fn process_tgid(pid: u32) -> u32 {
    if pid == 0 {
        return 0;
    }
    let status_path = format!("/proc/{}/status", pid);
    if let Ok(content) = std::fs::read_to_string(&status_path) {
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("Tgid:") {
                if let Ok(tgid) = rest.trim().parse::<u32>() {
                    return tgid;
                }
            }
        }
    }
    pid
}

/// Checks if `tgid` still holds another open writable file descriptor referencing `rel_path`.
/// Inside Linux `close(fd)`, the kernel removes `fd` from `current->files` BEFORE calling
/// `fuse_flush`. Thus on the final `close(fd)` this returns `false`, whereas on `dup()+close()`
/// mid-copy it returns `true` so `flush()` does not prematurely seal `ActiveStreamWrite`.
fn process_still_has_writable_fd(tgid: u32, rel_path: &str) -> bool {
    if tgid == 0 || rel_path.is_empty() {
        return false;
    }
    let fd_dir = format!("/proc/{}/fd", tgid);
    let Ok(entries) = std::fs::read_dir(&fd_dir) else {
        return false;
    };
    let suffix = format!("/{}", rel_path);
    for entry in entries.flatten() {
        let Ok(target) = std::fs::read_link(entry.path()) else {
            continue;
        };
        let Some(target_str) = target.to_str() else {
            continue;
        };
        if !target_str.ends_with(&suffix) {
            continue;
        }
        if let Some(fd_name) = entry.file_name().to_str() {
            let fdinfo_path = format!("/proc/{}/fdinfo/{}", tgid, fd_name);
            if let Ok(info) = std::fs::read_to_string(&fdinfo_path) {
                for line in info.lines() {
                    if let Some(flags_str) = line.strip_prefix("flags:") {
                        if let Ok(flags) = u32::from_str_radix(flags_str.trim(), 8) {
                            let acc = (flags as i32) & libc::O_ACCMODE;
                            if acc == libc::O_WRONLY || acc == libc::O_RDWR {
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

/// Non-blocking background stream writer:
/// NEVER blocks the FUSE event-loop thread! `ReplyWrite` is deferred until the
/// request's final chunk has actually been written to ESP32, which provides
/// natural backpressure with a queue depth of at most one chunk. Dropping an
/// unfinished stream (unlink/rmdir/lock) sets `cancel`, discards queued chunks
/// and aborts the partial write on the device. Acquires the shared `write_gate`
/// across the full `write_begin -> write_chunk* -> write_end/abort` transaction
/// so parallel copies across multiple files/volumes never abort each other.
struct ActiveStreamWrite {
    owner_fh: u64,
    chunks_sent: u32,
    bytes_sent: usize,
    pending: Vec<u8>,
    head_preview: Vec<u8>,
    worker_err: Arc<Mutex<Option<i32>>>,
    deferred_setattr: Arc<Mutex<Option<(String, u32, u64)>>>,
    cancel: Arc<AtomicBool>,
    tx: Option<Sender<WriteJob>>,
}

impl ActiveStreamWrite {
    fn spawn(
        owner_fh: u64,
        dev_path: String,
        mode: u32,
        mtime: u64,
        node_dev_id: Arc<AtomicU32>,
        client: Arc<Mutex<VaultClient>>,
        write_gate: Arc<StdMutex<()>>,
        multi_write: bool,
        control: Arc<VaultFsControl>,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<WriteJob>();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker_err = Arc::new(Mutex::new(None));
        let worker_err_slot = Arc::clone(&worker_err);
        let deferred_setattr: Arc<Mutex<Option<(String, u32, u64)>>> = Arc::new(Mutex::new(None));
        let worker_setattr = Arc::clone(&deferred_setattr);
        let io_guard = control.begin_io();
        let worker_control = Arc::clone(&control);

        std::thread::spawn(move || {
            let _io_guard = io_guard;
            // FW v2.1.9+ supports multiple simultaneous file-write slots on the
            // device, so an idle open file (e.g. a VM disk/log) must not hold the
            // global gate and block writes to other files. Keep the old serialization
            // for older firmware that only has a single active-write slot.
            let _gate = if multi_write {
                None
            } else {
                Some(write_gate.lock().unwrap_or_else(|e| e.into_inner()))
            };
            let mut failed: Option<VaultError> = None;
            let mut write_started = false;
            let mut device_completed = false;
            let mut file_id = 0u32;

            if worker_cancel.load(Ordering::Acquire) {
                *worker_err_slot.lock() = Some(libc::EIO);
                failed = Some(VaultError::DeviceIo);
            } else {
                worker_control.touch_io();
                let mut c = lock_bulk(&client);
                match c.write_begin(&dev_path, mode, mtime) {
                    Ok(id) => {
                        file_id = id;
                        write_started = true;
                        // NOTE: Do NOT store `id` into `node_dev_id` until `write_end`
                        // succeeds! Before `WRITE_END`, `id` only exists as `.enc.tmp`
                        // in a write slot and is not committed to ESP32's index yet.
                    }
                    Err(e) => {
                        log::warn!("FUSE write_begin({}) failed: {}", dev_path, e);
                        *worker_err_slot.lock() = Some(err_to_errno_ref(&e));
                        failed = Some(e);
                    }
                }
            }

            while let Ok(job) = rx.recv() {
                match job {
                    WriteJob::Chunk {
                        chunk_idx,
                        mut data,
                        reply,
                    } => {
                        // Cancellation skips all remaining queued chunks without touching
                        // the UART/SD, so Cancel/SIGINT is not delayed by a drained queue.
                        if worker_cancel.load(Ordering::Acquire) {
                            data.zeroize();
                            if let Some((rep, _)) = reply {
                                rep.error(libc::EIO);
                            }
                            continue;
                        }
                        if failed.is_none() {
                            worker_control.touch_io();
                            let res = {
                                let mut c = lock_bulk(&client);
                                let r = c.write_chunk(file_id, chunk_idx, &data);
                                // Fair FIFO handoff so GUI/daemon management IPC & reads never starve!
                                MutexGuard::unlock_fair(c);
                                r
                            };
                            match res {
                                Ok(()) => {}
                                Err(e) => {
                                    log::warn!(
                                        "FUSE write_chunk({}, chunk={}) failed: {}",
                                        dev_path,
                                        chunk_idx,
                                        e
                                    );
                                    *worker_err_slot.lock() = Some(err_to_errno_ref(&e));
                                    failed = Some(e);
                                }
                            }
                        }
                        data.zeroize();
                        if let Some((rep, written_len)) = reply {
                            if let Some(ref err) = failed {
                                rep.error(err_to_errno_ref(err));
                            } else {
                                rep.written(written_len);
                            }
                        }
                    }
                    WriteJob::Sync { reply } => {
                        if let Some(ref err) = failed {
                            reply.error(err_to_errno_ref(err));
                        } else if worker_cancel.load(Ordering::Acquire) {
                            reply.error(libc::EIO);
                        } else {
                            reply.ok();
                        }
                    }
                    WriteJob::FinishSync {
                        total_bytes,
                        done_tx,
                    } => {
                        let final_res = if let Some(err) = failed.take() {
                            Err(err)
                        } else if worker_cancel.load(Ordering::Acquire) {
                            Err(VaultError::DeviceIo)
                        } else {
                            worker_control.touch_io();
                            let mut c = lock_bulk(&client);
                            let r = c.write_end(file_id, total_bytes);
                            if r.is_ok() {
                                device_completed = true;
                                node_dev_id.store(file_id, Ordering::Release);
                                if let Some((ap, am, amt)) = worker_setattr.lock().take() {
                                    let _ = c.setattr(&ap, am, amt);
                                }
                            } else if let Err(ref e) = r {
                                *worker_err_slot.lock() = Some(err_to_errno_ref(e));
                            }
                            r
                        };
                        let _ = done_tx.send(final_res);
                        break;
                    }
                    WriteJob::FinishAsync { total_bytes, reply } => {
                        let final_res = if let Some(err) = failed.take() {
                            Err(err)
                        } else if worker_cancel.load(Ordering::Acquire) {
                            Err(VaultError::DeviceIo)
                        } else {
                            worker_control.touch_io();
                            let mut c = lock_bulk(&client);
                            let r = c.write_end(file_id, total_bytes);
                            if r.is_ok() {
                                device_completed = true;
                                node_dev_id.store(file_id, Ordering::Release);
                                if let Some((ap, am, amt)) = worker_setattr.lock().take() {
                                    let _ = c.setattr(&ap, am, amt);
                                }
                            } else if let Err(ref e) = r {
                                *worker_err_slot.lock() = Some(err_to_errno_ref(e));
                            }
                            r
                        };
                        match final_res {
                            Ok(()) => reply.ok(),
                            Err(e) => {
                                log::warn!("FUSE write_end({}) failed: {}", dev_path, e);
                                reply.error(err_to_errno(e));
                            }
                        }
                        break;
                    }
                }
            }

            // If the stream ended without a successful write_end (cancel, unlink, I/O error),
            // remove the partially written temp file and release ESP32's active-write state.
            // (We still hold `write_gate`, so no other writer can start before this abort.)
            if write_started && !device_completed {
                let mut c = lock_bulk(&client);
                if let Err(e) = c.write_abort(file_id) {
                    log::debug!(
                        "FUSE write_abort({}, file_id={}) failed: {}",
                        dev_path,
                        file_id,
                        e
                    );
                }
            }
        });

        Self {
            owner_fh,
            chunks_sent: 0,
            bytes_sent: 0,
            pending: Vec::with_capacity(CHUNK_SIZE * 2),
            head_preview: Vec::new(),
            worker_err,
            deferred_setattr,
            cancel,
            tx: Some(tx),
        }
    }

    fn append_preview(&mut self, data: &[u8]) {
        if self.head_preview.len() < STREAM_PREVIEW_BYTES && !data.is_empty() {
            let take = (STREAM_PREVIEW_BYTES - self.head_preview.len()).min(data.len());
            self.head_preview.extend_from_slice(&data[..take]);
        }
    }

    fn enqueue_chunk(
        &mut self,
        chunk: Vec<u8>,
        reply: Option<(ReplyWrite, u32)>,
    ) -> Result<(), VaultError> {
        let idx = self.chunks_sent;
        let len = chunk.len();
        if let Some(ref tx) = self.tx {
            if tx
                .send(WriteJob::Chunk {
                    chunk_idx: idx,
                    data: chunk,
                    reply,
                })
                .is_err()
            {
                return Err(VaultError::DeviceIo);
            }
        }
        self.chunks_sent += 1;
        self.bytes_sent += len;
        Ok(())
    }

    /// Waits asynchronously for all enqueued full chunks to reach ESP32 without
    /// terminating the stream (`WRITE_END`), used for mid-stream `fsync()` or
    /// intermediate duplicated-fd `flush()`.
    fn sync_async(&self, reply: ReplyEmpty) {
        if let Some(errno) = *self.worker_err.lock() {
            reply.error(errno);
            return;
        }
        if let Some(ref tx) = self.tx {
            if tx.send(WriteJob::Sync { reply }).is_err() {
                // Worker exited early
            }
        } else {
            reply.ok();
        }
    }

    fn finish_sync(mut self) -> Result<usize, VaultError> {
        if !self.pending.is_empty() {
            let tail = std::mem::take(&mut self.pending);
            self.enqueue_chunk(tail, None)?;
        }
        let total = self.bytes_sent;
        let (done_tx, done_rx) = mpsc::sync_channel::<Result<(), VaultError>>(1);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WriteJob::FinishSync {
                total_bytes: total as u32,
                done_tx,
            });
        }
        let res = done_rx.recv().unwrap_or(Ok(()));
        res.map(|()| total)
    }

    /// Finalizes the stream completely asynchronously so FUSE `flush`/`release`/`fsync`
    /// never stalls the event loop while waiting for ESP32 to finish `WRITE_END`.
    fn finish_async(mut self, reply: ReplyEmpty) -> usize {
        if !self.pending.is_empty() {
            let tail = std::mem::take(&mut self.pending);
            if let Err(e) = self.enqueue_chunk(tail, None) {
                reply.error(err_to_errno(e));
                return self.bytes_sent;
            }
        }
        let total = self.bytes_sent;
        if let Some(tx) = self.tx.take() {
            if tx
                .send(WriteJob::FinishAsync {
                    total_bytes: total as u32,
                    reply,
                })
                .is_err()
            {
                // Worker exited early; nothing left to reply to
            }
        } else {
            reply.ok();
        }
        total
    }
}

impl Drop for ActiveStreamWrite {
    fn drop(&mut self) {
        self.pending.zeroize();
        self.head_preview.zeroize();
        if self.tx.is_some() {
            // Dropped without a graceful finish (unlink/rmdir/lock): stop the worker
            // immediately and make it abort the partial device write.
            self.cancel.store(true, Ordering::Release);
            self.tx.take();
        }
    }
}

struct ReadJob {
    ino: u64,
    dev_id: u32,
    file_size: usize,
    start: usize,
    end: usize,
    overlay: Vec<(u32, Vec<(usize, Vec<u8>)>)>,
    overlay_base_size: Option<usize>,
    reply: ReplyData,
}

/// Asynchronous FUSE read worker: executes UART `read_chunk` calls off the FUSE
/// event-loop thread so directory browsing (`readdir`/`getattr`/`lookup`) remains
/// 100% responsive even during simultaneous file copies & thumbnail reads.
struct AsyncReadWorker {
    tx: Option<Sender<ReadJob>>,
}

impl AsyncReadWorker {
    fn spawn(
        client: Arc<Mutex<VaultClient>>,
        control: Arc<VaultFsControl>,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<ReadJob>();
        let rx = Arc::new(Mutex::new(rx));
        // Several concurrent readers so parallel reads of multiple files interleave
        // at chunk-batch boundaries instead of one large read monopolizing the queue.
        const READ_WORKERS: usize = 4;
        for _ in 0..READ_WORKERS {
        let rx = Arc::clone(&rx);
        let client = Arc::clone(&client);
        let control = Arc::clone(&control);
        std::thread::spawn(move || {
            loop {
                let job = {
                    let guard = rx.lock();
                    match guard.recv() {
                        Ok(j) => j,
                        Err(_) => break,
                    }
                };
                if !control.is_unlocked() {
                    job.reply.error(EACCES);
                    continue;
                }
                let _io = control.begin_io();
                let mut out = Vec::with_capacity(job.end.saturating_sub(job.start));
                let mut pos = job.start;
                let mut err_no: Option<i32> = None;
                let mut overlay_map: HashMap<u32, Vec<(usize, Vec<u8>)>> = job.overlay.into_iter().collect();
                let overlay_base = job.overlay_base_size;

                if overlay_base.is_some() || !overlay_map.is_empty() {
                    let base = overlay_base.unwrap_or(0);
                    while pos < job.end {
                        let cidx = (pos / CHUNK_SIZE) as u32;
                        let in_off = pos % CHUNK_SIZE;
                        let want = (job.end - pos).min(CHUNK_SIZE - in_off);
                        let ranges = overlay_map.get(&cidx);
                        let covered = ranges
                            .map(|rs| {
                                let end = in_off + want;
                                let mut cur = in_off;
                                for (s, b) in rs {
                                    let e = s + b.len();
                                    if *s > cur { break; }
                                    if e > cur { cur = e; }
                                    if cur >= end { break; }
                                }
                                cur >= end
                            })
                            .unwrap_or(false);
                        if covered {
                            let rs = ranges.unwrap();
                            let target_end = in_off + want;
                            let mut cur = in_off;
                            for (s, b) in rs {
                                let start = (*s).max(cur);
                                let end = (s + b.len()).min(target_end);
                                if end > start {
                                    out.extend_from_slice(&b[start - s..end - s]);
                                    cur = end;
                                }
                                if cur >= target_end { break; }
                            }
                            pos += want;
                            continue;
                        }
                        let cstart = cidx as usize * CHUNK_SIZE;
                        let mut base_data = if cstart >= base {
                            vec![0u8; want]
                        } else {
                            control.touch_io();
                            let res = {
                                let mut c = lock_bulk(&client);
                                let r = c.read_range(job.dev_id, cidx, in_off, want);
                                MutexGuard::unlock_fair(c);
                                r
                            };
                            match res {
                                Ok((mut data, _total_sz, _is_last)) => {
                                    if data.len() < want { data.resize(want, 0); }
                                    data.truncate(want);
                                    data
                                }
                                Err(e) => {
                                    log::warn!(
                                        "FUSE read_range(file_id={}, chunk={}, off={}, len={}) failed: {}",
                                        job.dev_id, cidx, in_off, want, e
                                    );
                                    err_no = Some(err_to_errno(e));
                                    break;
                                }
                            }
                        };
                        if let Some(rs) = ranges {
                            let range_end = in_off + want;
                            for (s, b) in rs {
                                let start = (*s).max(in_off);
                                let end = (s + b.len()).min(range_end);
                                if end > start {
                                    base_data[start - in_off..end - in_off]
                                        .copy_from_slice(&b[start - s..end - s]);
                                }
                            }
                        }
                        out.extend_from_slice(&base_data);
                        base_data.zeroize();
                        pos += want;
                    }
                } else {
                    while pos < job.end {
                        let cidx = (pos / CHUNK_SIZE) as u32;
                        let in_off = pos % CHUNK_SIZE;
                        let want = (job.end - pos).min(CHUNK_SIZE - in_off);
                        if in_off == 0 && want == CHUNK_SIZE {
                            // Batch full aligned chunks into READ_CHUNKS.
                            let full_total =
                                ((job.end / CHUNK_SIZE) as u32).saturating_sub(cidx) as usize;
                            let run = full_total.max(1).min(read_batch_size());
                            control.touch_io();
                            let res = {
                                let mut c = lock_bulk(&client);
                                let r = c.read_chunks(job.dev_id, cidx, run);
                                MutexGuard::unlock_fair(c);
                                r
                            };
                            match res {
                                Ok(chunks) => {
                                    let mut advanced = pos;
                                    for (i, (mut chunk_data, _total_sz, is_last)) in
                                        chunks.into_iter().enumerate()
                                    {
                                        let cstart = (cidx + i as u32) as usize * CHUNK_SIZE;
                                        let cend = cstart + chunk_data.len();
                                        if cend > advanced && cstart < job.end {
                                            let s = advanced.max(cstart);
                                            let e = job.end.min(cend);
                                            if s < e {
                                                out.extend_from_slice(
                                                    &chunk_data[s - cstart..e - cstart],
                                                );
                                                advanced = e;
                                            }
                                        }
                                        chunk_data.zeroize();
                                        if is_last {
                                            break;
                                        }
                                    }
                                    if advanced <= pos {
                                        break;
                                    }
                                    pos = advanced;
                                }
                                Err(e) => {
                                    log::warn!(
                                        "FUSE read_chunks(file_id={}, chunk={}, count={}) failed: {}",
                                        job.dev_id, cidx, run, e
                                    );
                                    err_no = Some(err_to_errno(e));
                                    break;
                                }
                            }
                        } else {
                            control.touch_io();
                            let res = {
                                let mut c = lock_bulk(&client);
                                let r = c.read_range(job.dev_id, cidx, in_off, want);
                                MutexGuard::unlock_fair(c);
                                r
                            };
                            match res {
                                Ok((mut data, _total_sz, _is_last)) => {
                                    let take = data.len().min(want);
                                    if take == 0 {
                                        break;
                                    }
                                    out.extend_from_slice(&data[..take]);
                                    data.zeroize();
                                    pos += take;
                                }
                                Err(e) => {
                                    log::warn!(
                                        "FUSE read_range(file_id={}, chunk={}, off={}, len={}) failed: {}",
                                        job.dev_id, cidx, in_off, want, e
                                    );
                                    err_no = Some(err_to_errno(e));
                                    break;
                                }
                            }
                        }
                    }
                }

                if let Some(e) = err_no {
                    job.reply.error(e);
                } else {
                    job.reply.data(&out);
                }
                out.zeroize();
            }
        });
        }
        Self { tx: Some(tx) }
    }

    fn dispatch(&self, job: ReadJob) {
        if let Some(ref tx) = self.tx {
            let _ = tx.send(job);
        }
    }
}

impl Drop for AsyncReadWorker {
    fn drop(&mut self) {
        self.tx.take();
    }
}

struct EspVaultFsInner {
    client: Arc<Mutex<VaultClient>>,
    write_gate: Arc<StdMutex<()>>,
    multi_write: bool,
    volume_id: Option<String>,
    control: Arc<VaultFsControl>,
    uid: u32,
    gid: u32,
    next_ino: u64,
    next_fh: u64,
    open_handles: HashMap<u64, OpenHandle>,
    nodes: HashMap<u64, Node>,
    path_to_ino: HashMap<String, u64>,
    // Ephemeral RAM-only staging for compositor writes (e.g. `gnome-shell` saving
    // `/home/omni/Изображения/Screenshot.png` for `flameshot gui` / PrintScreen) while
    // locked + unlock-prompt is open. Never touches disk; zeroized on Drop/Cancel/Lock.
    locked_spool_nodes: HashMap<u64, Node>,
    locked_spool_paths: HashMap<String, u64>,
    locked_spool_bytes: usize,
    spooled_pending_flush: Vec<u64>,
    index_loaded: bool,
    active_writes: HashMap<u64, ActiveStreamWrite>,
    read_worker: AsyncReadWorker,
}

pub struct EspVaultFs {
    inner: Arc<Mutex<EspVaultFsInner>>,
    control: Arc<VaultFsControl>,
    on_locked_access: Option<UnlockCallback>,
    waiters: Arc<AtomicUsize>,
}

impl EspVaultFs {
    pub fn new(
        client: Arc<Mutex<VaultClient>>,
        volume_id: Option<String>,
        control: Arc<VaultFsControl>,
        on_locked_access: Option<UnlockCallback>,
    ) -> Result<Self, VaultError> {
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        let volume_id = volume_id.filter(|s| !s.is_empty());
        let (write_gate, multi_write) = {
            let c = client.lock();
            (c.write_gate(), c.supports_multi_write())
        };
        let read_worker = AsyncReadWorker::spawn(
            Arc::clone(&client),
            Arc::clone(&control),
        );

        let mut inner = EspVaultFsInner {
            client,
            write_gate,
            multi_write,
            volume_id,
            control: Arc::clone(&control),
            uid,
            gid,
            next_ino: 2,
            next_fh: 1,
            open_handles: HashMap::new(),
            nodes: HashMap::new(),
            path_to_ino: HashMap::new(),
            locked_spool_nodes: HashMap::new(),
            locked_spool_paths: HashMap::new(),
            locked_spool_bytes: 0,
            spooled_pending_flush: Vec::new(),
            index_loaded: false,
            active_writes: HashMap::new(),
            read_worker,
        };

        inner.reset_to_root();
        if inner.control.is_unlocked() {
            inner.reload_index()?;
        }
        Ok(Self {
            inner: Arc::new(Mutex::new(inner)),
            control,
            on_locked_access,
            waiters: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn schedule_spooled_flush_if_needed(&self, has_spooled: bool) {
        if !has_spooled {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let control = Arc::clone(&self.control);
        std::thread::spawn(move || {
            // Brief grace window: temporary portal screenshots (e.g. `flameshot gui`
            // reading and immediately unlinking `Screenshot.png`) finish in RAM without
            // unnecessary UART/SD traffic, while permanent screenshots are encrypted &
            // persisted to ESP32 right after.
            std::thread::sleep(Duration::from_secs(2));
            if !control.is_unlocked() {
                return;
            }
            let pending: Vec<u64> = {
                let mut fs = inner.lock();
                std::mem::take(&mut fs.spooled_pending_flush)
            };
            for ino in pending {
                if !control.is_unlocked() {
                    break;
                }
                let mut fs = inner.lock();
                let still_dirty = fs
                    .nodes
                    .get(&ino)
                    .map(|n| !n.is_dir && n.dirty && n.device_id.load(Ordering::Acquire) == 0)
                    .unwrap_or(false);
                if still_dirty {
                    let _ = fs.flush_node(ino);
                }
            }
        });
    }

    /// Runs `on_unlocked` immediately if the vault is already unlocked; otherwise applies
    /// caller-aware locking policy and, for interactive user apps, freezes the request on a
    /// background waiter thread until unlock/cancel/timeout WITHOUT blocking the FUSE event loop.
    fn with_unlocked<R, FFail, FRun>(
        &self,
        req_pid: u32,
        reply: R,
        on_fail: FFail,
        on_unlocked: FRun,
    ) where
        R: Send + 'static,
        FFail: FnOnce(R, i32) + Send + 'static,
        FRun: FnOnce(&mut EspVaultFsInner, R) + Send + 'static,
    {
        if self.control.is_unlocked() {
            let has_spooled = {
                let mut fs = self.inner.lock();
                on_unlocked(&mut fs, reply);
                !fs.spooled_pending_flush.is_empty()
            };
            self.schedule_spooled_flush_if_needed(has_spooled);
            return;
        }
        match classify_locked_caller(req_pid) {
            LockedCallerPolicy::FailFastSilent => {
                on_fail(reply, EACCES);
            }
            LockedCallerPolicy::FailFastWithPrompt => {
                if let Some(ref cb) = self.on_locked_access {
                    let _ = cb();
                }
                on_fail(reply, EACCES);
            }
            LockedCallerPolicy::FreezeAndPrompt => {
                let start_gen = self.control.wait_generation();
                let prompt_visible = self
                    .on_locked_access
                    .as_ref()
                    .map(|cb| cb())
                    .unwrap_or(false);
                if self.control.is_unlocked() {
                    let has_spooled = {
                        let mut fs = self.inner.lock();
                        on_unlocked(&mut fs, reply);
                        !fs.spooled_pending_flush.is_empty()
                    };
                    self.schedule_spooled_flush_if_needed(has_spooled);
                    return;
                }
                if !prompt_visible {
                    on_fail(reply, EACCES);
                    return;
                }
                if self.waiters.fetch_add(1, Ordering::AcqRel) >= MAX_LOCKED_WAITERS {
                    self.waiters.fetch_sub(1, Ordering::AcqRel);
                    on_fail(reply, EACCES);
                    return;
                }
                let inner = Arc::clone(&self.inner);
                let control = Arc::clone(&self.control);
                let waiters = Arc::clone(&self.waiters);
                std::thread::spawn(move || {
                    struct WaiterGuard(Arc<AtomicUsize>);
                    impl Drop for WaiterGuard {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                    let _guard = WaiterGuard(waiters);
                    if control.wait_until_unlocked(start_gen, UNLOCK_WAIT_TIMEOUT) {
                        let pending_flush = {
                            let mut fs = inner.lock();
                            on_unlocked(&mut fs, reply);
                            !fs.spooled_pending_flush.is_empty()
                        };
                        if pending_flush {
                            std::thread::sleep(Duration::from_secs(2));
                            if control.is_unlocked() {
                                let pending: Vec<u64> = {
                                    let mut fs = inner.lock();
                                    std::mem::take(&mut fs.spooled_pending_flush)
                                };
                                for ino in pending {
                                    if !control.is_unlocked() {
                                        break;
                                    }
                                    let mut fs = inner.lock();
                                    let still_dirty = fs
                                        .nodes
                                        .get(&ino)
                                        .map(|n| {
                                            !n.is_dir
                                                && n.dirty
                                                && n.device_id.load(Ordering::Acquire) == 0
                                        })
                                        .unwrap_or(false);
                                    if still_dirty {
                                        let _ = fs.flush_node(ino);
                                    }
                                }
                            }
                        }
                    } else {
                        if control.needs_spool_wipe.swap(false, Ordering::AcqRel) {
                            inner.lock().wipe_locked_spool();
                        }
                        on_fail(reply, EACCES);
                    }
                });
            }
        }
    }
}

impl EspVaultFsInner {

    /// Maps a mount-local relative path (e.g. `id_ed25519`) to the ESP32 device index path
    /// (`<volume_id>/id_ed25519`) when scoped to a volume.
    fn device_path(&self, rel: &str) -> String {
        match &self.volume_id {
            Some(vid) => {
                if rel.is_empty() {
                    vid.clone()
                } else {
                    format!("{}/{}", vid, rel)
                }
            }
            None => rel.to_string(),
        }
    }

    fn alloc_fh(&mut self, ino: u64, writable: bool, req_pid: u32) -> u64 {
        let fh = self.next_fh;
        self.next_fh += 1;
        let owner_tgid = if writable { process_tgid(req_pid) } else { 0 };
        self.open_handles.insert(
            fh,
            OpenHandle {
                ino,
                writable,
                owner_tgid,
            },
        );
        fh
    }

    fn is_writable_fh(&self, fh: u64) -> bool {
        self.open_handles
            .get(&fh)
            .map(|h| h.writable)
            .unwrap_or(false)
    }

    fn has_other_writable_fh(&self, ino: u64, except_fh: u64) -> bool {
        self.open_handles
            .iter()
            .any(|(&h, info)| h != except_fh && info.ino == ino && info.writable)
    }

    fn wipe_locked_spool(&mut self) {
        self.locked_spool_nodes.clear(); // Node::drop zeroizes every RAM buffer
        self.locked_spool_paths.clear();
        self.locked_spool_bytes = 0;
        self.spooled_pending_flush.clear();
    }

    fn maybe_wipe_locked_spool(&mut self) {
        if self.control.needs_spool_wipe.swap(false, Ordering::AcqRel) {
            self.wipe_locked_spool();
        }
    }

    fn spool_parent_rel(&self, parent: u64) -> Option<String> {
        if parent == FUSE_ROOT_ID {
            return Some(String::new());
        }
        self.locked_spool_nodes
            .get(&parent)
            .filter(|n| n.is_dir)
            .map(|n| n.rel_path.clone())
    }

    fn spool_lookup(&mut self, parent: u64, name: &OsStr, reply: ReplyEntry) {
        self.maybe_wipe_locked_spool();
        let Some(name_str) = name.to_str() else {
            reply.error(ENOENT);
            return;
        };
        let Some(parent_rel) = self.spool_parent_rel(parent) else {
            reply.error(ENOENT);
            return;
        };
        let rel = join_rel(&parent_rel, name_str);
        if let Some(&ino) = self.locked_spool_paths.get(&rel) {
            if let Some(n) = self.locked_spool_nodes.get(&ino) {
                reply.entry(&TTL, &self.node_attr(n), 0);
                return;
            }
        }
        reply.error(ENOENT);
    }

    fn spool_mkdir(&mut self, parent: u64, name: &OsStr, mode: u32, reply: ReplyEntry) {
        self.maybe_wipe_locked_spool();
        let Some(name_str) = name.to_str() else {
            reply.error(EINVAL);
            return;
        };
        let Some(parent_rel) = self.spool_parent_rel(parent) else {
            reply.error(ENOENT);
            return;
        };
        let rel = join_rel(&parent_rel, name_str);
        if self.locked_spool_paths.contains_key(&rel) {
            reply.error(EEXIST);
            return;
        }
        let perm = if mode == 0 { 0o700 } else { mode & 0o7777 };
        let ino = self.next_ino;
        self.next_ino += 1;
        let node = Node {
            ino,
            parent,
            name: name_str.to_string(),
            rel_path: rel.clone(),
            device_id: Arc::new(AtomicU32::new(0)),
            is_dir: true,
            mode: perm,
            size: 0,
            mtime: now_unix(),
            data: None,
            dirty: true,
            overlay: BTreeMap::new(),
            overlay_active: false,
            overlay_base_size: 0,
        };
        let attr = self.node_attr(&node);
        self.locked_spool_paths.insert(rel, ino);
        self.locked_spool_nodes.insert(ino, node);
        reply.entry(&TTL, &attr, 0);
    }

    fn spool_create(
        &mut self,
        req_pid: u32,
        parent: u64,
        name: &OsStr,
        mode: u32,
        reply: ReplyCreate,
    ) {
        self.maybe_wipe_locked_spool();
        let Some(name_str) = name.to_str() else {
            reply.error(EINVAL);
            return;
        };
        let Some(parent_rel) = self.spool_parent_rel(parent) else {
            reply.error(ENOENT);
            return;
        };
        let rel = join_rel(&parent_rel, name_str);
        if let Some(old_ino) = self.locked_spool_paths.remove(&rel) {
            if let Some(old_n) = self.locked_spool_nodes.remove(&old_ino) {
                self.locked_spool_bytes = self
                    .locked_spool_bytes
                    .saturating_sub(old_n.data.as_ref().map(|d| d.len()).unwrap_or(0));
            }
        }
        let perm = if mode == 0 { 0o600 } else { mode & 0o7777 };
        let ino = self.next_ino;
        self.next_ino += 1;
        let node = Node {
            ino,
            parent,
            name: name_str.to_string(),
            rel_path: rel.clone(),
            device_id: Arc::new(AtomicU32::new(0)),
            is_dir: false,
            mode: perm,
            size: 0,
            mtime: now_unix(),
            data: Some(Vec::new()),
            dirty: true,
            overlay: BTreeMap::new(),
            overlay_active: false,
            overlay_base_size: 0,
        };
        let attr = self.node_attr(&node);
        self.locked_spool_paths.insert(rel, ino);
        self.locked_spool_nodes.insert(ino, node);
        let fh = self.alloc_fh(ino, true, req_pid);
        reply.created(&TTL, &attr, 0, fh, fuser::consts::FOPEN_DIRECT_IO);
    }

    fn spool_write(&mut self, ino: u64, offset: i64, data: &[u8], reply: ReplyWrite) -> bool {
        let Some(n) = self.locked_spool_nodes.get_mut(&ino) else {
            return false;
        };
        let start = offset.max(0) as usize;
        let end = start.saturating_add(data.len());
        let old_len = n.data.as_ref().map(|d| d.len()).unwrap_or(0);
        let growth = end.saturating_sub(old_len);
        if end > MAX_LOCKED_SPOOL_BYTES
            || self.locked_spool_bytes.saturating_add(growth) > MAX_LOCKED_SPOOL_BYTES
        {
            reply.error(libc::ENOSPC);
            return true;
        }
        let buf = n.data.get_or_insert_with(Vec::new);
        if end > buf.len() {
            buf.resize(end, 0);
            self.locked_spool_bytes = self.locked_spool_bytes.saturating_add(growth);
        }
        buf[start..end].copy_from_slice(data);
        n.size = buf.len() as u32;
        n.mtime = now_unix();
        n.dirty = true;
        reply.written(data.len() as u32);
        true
    }

    fn spool_rename(
        &mut self,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        reply: ReplyEmpty,
    ) {
        let (Some(old_name), Some(new_name)) = (name.to_str(), newname.to_str()) else {
            reply.error(EINVAL);
            return;
        };
        let (Some(old_p), Some(new_p)) = (
            self.spool_parent_rel(parent),
            self.spool_parent_rel(newparent),
        ) else {
            reply.error(ENOENT);
            return;
        };
        let old_rel = join_rel(&old_p, old_name);
        let Some(&src_ino) = self.locked_spool_paths.get(&old_rel) else {
            reply.error(ENOENT);
            return;
        };
        let new_rel = join_rel(&new_p, new_name);
        if let Some(replaced) = self.locked_spool_paths.remove(&new_rel) {
            if replaced != src_ino {
                if let Some(old_n) = self.locked_spool_nodes.remove(&replaced) {
                    self.locked_spool_bytes = self
                        .locked_spool_bytes
                        .saturating_sub(old_n.data.as_ref().map(|d| d.len()).unwrap_or(0));
                }
            }
        }
        self.locked_spool_paths.remove(&old_rel);
        self.locked_spool_paths.insert(new_rel.clone(), src_ino);
        if let Some(n) = self.locked_spool_nodes.get_mut(&src_ino) {
            n.parent = newparent;
            n.name = new_name.to_string();
            n.rel_path = new_rel;
        }
        reply.ok();
    }

    fn spool_unlink(&mut self, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let Some(name_str) = name.to_str() else {
            reply.error(ENOENT);
            return;
        };
        let Some(parent_rel) = self.spool_parent_rel(parent) else {
            reply.error(ENOENT);
            return;
        };
        let rel = join_rel(&parent_rel, name_str);
        let Some(ino) = self.locked_spool_paths.remove(&rel) else {
            reply.error(ENOENT);
            return;
        };
        if let Some(n) = self.locked_spool_nodes.remove(&ino) {
            self.locked_spool_bytes = self
                .locked_spool_bytes
                .saturating_sub(n.data.as_ref().map(|d| d.len()).unwrap_or(0));
        }
        reply.ok();
    }

    fn merge_locked_spool_after_unlock(&mut self) {
        if self.locked_spool_nodes.is_empty() {
            return;
        }
        let mut spooled: Vec<Node> = std::mem::take(&mut self.locked_spool_nodes)
            .into_values()
            .collect();
        self.locked_spool_paths.clear();
        self.locked_spool_bytes = 0;
        spooled.sort_by_key(|n| (if n.is_dir { 0u8 } else { 1u8 }, n.rel_path.matches('/').count()));

        for mut node in spooled {
            if node.rel_path.is_empty() {
                continue;
            }
            if node.is_dir {
                if !self.path_to_ino.contains_key(&node.rel_path) {
                    let dev_path = self.device_path(&node.rel_path);
                    let _io = self.control.begin_io();
                    let mut c = lock_meta(&self.client);
                    let _ = c.mkdir(&dev_path, node.mode, node.mtime);
                    drop(c);
                    let (parent_path, name) = split_parent_name(&node.rel_path);
                    let parent_ino = self.ensure_parent_dirs(&parent_path);
                    let ino = node.ino;
                    node.parent = parent_ino;
                    node.name = name;
                    node.dirty = false;
                    self.path_to_ino.insert(node.rel_path.clone(), ino);
                    self.nodes.insert(ino, node);
                }
            } else {
                let (parent_path, name) = split_parent_name(&node.rel_path);
                let parent_ino = self.ensure_parent_dirs(&parent_path);
                if let Some(existing_ino) = self.path_to_ino.remove(&node.rel_path) {
                    self.nodes.remove(&existing_ino);
                }
                let ino = node.ino;
                node.parent = parent_ino;
                node.name = name;
                node.dirty = true;
                self.path_to_ino.insert(node.rel_path.clone(), ino);
                self.nodes.insert(ino, node);
                self.spooled_pending_flush.push(ino);
            }
        }
    }

    fn reset_to_root(&mut self) {
        // Dropping nodes & stream buffers zeroizes all decrypted RAM buffers.
        // Keep `next_ino` monotonic across lock/unlock cycles so stale kernel inodes
        // from an earlier unlocked session never collide with newly loaded files.
        self.active_writes.clear();
        self.open_handles.clear();
        self.nodes.clear();
        self.path_to_ino.clear();
        self.spooled_pending_flush.clear();
        if self.control.needs_spool_wipe.swap(false, Ordering::AcqRel) {
            self.wipe_locked_spool();
        }
        if self.next_ino < 2 {
            self.next_ino = 2;
        }
        self.index_loaded = false;

        let now = now_unix();
        self.nodes.insert(
            FUSE_ROOT_ID,
            Node {
                ino: FUSE_ROOT_ID,
                parent: FUSE_ROOT_ID,
                name: String::new(),
                rel_path: String::new(),
                device_id: Arc::new(AtomicU32::new(0)),
                is_dir: true,
                mode: 0o700,
                size: 0,
                mtime: now,
                data: None,
                dirty: false,
                overlay: BTreeMap::new(),
                overlay_active: false,
                overlay_base_size: 0,
            },
        );
        self.path_to_ino.insert(String::new(), FUSE_ROOT_ID);
    }

    fn reload_index(&mut self) -> Result<(), VaultError> {
        let preloaded = self.control.preloaded_entries.lock().take();
        let all_entries = match preloaded {
            Some(list) => list,
            None => {
                let _io = self.control.begin_io();
                let mut c = lock_meta(&self.client);
                c.list_index()?.entries
            }
        };
        self.reset_to_root();
        let mut scoped: Vec<VaultEntry> = match &self.volume_id {
            Some(vid) => {
                let prefix = format!("{}/", vid);
                all_entries
                    .into_iter()
                    .filter_map(|mut e| {
                        let stripped = e.path.strip_prefix(&prefix)?;
                        if stripped.is_empty() {
                            return None;
                        }
                        e.path = stripped.to_string();
                        Some(e)
                    })
                    .collect()
            }
            None => all_entries,
        };
        scoped.sort_by_key(|e| e.path.matches('/').count());
        for e in scoped {
            self.insert_entry(e);
        }
        self.merge_locked_spool_after_unlock();
        self.index_loaded = true;
        self.control.needs_reload.store(false, Ordering::Release);
        Ok(())
    }

    /// Ensures the vault is unlocked and the in-memory index is loaded.
    /// Wait-until-unlocked deferral happens in `EspVaultFs::with_unlocked` before this runs.
    fn ensure_unlocked(&mut self) -> Result<(), i32> {
        if self.control.needs_wipe.swap(false, Ordering::AcqRel) {
            self.reset_to_root();
        }

        if !self.control.is_unlocked() {
            return Err(EACCES);
        }

        if !self.index_loaded || self.control.needs_reload.load(Ordering::Acquire) {
            self.reload_index().map_err(err_to_errno)?;
        }
        Ok(())
    }

    fn insert_entry(&mut self, e: VaultEntry) {
        let rel = e.path.trim_matches('/').to_string();
        if rel.is_empty() {
            return;
        }
        let (parent_path, name) = split_parent_name(&rel);
        let parent_ino = self.ensure_parent_dirs(&parent_path);

        let ino = self.next_ino;
        self.next_ino += 1;

        self.path_to_ino.insert(rel.clone(), ino);
        self.nodes.insert(
            ino,
            Node {
                ino,
                parent: parent_ino,
                name,
                rel_path: rel,
                device_id: Arc::new(AtomicU32::new(e.id)),
                is_dir: e.is_dir,
                mode: if e.mode == 0 {
                    if e.is_dir {
                        0o700
                    } else {
                        0o600
                    }
                } else {
                    e.mode & 0o7777
                },
                size: e.size,
                mtime: e.mtime,
                data: None,
                dirty: false,
                overlay: BTreeMap::new(),
                overlay_active: false,
                overlay_base_size: 0,
            },
        );
    }

    fn ensure_parent_dirs(&mut self, dir_path: &str) -> u64 {
        if dir_path.is_empty() {
            return FUSE_ROOT_ID;
        }
        if let Some(&ino) = self.path_to_ino.get(dir_path) {
            return ino;
        }
        let (grandparent, name) = split_parent_name(dir_path);
        let parent_ino = self.ensure_parent_dirs(&grandparent);
        let ino = self.next_ino;
        self.next_ino += 1;
        let rel = dir_path.to_string();
        self.path_to_ino.insert(rel.clone(), ino);
        self.nodes.insert(
            ino,
            Node {
                ino,
                parent: parent_ino,
                name,
                rel_path: rel,
                device_id: Arc::new(AtomicU32::new(0)),
                is_dir: true,
                mode: 0o700,
                size: 0,
                mtime: now_unix(),
                data: None,
                dirty: false,
                overlay: BTreeMap::new(),
                overlay_active: false,
                overlay_base_size: 0,
            },
        );
        ino
    }

    fn node_attr(&self, n: &Node) -> FileAttr {
        let ts = UNIX_EPOCH + Duration::from_secs(n.mtime);
        let kind = if n.is_dir {
            FileType::Directory
        } else {
            FileType::RegularFile
        };
        let size = n.data.as_ref().map(|d| d.len() as u64).unwrap_or(n.size as u64);
        FileAttr {
            ino: n.ino,
            size,
            blocks: (size + 511) / 512,
            atime: ts,
            mtime: ts,
            ctime: ts,
            crtime: ts,
            kind,
            perm: (n.mode & 0o7777) as u16,
            nlink: if n.is_dir { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn ensure_loaded(&mut self, ino: u64) -> Result<(), i32> {
        let (is_dir, already_loaded, dev_id) = {
            let n = self.nodes.get(&ino).ok_or(ENOENT)?;
            (n.is_dir, n.data.is_some(), n.device_id.load(Ordering::Acquire))
        };
        if is_dir {
            return Err(EINVAL);
        }
        if already_loaded {
            return Ok(());
        }
        if dev_id == 0 {
            if let Some(n) = self.nodes.get_mut(&ino) {
                n.data = Some(Vec::new());
            }
            return Ok(());
        }
        let _io = self.control.begin_io();
        let bytes = {
            read_file_chunked(&self.client, dev_id).map_err(err_to_errno)?

        };
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.size = bytes.len() as u32;
            n.data = Some(bytes);
        }
        Ok(())
    }

    /// Finalizes an open pipelined streaming write for `ino` synchronously (used before
    /// random-access edits, non-zero truncate, or rename on the same inode).
    fn finish_active_write_for(&mut self, ino: u64) -> Result<(), i32> {
        let Some(w) = self.active_writes.remove(&ino) else {
            return Ok(());
        };
        match w.finish_sync() {
            Ok(total_bytes) => {
                if let Some(n) = self.nodes.get_mut(&ino) {
                    n.size = total_bytes as u32;
                    n.dirty = false;
                }
                Ok(())
            }
            Err(e) => {
                if let Some(n) = self.nodes.get_mut(&ino) {
                    if n.device_id.load(Ordering::Acquire) == 0 {
                        n.size = 0;
                    }
                    n.dirty = false;
                }
                Err(err_to_errno(e))
            }
        }
    }

    /// Non-blocking finalization for FUSE `flush` / `release` / `fsync`:
    /// replies asynchronously from the writer thread without stalling the FUSE event loop.
    fn flush_node_async(&mut self, ino: u64, reply: ReplyEmpty) {
        if let Some(w) = self.active_writes.remove(&ino) {
            let had_err = w.worker_err.lock().is_some();
            let total_bytes = w.finish_async(reply);
            if let Some(n) = self.nodes.get_mut(&ino) {
                if had_err && n.device_id.load(Ordering::Acquire) == 0 {
                    n.size = 0;
                } else {
                    n.size = total_bytes as u32;
                }
                n.dirty = false;
            }
            return;
        }
        let overlay_job = if let Some(n) = self.nodes.get_mut(&ino) {
            let fid = n.device_id.load(Ordering::Acquire);
            if fid != 0 && n.overlay_active {
                let patches: Vec<(u32, usize, Vec<u8>)> = std::mem::take(&mut n.overlay)
                    .into_iter()
                    .flat_map(|(cidx, ranges)| {
                        ranges.into_iter().map(move |(off, buf)| (cidx, off, buf))
                    })
                    .collect();
                let job = (fid, n.size, n.mode, n.mtime, patches);
                n.overlay_active = false;
                n.overlay_base_size = 0;
                n.dirty = false;
                Some(job)
            } else {
                None
            }
        } else {
            None
        };
        if let Some((fid, size, mode, mtime, mut patches)) = overlay_job {
            let client = Arc::clone(&self.client);
            let write_gate = Arc::clone(&self.write_gate);
            let control = Arc::clone(&self.control);
            std::thread::spawn(move || {
                let _io = control.begin_io();
                let res = execute_rewrite(
                    &client, &write_gate, &control, fid, size, mode, mtime, &patches,
                );
                for (_, _, mut b) in patches.drain(..) {
                    b.zeroize();
                }
                match res {
                    Ok(()) => reply.ok(),
                    Err(e) => {
                        log::warn!("FUSE rewrite_file(fid={}) failed: {}", fid, e);
                        reply.error(err_to_errno(e));
                    }
                }
            });
            return;
        }
        // Fallback (e.g., empty 0-byte `touch` file or random-offset edit): run off-loop under `write_gate`
        let (dirty, rel_path, mode, mtime, payload, node_dev_id) = {
            let Some(n) = self.nodes.get(&ino) else {
                reply.ok();
                return;
            };
            if !n.dirty || n.is_dir {
                reply.ok();
                return;
            }
            let buf = n.data.clone().unwrap_or_default();
            (
                n.dirty,
                n.rel_path.clone(),
                n.mode,
                n.mtime,
                buf,
                Arc::clone(&n.device_id),
            )
        };
        if !dirty {
            reply.ok();
            return;
        }
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.dirty = false;
            n.size = payload.len() as u32;
            if let Some(mut old) = n.data.take() {
                old.zeroize();
            }
        }

        let dev_path = self.device_path(&rel_path);
        let client = Arc::clone(&self.client);
        let write_gate = Arc::clone(&self.write_gate);
        let control = Arc::clone(&self.control);
        std::thread::spawn(move || {
            let _io = control.begin_io();
            let _gate = write_gate.lock().unwrap_or_else(|e| e.into_inner());
            let res = write_file_chunked(&client, &dev_path, mode, mtime, &payload);
            match res {
                Ok(dev_id) => {
                    node_dev_id.store(dev_id, Ordering::Release);
                    reply.ok();
                }
                Err(e) => reply.error(err_to_errno(e)),
            }
        });
    }

    fn flush_node(&mut self, ino: u64) -> Result<(), i32> {
        if self.active_writes.contains_key(&ino) {
            return self.finish_active_write_for(ino);
        }
        let overlay_job = if let Some(n) = self.nodes.get_mut(&ino) {
            let fid = n.device_id.load(Ordering::Acquire);
            if fid != 0 && n.overlay_active {
                let patches: Vec<(u32, usize, Vec<u8>)> = std::mem::take(&mut n.overlay)
                    .into_iter()
                    .flat_map(|(cidx, ranges)| {
                        ranges.into_iter().map(move |(off, buf)| (cidx, off, buf))
                    })
                    .collect();
                let job = (fid, n.size, n.mode, n.mtime, patches);
                n.overlay_active = false;
                n.overlay_base_size = 0;
                n.dirty = false;
                Some(job)
            } else {
                None
            }
        } else {
            None
        };
        if let Some((fid, size, mode, mtime, mut patches)) = overlay_job {
            let _io = self.control.begin_io();
            let res = execute_rewrite(
                &self.client,
                &self.write_gate,
                &self.control,
                fid,
                size,
                mode,
                mtime,
                &patches,
            );
            for (_, _, mut b) in patches.drain(..) {
                b.zeroize();
            }
            return res.map_err(err_to_errno);
        }
        let (dirty, rel_path, mode, mtime, payload) = {
            let n = self.nodes.get(&ino).ok_or(ENOENT)?;
            if !n.dirty || n.is_dir {
                return Ok(());
            }
            let buf = n.data.clone().unwrap_or_default();
            (n.dirty, n.rel_path.clone(), n.mode, n.mtime, buf)
        };
        if !dirty {
            return Ok(());
        }
        let _io = self.control.begin_io();
        let _gate = self.write_gate.lock().unwrap_or_else(|e| e.into_inner());
        let dev_path = self.device_path(&rel_path);
        let dev_id = write_file_chunked(&self.client, &dev_path, mode, mtime, &payload)
            .map_err(err_to_errno)?;
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.device_id.store(dev_id, Ordering::Release);
            n.size = payload.len() as u32;
            n.dirty = false;
            if let Some(mut old) = n.data.take() {
                old.zeroize();
            }
        }
        Ok(())
    }

    fn overlay_write(&mut self, ino: u64, start: usize, data: &[u8]) -> Result<(), i32> {
        if data.is_empty() { return Ok(()); }
        let Some(n) = self.nodes.get_mut(&ino) else { return Err(ENOENT); };
        if n.device_id.load(Ordering::Acquire) == 0 { return Err(EIO); }
        if !n.overlay_active {
            n.overlay_base_size = n.size;
            n.overlay_active = true;
        }
        let end = start + data.len();
        let first_chunk = (start / CHUNK_SIZE) as u32;
        let last_chunk = ((end - 1) / CHUNK_SIZE) as u32;
        for cidx in first_chunk..=last_chunk {
            let cstart = cidx as usize * CHUNK_SIZE;
            let seg_start = start.max(cstart);
            let seg_end = end.min(cstart + CHUNK_SIZE);
            if seg_end <= seg_start { continue; }
            let off = seg_start - cstart;
            let src = seg_start - start;
            let len = seg_end - seg_start;
            let ranges = n.overlay.entry(cidx).or_default();
            apply_overlay_ranges(ranges, off, &data[src..src + len]);
        }
        if end as u32 > n.size { n.size = end as u32; }
        n.mtime = now_unix();
        n.dirty = true;
        Ok(())
    }

    fn find_child(&self, parent: u64, name: &str) -> Option<u64> {
        let parent_node = self.nodes.get(&parent)?;
        let child_path = join_rel(&parent_node.rel_path, name);
        self.path_to_ino.get(&child_path).copied()
    }

    fn do_lookup(&mut self, parent: u64, name: &OsStr, reply: ReplyEntry) {
        if let Err(e) = self.ensure_unlocked() {
            reply.error(e);
            return;
        }
        let Some(name_str) = name.to_str() else {
            reply.error(ENOENT);
            return;
        };
        if let Some(ino) = self.find_child(parent, name_str) {
            if let Some(n) = self.nodes.get(&ino) {
                reply.entry(&TTL, &self.node_attr(n), 0);
                return;
            }
        }
        reply.error(ENOENT);
    }

    fn do_getattr(&mut self, ino: u64, reply: ReplyAttr) {
        if self.control.needs_wipe.swap(false, Ordering::AcqRel) {
            self.reset_to_root();
        }
        // Allow `stat` on the mountpoint root without triggering the password popup
        // (file managers & shell prompts stat the parent directory constantly).
        if ino == FUSE_ROOT_ID {
            if let Some(n) = self.nodes.get(&FUSE_ROOT_ID) {
                reply.attr(&TTL, &self.node_attr(n));
                return;
            }
        }
        if !self.control.is_unlocked() {
            self.maybe_wipe_locked_spool();
            if let Some(n) = self.locked_spool_nodes.get(&ino) {
                reply.attr(&TTL, &self.node_attr(n));
                return;
            }
            reply.error(ENOENT);
            return;
        }
        if let Some(n) = self.nodes.get(&ino) {
            reply.attr(&TTL, &self.node_attr(n));
        } else {
            reply.error(ENOENT);
        }
    }

    fn do_setattr(
        &mut self,
        ino: u64,
        mode: Option<u32>,
        size: Option<u64>,
        mtime: Option<TimeOrNow>,
        fh: Option<u64>,
        reply: ReplyAttr,
    ) {
        if ino == FUSE_ROOT_ID {
            if let Some(n) = self.nodes.get(&ino) {
                reply.attr(&TTL, &self.node_attr(n));
            }
            return;
        }
        if let Err(e) = self.ensure_unlocked() {
            reply.error(e);
            return;
        }

        if let Some(new_sz) = size {
            if new_sz == 0 {
                // Truncating to 0 bytes resets any in-progress write so a subsequent
                // sequential overwrite streams directly via `ActiveStreamWrite` instead
                // of buffering hundreds of MB in RAM `overlay`.
                self.active_writes.remove(&ino);
            } else {
                if self.active_writes.contains_key(&ino) {
                    let _ = self.finish_active_write_for(ino);
                }
                let is_new_file = self
                    .nodes
                    .get(&ino)
                    .map(|n| n.device_id.load(Ordering::Acquire) == 0)
                    .unwrap_or(true);
                if is_new_file {
                    if let Err(e) = self.ensure_loaded(ino) {
                        reply.error(e);
                        return;
                    }
                }
            }
        }

        let mut meta_changed = false;
        let mut need_flush = false;
        let (rel_path, new_mode, new_mtime, is_unflushed_new_file) = {
            let Some(n) = self.nodes.get_mut(&ino) else {
                reply.error(ENOENT);
                return;
            };
            if let Some(m) = mode {
                n.mode = m & 0o7777;
                meta_changed = true;
            }
            if let Some(mt) = mtime {
                n.mtime = match mt {
                    TimeOrNow::SpecificTime(t) => t
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or_else(|_| now_unix()),
                    TimeOrNow::Now => now_unix(),
                };
                meta_changed = true;
            }
            if let Some(new_sz) = size {
                if !n.is_dir {
                    let dev_id = n.device_id.load(Ordering::Acquire);
                    if new_sz == 0 {
                        for (_, ranges) in std::mem::take(&mut n.overlay) {
                            for (_, mut b) in ranges {
                                b.zeroize();
                            }
                        }
                        n.overlay_active = false;
                        n.overlay_base_size = 0;
                        if let Some(mut old) = n.data.take() {
                            old.zeroize();
                        }
                        n.data = Some(Vec::new());
                        n.size = 0;
                    } else if dev_id != 0 {
                        if !n.overlay_active {
                            n.overlay_base_size = n.size;
                            n.overlay_active = true;
                        }
                        let keys: Vec<u32> = n.overlay.keys().copied().collect();
                        for k in keys {
                            let cstart = k as u64 * CHUNK_SIZE as u64;
                            if cstart >= new_sz {
                                if let Some(ranges) = n.overlay.remove(&k) {
                                    for (_, mut b) in ranges { b.zeroize(); }
                                }
                            } else {
                                let keep = (new_sz - cstart) as usize;
                                if keep < CHUNK_SIZE {
                                    if let Some(ranges) = n.overlay.get_mut(&k) {
                                        truncate_overlay_ranges(ranges, keep);
                                    }
                                }
                            }
                        }
                        n.size = new_sz as u32;
                    } else {
                        let data = n.data.get_or_insert_with(Vec::new);
                        data.resize(new_sz as usize, 0);
                        n.size = new_sz as u32;
                    }
                    n.mtime = now_unix();
                    n.dirty = true;
                    if fh.is_none() {
                        need_flush = true;
                    }
                }
            }
            let unflushed_new = !n.is_dir && n.dirty && n.device_id.load(Ordering::Acquire) == 0;
            (n.rel_path.clone(), n.mode, n.mtime, unflushed_new)
        };

        if need_flush {
            if let Err(e) = self.flush_node(ino) {
                reply.error(e);
                return;
            }
        } else if meta_changed {
            // If a streaming write is still in progress on this inode (e.g. `fchmod`/`futimens`
            // during folder copy before `close()`), defer the device `setattr` until right after
            // `WRITE_END` instead of prematurely closing the stream mid-copy!
            let dev_path = self.device_path(&rel_path);
            if let Some(w) = self.active_writes.get(&ino) {
                *w.deferred_setattr.lock() = Some((dev_path, new_mode, new_mtime));
            } else if !is_unflushed_new_file {
                // If this is an existing committed file (not an unflushed new 0-byte file),
                // persist updated mode & mtime immediately.
                let _io = self.control.begin_io();
                let mut c = lock_meta(&self.client);
                if let Err(e) = c.setattr(&dev_path, new_mode, new_mtime) {
                    reply.error(err_to_errno(e));
                    return;
                }
            }
        }

        if let Some(n) = self.nodes.get(&ino) {
            reply.attr(&TTL, &self.node_attr(n));
        } else {
            reply.error(ENOENT);
        }
    }

    fn do_readdir(&mut self, ino: u64, offset: i64, mut reply: ReplyDirectory) {
        if let Err(e) = self.ensure_unlocked() {
            reply.error(e);
            return;
        }
        let Some(dir) = self.nodes.get(&ino) else {
            reply.error(ENOENT);
            return;
        };
        if !dir.is_dir {
            reply.error(ENOTDIR);
            return;
        }

        let mut entries: Vec<(u64, FileType, String)> = vec![
            (ino, FileType::Directory, ".".to_string()),
            (dir.parent, FileType::Directory, "..".to_string()),
        ];

        for n in self.nodes.values() {
            if n.ino != FUSE_ROOT_ID && n.parent == ino {
                let kind = if n.is_dir {
                    FileType::Directory
                } else {
                    FileType::RegularFile
                };
                entries.push((n.ino, kind, n.name.clone()));
            }
        }

        for (idx, (child_ino, kind, name)) in entries.into_iter().enumerate().skip(offset as usize) {
            if reply.add(child_ino, (idx + 1) as i64, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn do_mkdir(&mut self, parent: u64, name: &OsStr, mode: u32, reply: ReplyEntry) {
        if let Err(e) = self.ensure_unlocked() {
            reply.error(e);
            return;
        }
        let Some(name_str) = name.to_str() else {
            reply.error(EINVAL);
            return;
        };
        let Some(parent_node) = self.nodes.get(&parent) else {
            reply.error(ENOENT);
            return;
        };
        let rel = join_rel(&parent_node.rel_path, name_str);
        if self.path_to_ino.contains_key(&rel) {
            reply.error(EEXIST);
            return;
        }
        let perm = if mode == 0 { 0o700 } else { mode & 0o7777 };
        let mtime = now_unix();
        let dev_path = self.device_path(&rel);
        {
            let _io = self.control.begin_io();
            let mut c = lock_meta(&self.client);
            if let Err(e) = c.mkdir(&dev_path, perm, mtime) {
                reply.error(err_to_errno(e));
                return;
            }
        }

        let ino = self.next_ino;
        self.next_ino += 1;
        let node = Node {
            ino,
            parent,
            name: name_str.to_string(),
            rel_path: rel.clone(),
            device_id: Arc::new(AtomicU32::new(0)),
            is_dir: true,
            mode: perm,
            size: 0,
            mtime,
            data: None,
            dirty: false,
            overlay: BTreeMap::new(),
            overlay_active: false,
            overlay_base_size: 0,
        };
        let attr = self.node_attr(&node);
        self.path_to_ino.insert(rel, ino);
        self.nodes.insert(ino, node);
        reply.entry(&TTL, &attr, 0);
    }

    fn do_create(
        &mut self,
        req_pid: u32,
        parent: u64,
        name: &OsStr,
        mode: u32,
        reply: ReplyCreate,
    ) {
        if let Err(e) = self.ensure_unlocked() {
            reply.error(e);
            return;
        }
        let Some(name_str) = name.to_str() else {
            reply.error(EINVAL);
            return;
        };
        let Some(parent_node) = self.nodes.get(&parent) else {
            reply.error(ENOENT);
            return;
        };
        let rel = join_rel(&parent_node.rel_path, name_str);
        if self.path_to_ino.contains_key(&rel) {
            reply.error(EEXIST);
            return;
        }

        let perm = if mode == 0 { 0o600 } else { mode & 0o7777 };
        let mtime = now_unix();

        // Defer ESP32 write to the first `write()` (streaming) or `flush()`/`release()`
        // (for 0-byte `touch` files) so `create()` is instant (<0.01ms) and NEVER aborts
        // or blocks an ongoing parallel file copy!
        let ino = self.next_ino;
        self.next_ino += 1;
        let node = Node {
            ino,
            parent,
            name: name_str.to_string(),
            rel_path: rel.clone(),
            device_id: Arc::new(AtomicU32::new(0)),
            is_dir: false,
            mode: perm,
            size: 0,
            mtime,
            data: Some(Vec::new()),
            dirty: true,
            overlay: BTreeMap::new(),
            overlay_active: false,
            overlay_base_size: 0,
        };
        let attr = self.node_attr(&node);
        self.path_to_ino.insert(rel, ino);
        self.nodes.insert(ino, node);
        let fh = self.alloc_fh(ino, true, req_pid);
        reply.created(&TTL, &attr, 0, fh, fuser::consts::FOPEN_DIRECT_IO);
    }

    fn do_open(&mut self, req_pid: u32, ino: u64, flags: i32, reply: ReplyOpen) {
        if let Err(e) = self.ensure_unlocked() {
            reply.error(e);
            return;
        }
        let is_file = match self.nodes.get(&ino) {
            Some(n) if !n.is_dir => true,
            Some(_) => {
                reply.error(EINVAL);
                return;
            }
            None => {
                reply.error(ENOENT);
                return;
            }
        };
        let _ = is_file;
        let acc = flags & libc::O_ACCMODE;
        let writable = acc == libc::O_WRONLY || acc == libc::O_RDWR;
        if writable && (flags & libc::O_TRUNC) != 0 {
            self.active_writes.remove(&ino);
            if let Some(n) = self.nodes.get_mut(&ino) {
                for (_, ranges) in std::mem::take(&mut n.overlay) {
                    for (_, mut b) in ranges {
                        b.zeroize();
                    }
                }
                n.overlay_active = false;
                n.overlay_base_size = 0;
                if let Some(mut old) = n.data.take() {
                    old.zeroize();
                }
                n.data = Some(Vec::new());
                n.size = 0;
                n.mtime = now_unix();
                n.dirty = true;
            }
        }
        let fh = self.alloc_fh(ino, writable, req_pid);
        // Bypass the Linux kernel page cache so every read/write reaches the
        // daemon and ESP32 (no host-side caching of file contents).
        reply.opened(fh, fuser::consts::FOPEN_DIRECT_IO);
    }

    fn do_read(&mut self, ino: u64, offset: i64, size: u32, reply: ReplyData) {
        if let Err(e) = self.ensure_unlocked() {
            reply.error(e);
            return;
        }
        // Any read() is a file I/O operation and refreshes the session timer.
        self.control.touch_io();

        let start = offset.max(0) as usize;
        // CRITICAL: Never finalize an ongoing streaming write (`ActiveStreamWrite`) when a
        // background reader (Nautilus / GIO / MIME sniffer / thumbnailer) inspects a file
        // currently being copied into an open folder! Doing so prematurely terminates
        // `WRITE_END` mid-copy and forces the remaining hundreds of MB into RAM `overlay`.
        if let Some(w) = self.active_writes.get(&ino) {
            if size == 0 || start >= w.head_preview.len() {
                reply.data(&[]);
            } else {
                let end = (start + size as usize).min(w.head_preview.len());
                reply.data(&w.head_preview[start..end]);
            }
            return;
        }

        let (has_ram_data, dev_id, file_size) = {
            let Some(n) = self.nodes.get(&ino) else {
                reply.error(ENOENT);
                return;
            };
            if n.is_dir {
                reply.error(EINVAL);
                return;
            }
            (
                n.data.is_some(),
                n.device_id.load(Ordering::Acquire),
                n.size as usize,
            )
        };

        if start >= file_size || size == 0 {
            reply.data(&[]);
            return;
        }
        let end = (start + size as usize).min(file_size);

        // Dirty/edited new-file working buffer (not a read cache).
        if has_ram_data {
            if let Some(n) = self.nodes.get(&ino) {
                let data = n.data.as_deref().unwrap_or(&[]);
                let s = start.min(data.len());
                let e = end.min(data.len());
                reply.data(&data[s..e]);
                return;
            }
        }

        if dev_id == 0 {
            reply.data(&[]);
            return;
        }

        let first_chunk = (start / CHUNK_SIZE) as u32;
        let last_chunk = ((end - 1) / CHUNK_SIZE) as u32;
        let (overlay, overlay_base_size) = {
            let Some(n) = self.nodes.get(&ino) else {
                reply.error(ENOENT);
                return;
            };
            if n.overlay_active {
                let mut ov = Vec::new();
                for (&cidx, ranges) in n.overlay.range(first_chunk..=last_chunk) {
                    ov.push((cidx, ranges.clone()));
                }
                (ov, Some(n.overlay_base_size as usize))
            } else {
                (Vec::new(), None)
            }
        };

        self.read_worker.dispatch(ReadJob {
            ino,
            dev_id,
            file_size,
            start,
            end,
            overlay,
            overlay_base_size,
            reply,
        });
    }

    fn do_write(&mut self, ino: u64, fh: u64, offset: i64, data: &[u8], reply: ReplyWrite) {
        if let Err(e) = self.ensure_unlocked() {
            reply.error(e);
            return;
        }
        // Every write() refreshes the session timer, including small/random writes.
        self.control.touch_io();

        // Fail fast if the background streaming worker already encountered an SD/UART error:
        // never fall through to RAM buffering after a device write failure!
        if let Some(errno) = self
            .active_writes
            .get(&ino)
            .and_then(|w| *w.worker_err.lock())
        {
            reply.error(errno);
            return;
        }

        let start = offset.max(0) as usize;

        // Check if we can stream sequentially directly to ESP32 in 8 KB chunks so
        // file managers (Nautilus/Dolphin/cp) display smooth real-time copy progress,
        // even when multiple files are copied in parallel across volumes!
        let is_continuing_stream = self
            .active_writes
            .get(&ino)
            .map(|w| start == w.bytes_sent + w.pending.len())
            .unwrap_or(false);

        let can_start_stream = !is_continuing_stream
            && start == 0
            && self
                .nodes
                .get(&ino)
                .map(|n| !n.is_dir && n.size == 0 && !n.overlay_active)
                .unwrap_or(false);

        if is_continuing_stream || can_start_stream {
            if can_start_stream {
                let (rel_path, mode, mtime, node_dev_id) = {
                    let Some(n) = self.nodes.get(&ino) else {
                        reply.error(ENOENT);
                        return;
                    };
                    (
                        n.rel_path.clone(),
                        n.mode,
                        now_unix(),
                        Arc::clone(&n.device_id),
                    )
                };
                let dev_path = self.device_path(&rel_path);
                if let Some(n) = self.nodes.get_mut(&ino) {
                    if let Some(mut old) = n.data.take() {
                        old.zeroize();
                    }
                    n.mtime = mtime;
                    n.dirty = true;
                }
                let writer = ActiveStreamWrite::spawn(
                    fh,
                    dev_path,
                    mode,
                    mtime,
                    node_dev_id,
                    Arc::clone(&self.client),
                    Arc::clone(&self.write_gate),
                    self.multi_write,
                    Arc::clone(&self.control),
                );
                self.active_writes.insert(ino, writer);
            }

            let mut deferred_reply = Some(reply);
            if let Some(w) = self.active_writes.get_mut(&ino) {
                self.control.touch_io();
                w.append_preview(data);
                w.pending.extend_from_slice(data);
                if w.pending.len() >= CHUNK_SIZE {
                    let full_chunks = w.pending.len() / CHUNK_SIZE;
                    let mut offset_in_pending = 0usize;
                    for ci in 0..full_chunks {
                        let chunk =
                            w.pending[offset_in_pending..offset_in_pending + CHUNK_SIZE].to_vec();
                        let is_last_in_batch = ci + 1 == full_chunks;
                        // Defer ReplyWrite until this request's final chunk is actually on
                        // ESP32. This gives natural backpressure with queue depth <= 1 chunk,
                        // so Ctrl+C / file-manager Cancel never waits for a large batch.
                        let chunk_reply = if is_last_in_batch {
                            deferred_reply.take().map(|r| (r, data.len() as u32))
                        } else {
                            None
                        };
                        if let Err(e) = w.enqueue_chunk(chunk, chunk_reply) {
                            self.active_writes.remove(&ino);
                            if let Some(r) = deferred_reply.take() {
                                r.error(err_to_errno(e));
                            }
                            return;
                        }
                        offset_in_pending += CHUNK_SIZE;
                    }
                    if offset_in_pending > 0 {
                        w.pending[..offset_in_pending].zeroize();
                        w.pending.drain(..offset_in_pending);
                    }
                }
                let new_len = (w.bytes_sent + w.pending.len()) as u32;
                if let Some(n) = self.nodes.get_mut(&ino) {
                    n.size = new_len;
                    n.mtime = now_unix();
                    n.dirty = true;
                }
            }
            if let Some(r) = deferred_reply {
                r.written(data.len() as u32);
            }
            return;
        }

        // Fallback for non-sequential / random-offset writes: finalize any active stream
        // for this inode first, then apply in-memory random-access edit and flush on close.
        if self.active_writes.contains_key(&ino) {
            if let Err(e) = self.finish_active_write_for(ino) {
                reply.error(e);
                return;
            }
        }
        let fallback_dev_id = self
            .nodes
            .get(&ino)
            .map(|n| n.device_id.load(Ordering::Acquire))
            .unwrap_or(0);
        if fallback_dev_id != 0 {
            match self.overlay_write(ino, start, data) {
                Ok(()) => reply.written(data.len() as u32),
                Err(e) => reply.error(e),
            }
            return;
        }
        if let Err(e) = self.ensure_loaded(ino) {
            reply.error(e);
            return;
        }
        let Some(n) = self.nodes.get_mut(&ino) else {
            reply.error(ENOENT);
            return;
        };
        let buf = n.data.get_or_insert_with(Vec::new);
        let end = start + data.len();
        if end > buf.len() {
            buf.resize(end, 0);
        }
        buf[start..end].copy_from_slice(data);
        n.size = buf.len() as u32;
        n.mtime = now_unix();
        n.dirty = true;
        reply.written(data.len() as u32);
    }

    fn do_flush(&mut self, req_pid: u32, ino: u64, fh: u64, reply: ReplyEmpty) {
        if !self.control.is_unlocked() {
            reply.error(EACCES);
            return;
        }
        let (writable, owner_tgid) = self
            .open_handles
            .get(&fh)
            .map(|h| (h.writable, h.owner_tgid))
            .unwrap_or((false, 0));
        // Closing a read-only file descriptor MUST NEVER flush or finalize an active write!
        if !writable {
            reply.ok();
            return;
        }
        // CRITICAL: When Nautilus (or any app) has a writer `fd` open with `O_CLOEXEC` and
        // `fork()`s a child process (e.g. `bwrap`/`glycin` thumbnailer for the open folder),
        // the child inherits the same kernel `struct file` (identical `fh`!) and closes it on
        // `execve()` (`do_close_on_exec` -> `filp_close` -> `fuse_flush`) while the parent
        // copy thread is still actively streaming! Ignore `flush()` from any forked child
        // process (`caller_tgid != owner_tgid`); `release()` still guarantees cleanup if
        // ownership was handed off and the parent exited first.
        if owner_tgid != 0 {
            let caller_tgid = process_tgid(req_pid);
            if caller_tgid != 0 && caller_tgid != owner_tgid {
                reply.ok();
                return;
            }
        }
        if let Some(w) = self.active_writes.get(&ino) {
            if w.owner_fh != fh {
                reply.ok();
                return;
            }
            // Also guard against same-process `dup() + close()` while another writable fd
            // to this file remains open in `owner_tgid`.
            if owner_tgid != 0 {
                let still_open = self
                    .nodes
                    .get(&ino)
                    .map(|n| process_still_has_writable_fd(owner_tgid, &n.rel_path))
                    .unwrap_or(false);
                if still_open {
                    self.control.touch_io();
                    w.sync_async(reply);
                    return;
                }
            }
        } else if self.has_other_writable_fh(ino, fh) {
            reply.ok();
            return;
        }
        self.control.touch_io();
        self.flush_node_async(ino, reply);
    }

    fn do_release(&mut self, ino: u64, fh: u64, reply: ReplyEmpty) {
        let was_writable = self
            .open_handles
            .remove(&fh)
            .map(|h| h.writable)
            .unwrap_or(false);
        if !self.control.is_unlocked() || !was_writable {
            reply.ok();
            return;
        }
        if let Some(w) = self.active_writes.get(&ino) {
            if w.owner_fh != fh {
                reply.ok();
                return;
            }
        } else if self.has_other_writable_fh(ino, fh) {
            reply.ok();
            return;
        }
        self.control.touch_io();
        self.flush_node_async(ino, reply);
    }

    fn do_fsync(&mut self, ino: u64, fh: u64, reply: ReplyEmpty) {
        if !self.control.is_unlocked() {
            reply.error(EACCES);
            return;
        }
        if !self.is_writable_fh(fh) {
            reply.ok();
            return;
        }
        // Mid-copy `fsync()` / `fdatasync()` must wait for queued 8 KB chunks to hit ESP32
        // WITHOUT calling `WRITE_END` (which would prematurely seal the stream and force
        // subsequent writes into RAM `overlay`).
        if let Some(w) = self.active_writes.get(&ino) {
            if w.owner_fh == fh {
                self.control.touch_io();
                w.sync_async(reply);
            } else {
                reply.ok();
            }
            return;
        }
        self.control.touch_io();
        self.flush_node_async(ino, reply);
    }

    fn do_unlink(&mut self, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        if let Err(e) = self.ensure_unlocked() {
            reply.error(e);
            return;
        }
        let Some(name_str) = name.to_str() else {
            reply.error(ENOENT);
            return;
        };
        let Some(ino) = self.find_child(parent, name_str) else {
            reply.error(ENOENT);
            return;
        };
        let (rel, dev_id) = match self.nodes.get(&ino) {
            Some(n) if !n.is_dir => (n.rel_path.clone(), n.device_id.load(Ordering::Acquire)),
            Some(_) => {
                reply.error(EACCES);
                return;
            }
            None => {
                reply.error(ENOENT);
                return;
            }
        };
        self.active_writes.remove(&ino);
        if dev_id != 0 {
            let _io = self.control.begin_io();
            let dev_path = self.device_path(&rel);
            let mut c = lock_meta(&self.client);
            if let Err(e) = c.delete(&dev_path) {
                if !matches!(e, VaultError::NotFound) {
                    reply.error(err_to_errno(e));
                    return;
                }
            }
        }
        self.path_to_ino.remove(&rel);
        self.nodes.remove(&ino);
        reply.ok();
    }

    fn do_rmdir(&mut self, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        if let Err(e) = self.ensure_unlocked() {
            reply.error(e);
            return;
        }
        let Some(name_str) = name.to_str() else {
            reply.error(ENOENT);
            return;
        };
        let Some(ino) = self.find_child(parent, name_str) else {
            reply.error(ENOENT);
            return;
        };
        let rel = match self.nodes.get(&ino) {
            Some(n) if n.is_dir => n.rel_path.clone(),
            Some(_) => {
                reply.error(ENOTDIR);
                return;
            }
            None => {
                reply.error(ENOENT);
                return;
            }
        };
        if self
            .nodes
            .values()
            .any(|n| n.ino != FUSE_ROOT_ID && n.parent == ino)
        {
            reply.error(ENOTEMPTY);
            return;
        }
        self.active_writes.remove(&ino);
        let dev_path = self.device_path(&rel);
        {
            let _io = self.control.begin_io();
            let mut c = lock_meta(&self.client);
            if let Err(e) = c.delete(&dev_path) {
                reply.error(err_to_errno(e));
                return;
            }
        }
        self.path_to_ino.remove(&rel);
        self.nodes.remove(&ino);
        reply.ok();
    }

    fn do_rename(
        &mut self,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        reply: ReplyEmpty,
    ) {
        if let Err(e) = self.ensure_unlocked() {
            reply.error(e);
            return;
        }
        let (Some(old_name), Some(new_name)) = (name.to_str(), newname.to_str()) else {
            reply.error(EINVAL);
            return;
        };
        let Some(src_ino) = self.find_child(parent, old_name) else {
            reply.error(ENOENT);
            return;
        };
        let Some(new_parent_node) = self.nodes.get(&newparent) else {
            reply.error(ENOENT);
            return;
        };
        let old_rel = self.nodes[&src_ino].rel_path.clone();
        let new_rel = join_rel(&new_parent_node.rel_path, new_name);

        let _ = self.flush_node(src_ino);

        let dev_old = self.device_path(&old_rel);
        let dev_new = self.device_path(&new_rel);
        {
            let _io = self.control.begin_io();
            let mut c = lock_meta(&self.client);
            if let Err(e) = c.rename(&dev_old, &dev_new) {
                reply.error(err_to_errno(e));
                return;
            }
        }

        if let Some(existing_ino) = self.path_to_ino.remove(&new_rel) {
            if existing_ino != src_ino {
                self.nodes.remove(&existing_ino);
            }
        }

        let is_dir = self.nodes[&src_ino].is_dir;
        self.path_to_ino.remove(&old_rel);
        self.path_to_ino.insert(new_rel.clone(), src_ino);
        if let Some(n) = self.nodes.get_mut(&src_ino) {
            n.parent = newparent;
            n.name = new_name.to_string();
            n.rel_path = new_rel.clone();
        }

        if is_dir {
            let old_prefix = format!("{}/", old_rel);
            let new_prefix = format!("{}/", new_rel);
            let updates: Vec<(u64, String, String)> = self
                .nodes
                .values()
                .filter(|n| n.rel_path.starts_with(&old_prefix))
                .map(|n| {
                    let updated = format!("{}{}", new_prefix, &n.rel_path[old_prefix.len()..]);
                    (n.ino, n.rel_path.clone(), updated)
                })
                .collect();
            for (ino, old_p, new_p) in updates {
                self.path_to_ino.remove(&old_p);
                self.path_to_ino.insert(new_p.clone(), ino);
                if let Some(n) = self.nodes.get_mut(&ino) {
                    n.rel_path = new_p;
                }
            }
        }

        reply.ok();
    }
}

impl Filesystem for EspVaultFs {
    fn init(&mut self, _req: &Request<'_>, config: &mut KernelConfig) -> Result<(), libc::c_int> {
        // Negotiate one UART chunk (8 KiB) per FUSE write request. fuser otherwise
        // advertises max_write=16 MiB and the kernel sends up to ~1 MiB per write;
        // that queued 128 encrypted chunks and made Ctrl+C / Cancel take 10-15 s.
        let _ = config.set_max_write(CHUNK_SIZE as u32);
        Ok(())
    }

    fn lookup(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
        // Ignore background desktop volume-monitor & indexer probes while locked
        if !self.control.is_unlocked() {
            if let Some(n) = name.to_str() {
                if matches!(
                    n,
                    ".xdg-volume-info"
                        | "autorun.inf"
                        | ".DS_Store"
                        | ".directory"
                        | ".hidden"
                        | "folder.jpg"
                        | "cover.jpg"
                ) || n.starts_with(".Trash")
                {
                    reply.error(ENOENT);
                    return;
                }
            }
            if classify_locked_caller(req.pid()) == LockedCallerPolicy::FailFastWithPrompt {
                self.inner.lock().spool_lookup(parent, name, reply);
                return;
            }
        }
        let name_owned = name.to_os_string();
        self.with_unlocked(
            req.pid(),
            reply,
            |r, e| r.error(e),
            move |fs, r| fs.do_lookup(parent, &name_owned, r),
        );
    }

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
        self.inner.lock().do_getattr(ino, reply);
    }

    fn setattr(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<u64>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        if ino == FUSE_ROOT_ID {
            self.inner
                .lock()
                .do_setattr(ino, mode, size, mtime, fh, reply);
            return;
        }
        if !self.control.is_unlocked() {
            let mut fs = self.inner.lock();
            if fs.locked_spool_nodes.contains_key(&ino) {
                let mut bytes_delta: isize = 0;
                if let Some(n) = fs.locked_spool_nodes.get_mut(&ino) {
                    if let Some(m) = mode {
                        n.mode = m & 0o7777;
                    }
                    if let Some(mt) = mtime {
                        n.mtime = match mt {
                            TimeOrNow::SpecificTime(t) => t
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_secs())
                                .unwrap_or_else(|_| now_unix()),
                            TimeOrNow::Now => now_unix(),
                        };
                    }
                    if let Some(new_sz) = size {
                        if !n.is_dir && (new_sz as usize) <= MAX_LOCKED_SPOOL_BYTES {
                            let buf = n.data.get_or_insert_with(Vec::new);
                            let old_len = buf.len();
                            let new_len = new_sz as usize;
                            if new_len < old_len {
                                buf[new_len..].zeroize();
                                buf.truncate(new_len);
                                bytes_delta = -((old_len - new_len) as isize);
                            } else if new_len > old_len {
                                buf.resize(new_len, 0);
                                bytes_delta = (new_len - old_len) as isize;
                            }
                            n.size = new_len as u32;
                        }
                    }
                }
                if bytes_delta < 0 {
                    fs.locked_spool_bytes = fs
                        .locked_spool_bytes
                        .saturating_sub((-bytes_delta) as usize);
                } else if bytes_delta > 0 {
                    fs.locked_spool_bytes = fs
                        .locked_spool_bytes
                        .saturating_add(bytes_delta as usize);
                }
                if let Some(n_ro) = fs.locked_spool_nodes.get(&ino) {
                    reply.attr(&TTL, &fs.node_attr(n_ro));
                } else {
                    reply.error(ENOENT);
                }
                return;
            }
        }
        self.with_unlocked(
            req.pid(),
            reply,
            |r, e| r.error(e),
            move |fs, r| fs.do_setattr(ino, mode, size, mtime, fh, r),
        );
    }

    fn readdir(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        reply: ReplyDirectory,
    ) {
        if is_background_indexer(req.pid()) {
            reply.ok();
            return;
        }
        if !self.control.is_unlocked() {
            match classify_locked_caller(req.pid()) {
                LockedCallerPolicy::FailFastSilent => {
                    // Volume monitors (gvfs-udisks2) opendir every mount at login; return
                    // empty listing immediately without prompting or hanging login.
                    reply.ok();
                    return;
                }
                LockedCallerPolicy::FailFastWithPrompt => {
                    if let Some(ref cb) = self.on_locked_access {
                        let _ = cb();
                    }
                    reply.ok();
                    return;
                }
                LockedCallerPolicy::FreezeAndPrompt => {}
            }
        }
        self.with_unlocked(
            req.pid(),
            reply,
            |r, e| r.error(e),
            move |fs, r| fs.do_readdir(ino, offset, r),
        );
    }

    fn mkdir(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        if !self.control.is_unlocked()
            && classify_locked_caller(req.pid()) == LockedCallerPolicy::FailFastWithPrompt
        {
            let visible = self
                .on_locked_access
                .as_ref()
                .map(|cb| cb())
                .unwrap_or(false);
            if !self.control.is_unlocked() {
                if visible {
                    self.inner.lock().spool_mkdir(parent, name, mode, reply);
                } else {
                    reply.error(EACCES);
                }
                return;
            }
        }
        let name_owned = name.to_os_string();
        self.with_unlocked(
            req.pid(),
            reply,
            |r, e| r.error(e),
            move |fs, r| fs.do_mkdir(parent, &name_owned, mode, r),
        );
    }

    fn create(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let pid = req.pid();
        if !self.control.is_unlocked()
            && classify_locked_caller(pid) == LockedCallerPolicy::FailFastWithPrompt
        {
            let visible = self
                .on_locked_access
                .as_ref()
                .map(|cb| cb())
                .unwrap_or(false);
            if !self.control.is_unlocked() {
                if visible {
                    self.inner
                        .lock()
                        .spool_create(pid, parent, name, mode, reply);
                } else {
                    reply.error(EACCES);
                }
                return;
            }
        }
        let name_owned = name.to_os_string();
        self.with_unlocked(
            pid,
            reply,
            |r, e| r.error(e),
            move |fs, r| fs.do_create(pid, parent, &name_owned, mode, r),
        );
    }

    fn open(&mut self, req: &Request<'_>, ino: u64, flags: i32, reply: ReplyOpen) {
        let pid = req.pid();
        if is_background_indexer(pid) {
            reply.error(EACCES);
            return;
        }
        if !self.control.is_unlocked()
            && classify_locked_caller(pid) == LockedCallerPolicy::FailFastWithPrompt
        {
            let mut fs = self.inner.lock();
            if fs.locked_spool_nodes.contains_key(&ino) {
                let acc = flags & libc::O_ACCMODE;
                let writable = acc == libc::O_WRONLY || acc == libc::O_RDWR;
                let fh = fs.alloc_fh(ino, writable, pid);
                reply.opened(fh, fuser::consts::FOPEN_DIRECT_IO);
                return;
            }
        }
        self.with_unlocked(
            pid,
            reply,
            |r, e| r.error(e),
            move |fs, r| fs.do_open(pid, ino, flags, r),
        );
    }

    fn read(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        if is_background_indexer(req.pid()) {
            reply.error(EACCES);
            return;
        }
        if !self.control.is_unlocked()
            && classify_locked_caller(req.pid()) == LockedCallerPolicy::FailFastWithPrompt
        {
            let fs = self.inner.lock();
            if let Some(n) = fs.locked_spool_nodes.get(&ino) {
                let data = n.data.as_deref().unwrap_or(&[]);
                let start = (offset.max(0) as usize).min(data.len());
                let end = (start + size as usize).min(data.len());
                reply.data(&data[start..end]);
                return;
            }
        }
        self.inner.lock().do_read(ino, offset, size, reply);
    }

    fn write(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        let mut fs = self.inner.lock();
        if !self.control.is_unlocked() && fs.locked_spool_nodes.contains_key(&ino) {
            let _ = fs.spool_write(ino, offset, data, reply);
            return;
        }
        fs.do_write(ino, fh, offset, data, reply);
    }

    fn flush(
        &mut self,
        req: &Request<'_>,
        ino: u64,
        fh: u64,
        _lock_owner: u64,
        reply: ReplyEmpty,
    ) {
        let mut fs = self.inner.lock();
        if !self.control.is_unlocked() && fs.locked_spool_nodes.contains_key(&ino) {
            reply.ok();
            return;
        }
        fs.do_flush(req.pid(), ino, fh, reply);
    }

    fn release(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let mut fs = self.inner.lock();
        if !self.control.is_unlocked() && fs.locked_spool_nodes.contains_key(&ino) {
            fs.open_handles.remove(&fh);
            reply.ok();
            return;
        }
        fs.do_release(ino, fh, reply);
    }

    fn fsync(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let mut fs = self.inner.lock();
        if !self.control.is_unlocked() && fs.locked_spool_nodes.contains_key(&ino) {
            reply.ok();
            return;
        }
        fs.do_fsync(ino, fh, reply);
    }

    fn unlink(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        if !self.control.is_unlocked()
            && classify_locked_caller(req.pid()) == LockedCallerPolicy::FailFastWithPrompt
        {
            self.inner.lock().spool_unlink(parent, name, reply);
            return;
        }
        let name_owned = name.to_os_string();
        self.with_unlocked(
            req.pid(),
            reply,
            |r, e| r.error(e),
            move |fs, r| fs.do_unlink(parent, &name_owned, r),
        );
    }

    fn rmdir(&mut self, req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        let name_owned = name.to_os_string();
        self.with_unlocked(
            req.pid(),
            reply,
            |r, e| r.error(e),
            move |fs, r| fs.do_rmdir(parent, &name_owned, r),
        );
    }

    fn rename(
        &mut self,
        req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        _flags: u32,
        reply: ReplyEmpty,
    ) {
        if !self.control.is_unlocked()
            && classify_locked_caller(req.pid()) == LockedCallerPolicy::FailFastWithPrompt
        {
            self.inner
                .lock()
                .spool_rename(parent, name, newparent, newname, reply);
            return;
        }
        let old_owned = name.to_os_string();
        let new_owned = newname.to_os_string();
        self.with_unlocked(
            req.pid(),
            reply,
            |r, e| r.error(e),
            move |fs, r| fs.do_rename(parent, &old_owned, newparent, &new_owned, r),
        );
    }

    fn statfs(&mut self, _req: &Request<'_>, _ino: u64, reply: ReplyStatfs) {
        // Lock-free cached SD capacity: prevents Nautilus/gvfs volume monitors
        // from spamming serial UART round-trips and stalling the file manager UI!
        let bsize = 4096u32;
        let total_bytes = self.control.sd_total_bytes.load(Ordering::Relaxed);
        let used_bytes = self.control.sd_used_bytes.load(Ordering::Relaxed);
        let total_blocks = (total_bytes / bsize as u64).max(1024);
        let used_blocks = used_bytes / bsize as u64;
        let free_blocks = total_blocks.saturating_sub(used_blocks);
        reply.statfs(
            total_blocks,
            free_blocks,
            free_blocks,
            100_000,
            99_000,
            bsize,
            255,
            bsize,
        );
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn split_parent_name(rel: &str) -> (String, String) {
    match rel.rsplit_once('/') {
        Some((p, n)) => (p.to_string(), n.to_string()),
        None => (String::new(), rel.to_string()),
    }
}

fn join_rel(parent: &str, name: &str) -> String {
    if parent.is_empty() {
        name.to_string()
    } else {
        format!("{}/{}", parent, name)
    }
}

fn err_to_errno_ref(e: &VaultError) -> i32 {
    match e {
        VaultError::NotFound => ENOENT,
        VaultError::AlreadyExists => EEXIST,
        VaultError::NotEmpty => ENOTEMPTY,
        VaultError::Locked | VaultError::AuthFailed => EACCES,
        VaultError::InvalidArgs => EINVAL,
        _ => EIO,
    }
}

fn err_to_errno(e: VaultError) -> i32 {
    err_to_errno_ref(&e)
}
