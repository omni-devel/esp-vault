use esp_vault_core::protocol::CHUNK_SIZE;
use esp_vault_core::{VaultClient, VaultEntry, VaultError};
use fuser::{
    FileAttr, FileType, Filesystem, KernelConfig, ReplyAttr, ReplyCreate, ReplyData,
    ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request,
    TimeOrNow, FUSE_ROOT_ID,
};
use libc::{EACCES, EEXIST, EINVAL, EIO, ENOENT, ENOTDIR, ENOTEMPTY};
use parking_lot::{Condvar, Mutex, MutexGuard};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Mutex as StdMutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use zeroize::Zeroize;

const TTL: Duration = Duration::from_secs(10);


/// Number of metadata operations (mkdir/unlink/rename/setattr/index reload) currently waiting
/// for the single shared UART link. Bulk transfers yield to them so the (single-threaded)
/// FUSE event loop is never stuck behind a long file copy and the desktop never freezes.
static META_PENDING: AtomicUsize = AtomicUsize::new(0);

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
        let res = {
            let mut c = lock_bulk(client);
            let r = c.read_chunk(file_id, chunk_idx);
            MutexGuard::unlock_fair(c);
            r
        };
        let (chunk, _total, is_last) = res?;
        data.extend_from_slice(&chunk);
        if is_last {
            break;
        }
        chunk_idx += 1;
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
    for (idx, chunk) in data.chunks(CHUNK_SIZE).enumerate() {
        let mut c = lock_bulk(client);
        let r = c.write_chunk(file_id, idx as u32, chunk);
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

pub type UnlockCallback = Arc<dyn Fn() + Send + Sync>;

/// RAII guard that marks an active FUSE read/write transfer so the daemon
/// never auto-locks the vault mid-transfer and automatically extends the session.
pub struct IoActivityGuard {
    control: Arc<VaultFsControl>,
}

impl Drop for IoActivityGuard {
    fn drop(&mut self) {
        self.control.touch_io();
        self.control.active_io.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Shared lock & telemetry handle allowing lock-free `statfs`, blocking-until-unlock
/// on locked mountpoint access, I/O activity tracking, and instant lock/unlock transitions.
pub struct VaultFsControl {
    unlocked: AtomicBool,
    needs_wipe: AtomicBool,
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
        self.touch_io();
        IoActivityGuard {
            control: Arc::clone(self),
        }
    }

    pub fn touch_io(&self) {
        self.last_io_unix.store(now_unix(), Ordering::Relaxed);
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
        self.needs_reload.store(true, Ordering::Release);
        self.unlocked.store(true, Ordering::Release);
        let mut g = self.wait_gen.lock();
        *g = g.wrapping_add(1);
        self.wait_cv.notify_all();
    }

    /// Wakes all frozen FUSE operations immediately (e.g., user cancelled password prompt
    /// or unplugged ESP32) so they return `EACCES` instead of hanging until timeout.
    pub fn cancel_waiters(&self) {
        let mut g = self.wait_gen.lock();
        *g = g.wrapping_add(1);
        self.wait_cv.notify_all();
    }

    pub fn set_locked(&self) {
        self.unlocked.store(false, Ordering::Release);
        self.needs_reload.store(false, Ordering::Release);
        *self.preloaded_entries.lock() = None;
        self.needs_wipe.store(true, Ordering::Release);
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
    data: Option<Vec<u8>>, // decrypted cache in RAM (zeroized on Drop)
    dirty: bool,
}

impl Drop for Node {
    fn drop(&mut self) {
        if let Some(ref mut d) = self.data {
            d.zeroize();
        }
    }
}

enum WriteJob {
    Chunk {
        chunk_idx: u32,
        data: Vec<u8>,
        reply: Option<(ReplyWrite, u32)>,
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

/// Non-blocking background stream writer:
/// NEVER blocks the FUSE event-loop thread! `ReplyWrite` is deferred until the
/// request's final chunk has actually been written to ESP32, which provides
/// natural backpressure with a queue depth of at most one chunk. Dropping an
/// unfinished stream (unlink/rmdir/lock) sets `cancel`, discards queued chunks
/// and aborts the partial write on the device. Acquires the shared `write_gate`
/// across the full `write_begin -> write_chunk* -> write_end/abort` transaction
/// so parallel copies across multiple files/volumes never abort each other.
struct ActiveStreamWrite {
    chunks_sent: u32,
    bytes_sent: usize,
    pending: Vec<u8>,
    cancel: Arc<AtomicBool>,
    tx: Option<Sender<WriteJob>>,
}

impl ActiveStreamWrite {
    fn spawn(
        ino: u64,
        dev_path: String,
        mode: u32,
        mtime: u64,
        node_dev_id: Arc<AtomicU32>,
        client: Arc<Mutex<VaultClient>>,
        write_gate: Arc<StdMutex<()>>,
        control: Arc<VaultFsControl>,
        chunk_cache: Arc<Mutex<ChunkCache>>,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<WriteJob>();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let io_guard = control.begin_io();
        let worker_control = Arc::clone(&control);

        std::thread::spawn(move || {
            let _io_guard = io_guard;
            // Serialize the entire ESP32 write transaction (write_begin..write_end)
            // against any other parallel file copy on this or another mounted volume.
            let _gate = write_gate.lock().unwrap_or_else(|e| e.into_inner());
            let mut failed: Option<VaultError> = None;
            let mut write_started = false;
            let mut device_completed = false;
            let mut file_id = 0u32;

            if worker_cancel.load(Ordering::Acquire) {
                failed = Some(VaultError::DeviceIo);
            } else {
                worker_control.touch_io();
                let mut c = lock_bulk(&client);
                match c.write_begin(&dev_path, mode, mtime) {
                    Ok(id) => {
                        file_id = id;
                        write_started = true;
                        node_dev_id.store(id, Ordering::Release);
                    }
                    Err(e) => {
                        log::warn!("FUSE write_begin({}) failed: {}", dev_path, e);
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
                                Ok(()) => {
                                    chunk_cache.lock().insert(ino, chunk_idx, data.clone());
                                }
                                Err(e) => {
                                    log::warn!(
                                        "FUSE write_chunk({}, chunk={}) failed: {}",
                                        dev_path,
                                        chunk_idx,
                                        e
                                    );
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
            chunks_sent: 0,
            bytes_sent: 0,
            pending: Vec::with_capacity(CHUNK_SIZE * 2),
            cancel,
            tx: Some(tx),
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
        chunk_cache: Arc<Mutex<ChunkCache>>,
        prefetch_tx: SyncSender<PrefetchReq>,
    ) -> Self {
        let (tx, rx) = mpsc::channel::<ReadJob>();
        std::thread::spawn(move || {
            while let Ok(job) = rx.recv() {
                if !control.is_unlocked() {
                    job.reply.error(EACCES);
                    continue;
                }
                let _io = control.begin_io();
                let total_chunks = ((job.file_size + CHUNK_SIZE - 1) / CHUNK_SIZE) as u32;
                let mut out = Vec::with_capacity(job.end.saturating_sub(job.start));
                let mut pos = job.start;
                let mut last_chunk_read = 0u32;
                let mut err_no: Option<i32> = None;

                while pos < job.end {
                    let chunk_idx = (pos / CHUNK_SIZE) as u32;
                    let in_chunk_off = pos % CHUNK_SIZE;
                    last_chunk_read = chunk_idx;

                    let cached_hit = chunk_cache
                        .lock()
                        .get(job.ino, chunk_idx)
                        .map(|s| s.to_vec());

                    let chunk_buf = match cached_hit {
                        Some(b) => b,
                        None => {
                            control.touch_io();
                            let res = {
                                let mut c = lock_bulk(&client);
                                let r = c.read_chunk(job.dev_id, chunk_idx);
                                MutexGuard::unlock_fair(c);
                                r
                            };
                            match res {
                                Ok((chunk_data, _total_sz, _is_last)) => {
                                    chunk_cache.lock().insert(
                                        job.ino,
                                        chunk_idx,
                                        chunk_data.clone(),
                                    );
                                    chunk_data
                                }
                                Err(e) => {
                                    log::warn!(
                                        "FUSE read_chunk(file_id={}, chunk={}) failed: {}",
                                        job.dev_id,
                                        chunk_idx,
                                        e
                                    );
                                    err_no = Some(err_to_errno(e));
                                    break;
                                }
                            }
                        }
                    };

                    if in_chunk_off >= chunk_buf.len() {
                        break;
                    }
                    let avail = chunk_buf.len() - in_chunk_off;
                    let take = (job.end - pos).min(avail);
                    out.extend_from_slice(&chunk_buf[in_chunk_off..in_chunk_off + take]);
                    pos += take;
                    if take == 0 {
                        break;
                    }
                }

                if let Some(e) = err_no {
                    job.reply.error(e);
                } else {
                    if last_chunk_read + 1 < total_chunks {
                        let _ = prefetch_tx.try_send(PrefetchReq {
                            ino: job.ino,
                            file_id: job.dev_id,
                            start_chunk: last_chunk_read + 1,
                            count: 2,
                            total_chunks,
                        });
                    }
                    job.reply.data(&out);
                }
                out.zeroize();
            }
        });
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

struct PrefetchReq {
    ino: u64,
    file_id: u32,
    start_chunk: u32,
    count: u32,
    total_chunks: u32,
}

/// Asynchronous read-ahead worker thread that pre-fetches upcoming 8 KB chunks
/// into the shared zeroized `ChunkCache` while the caller processes the current chunk.
struct PrefetchWorker {
    tx: Option<SyncSender<PrefetchReq>>,
    handle: Option<JoinHandle<()>>,
}

impl PrefetchWorker {
    fn spawn(
        client: Arc<Mutex<VaultClient>>,
        control: Arc<VaultFsControl>,
        chunk_cache: Arc<Mutex<ChunkCache>>,
    ) -> Self {
        let (tx, rx) = mpsc::sync_channel::<PrefetchReq>(4);
        let handle = std::thread::spawn(move || {
            while let Ok(req) = rx.recv() {
                if !control.is_unlocked() {
                    continue;
                }
                let _io = control.begin_io();
                for offset in 0..req.count {
                    let cidx = req.start_chunk + offset;
                    if cidx >= req.total_chunks || !control.is_unlocked() {
                        break;
                    }
                    if chunk_cache.lock().get(req.ino, cidx).is_some() {
                        continue;
                    }
                    // Yield to foreground FUSE calls if UART client is busy
                    let Some(mut guard) = (if META_PENDING.load(Ordering::Acquire) > 0 { None } else { client.try_lock() }) else {
                        break;
                    };
                    control.touch_io();
                    match guard.read_chunk(req.file_id, cidx) {
                        Ok((data, _total, is_last)) => {
                            drop(guard);
                            if control.is_unlocked() {
                                chunk_cache.lock().insert(req.ino, cidx, data);
                            }
                            if is_last {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        });
        Self {
            tx: Some(tx),
            handle: Some(handle),
        }
    }

    fn request(&self, req: PrefetchReq) {
        if let Some(ref tx) = self.tx {
            let _ = tx.try_send(req);
        }
    }

    fn sender(&self) -> SyncSender<PrefetchReq> {
        self.tx.as_ref().unwrap().clone()
    }
}

impl Drop for PrefetchWorker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Bounded multi-chunk RAM cache (up to 2048 x 8 KB = 16 MB) so seeking/re-opening
/// media files (MP3/PDF/video in GStreamer/Decibels) never re-reads the same UART chunks.
/// All buffers are securely zeroized on eviction, invalidation, lock, or drop.
struct ChunkCache {
    map: HashMap<(u64, u32), Vec<u8>>,
    order: VecDeque<(u64, u32)>,
    max_chunks: usize,
}

impl ChunkCache {
    fn new(max_chunks: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            max_chunks,
        }
    }

    fn get(&self, ino: u64, chunk_idx: u32) -> Option<&[u8]> {
        self.map.get(&(ino, chunk_idx)).map(|v| v.as_slice())
    }

    fn insert(&mut self, ino: u64, chunk_idx: u32, data: Vec<u8>) {
        let key = (ino, chunk_idx);
        if let Some(mut old) = self.map.insert(key, data) {
            old.zeroize();
            return;
        }
        self.order.push_back(key);
        while self.map.len() > self.max_chunks {
            if let Some(evict_key) = self.order.pop_front() {
                if let Some(mut buf) = self.map.remove(&evict_key) {
                    buf.zeroize();
                }
            } else {
                break;
            }
        }
    }

    fn invalidate_ino(&mut self, ino: u64) {
        self.map.retain(|&(k_ino, _), buf| {
            if k_ino == ino {
                buf.zeroize();
                false
            } else {
                true
            }
        });
        self.order.retain(|&(k_ino, _)| k_ino != ino);
    }

    fn clear(&mut self) {
        for (_, mut buf) in self.map.drain() {
            buf.zeroize();
        }
        self.order.clear();
    }
}

impl Drop for ChunkCache {
    fn drop(&mut self) {
        self.clear();
    }
}

pub struct EspVaultFs {
    client: Arc<Mutex<VaultClient>>,
    write_gate: Arc<StdMutex<()>>,
    volume_id: Option<String>,
    control: Arc<VaultFsControl>,
    on_locked_access: Option<UnlockCallback>,
    uid: u32,
    gid: u32,
    next_ino: u64,
    nodes: HashMap<u64, Node>,
    path_to_ino: HashMap<String, u64>,
    index_loaded: bool,
    active_writes: HashMap<u64, ActiveStreamWrite>,
    chunk_cache: Arc<Mutex<ChunkCache>>,
    prefetcher: PrefetchWorker,
    read_worker: AsyncReadWorker,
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
        let write_gate = client.lock().write_gate();
        let chunk_cache = Arc::new(Mutex::new(ChunkCache::new(2048))); // 16 MB zeroized chunk cache
        let prefetcher = PrefetchWorker::spawn(
            Arc::clone(&client),
            Arc::clone(&control),
            Arc::clone(&chunk_cache),
        );
        let read_worker = AsyncReadWorker::spawn(
            Arc::clone(&client),
            Arc::clone(&control),
            Arc::clone(&chunk_cache),
            prefetcher.sender(),
        );

        let mut fs = Self {
            client,
            write_gate,
            volume_id,
            control,
            on_locked_access,
            uid,
            gid,
            next_ino: 2,
            nodes: HashMap::new(),
            path_to_ino: HashMap::new(),
            index_loaded: false,
            active_writes: HashMap::new(),
            chunk_cache,
            prefetcher,
            read_worker,
        };

        fs.reset_to_root();
        if fs.control.is_unlocked() {
            fs.reload_index()?;
        }
        Ok(fs)
    }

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

    fn reset_to_root(&mut self) {
        // Dropping nodes, stream buffers & chunk cache zeroizes all decrypted RAM buffers.
        self.active_writes.clear();
        self.chunk_cache.lock().clear();
        self.nodes.clear();
        self.path_to_ino.clear();
        self.next_ino = 2;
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
        self.index_loaded = true;
        self.control.needs_reload.store(false, Ordering::Release);
        Ok(())
    }

    /// Ensures the vault is unlocked before serving any directory/file access.
    /// When locked, triggers the password prompt and freezes this operation cleanly
    /// on a Condvar until the user unlocks the vault (seamless continuation) or
    /// cancels the dialog / disconnects the device (immediate `EACCES`).
    fn ensure_unlocked(&mut self) -> Result<(), i32> {
        if self.control.needs_wipe.swap(false, Ordering::AcqRel) {
            self.reset_to_root();
        }

        if !self.control.is_unlocked() {
            let gen = self.control.wait_generation();
            if let Some(ref cb) = self.on_locked_access {
                cb();
            }
            if !self
                .control
                .wait_until_unlocked(gen, Duration::from_secs(120))
            {
                return Err(EACCES);
            }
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
    /// random-access edits, truncate, read, or rename on the same inode).
    fn finish_active_write_for(&mut self, ino: u64) -> Result<(), i32> {
        let Some(w) = self.active_writes.remove(&ino) else {
            return Ok(());
        };
        let total_bytes = w.finish_sync().map_err(err_to_errno)?;
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.size = total_bytes as u32;
            n.dirty = false;
        }
        Ok(())
    }

    /// Non-blocking finalization for FUSE `flush` / `release` / `fsync`:
    /// replies asynchronously from the writer thread without stalling the FUSE event loop.
    fn flush_node_async(&mut self, ino: u64, reply: ReplyEmpty) {
        if let Some(w) = self.active_writes.remove(&ino) {
            let total_bytes = w.finish_async(reply);
            if let Some(n) = self.nodes.get_mut(&ino) {
                n.size = total_bytes as u32;
                n.dirty = false;
            }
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
        }
        self.chunk_cache.lock().invalidate_ino(ino);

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
        }
        self.chunk_cache.lock().invalidate_ino(ino);
        Ok(())
    }

    fn find_child(&self, parent: u64, name: &str) -> Option<u64> {
        let parent_node = self.nodes.get(&parent)?;
        let child_path = join_rel(&parent_node.rel_path, name);
        self.path_to_ino.get(&child_path).copied()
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

    fn lookup(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEntry) {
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
        }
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

    fn getattr(&mut self, _req: &Request<'_>, ino: u64, _fh: Option<u64>, reply: ReplyAttr) {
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
            reply.error(ENOENT);
            return;
        }
        if let Some(n) = self.nodes.get(&ino) {
            reply.attr(&TTL, &self.node_attr(n));
        } else {
            reply.error(ENOENT);
        }
    }

    fn setattr(
        &mut self,
        _req: &Request<'_>,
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
            if self.active_writes.contains_key(&ino) {
                let _ = self.finish_active_write_for(ino);
            }
            self.chunk_cache.lock().invalidate_ino(ino);
            if new_sz > 0 {
                if let Err(e) = self.ensure_loaded(ino) {
                    reply.error(e);
                    return;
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
                    let data = n.data.get_or_insert_with(Vec::new);
                    data.resize(new_sz as usize, 0);
                    n.size = new_sz as u32;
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
            // during folder copy before `close()`), finalize it first so the file exists in
            // ESP32's index and `setattr` doesn't fail with ENOENT or get clobbered by write_end.
            let was_streaming = self.active_writes.contains_key(&ino);
            if was_streaming {
                if let Err(e) = self.finish_active_write_for(ino) {
                    reply.error(e);
                    return;
                }
            }
            // If this is a newly created 0-byte/dirty file not yet flushed to ESP32, its updated
            // mode & mtime are already stored in memory and will be written on flush/write_begin.
            if was_streaming || !is_unflushed_new_file {
                let _io = self.control.begin_io();
                let dev_path = self.device_path(&rel_path);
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

    fn readdir(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        mut reply: ReplyDirectory,
    ) {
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

    fn mkdir(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        reply: ReplyEntry,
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
        };
        let attr = self.node_attr(&node);
        self.path_to_ino.insert(rel, ino);
        self.nodes.insert(ino, node);
        reply.entry(&TTL, &attr, 0);
    }

    fn create(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _flags: i32,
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
        };
        let attr = self.node_attr(&node);
        self.path_to_ino.insert(rel, ino);
        self.nodes.insert(ino, node);
        reply.created(&TTL, &attr, 0, ino, 0);
    }

    fn open(&mut self, _req: &Request<'_>, ino: u64, _flags: i32, reply: ReplyOpen) {
        if let Err(e) = self.ensure_unlocked() {
            reply.error(e);
            return;
        }
        match self.nodes.get(&ino) {
            Some(n) if !n.is_dir => {
                // Keep Linux kernel page cache across re-opens (e.g. GStreamer discoverer -> player)
                let open_flags = if !n.dirty {
                    fuser::consts::FOPEN_KEEP_CACHE
                } else {
                    0
                };
                reply.opened(ino, open_flags);
            }
            Some(_) => reply.error(EINVAL),
            None => reply.error(ENOENT),
        }
    }

    fn read(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        size: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyData,
    ) {
        if let Err(e) = self.ensure_unlocked() {
            reply.error(e);
            return;
        }
        if self.active_writes.contains_key(&ino) {
            if let Err(e) = self.finish_active_write_for(ino) {
                reply.error(e);
                return;
            }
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

        let start = offset.max(0) as usize;
        if start >= file_size || size == 0 {
            reply.data(&[]);
            return;
        }
        let end = (start + size as usize).min(file_size);

        // Fast path: already cached in RAM (e.g. small SSH key or edited buffer)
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

        // Fast path: check if ALL requested 8 KB chunks are already in ChunkCache.
        // If any chunk misses, dispatch to `AsyncReadWorker` off the FUSE event loop so
        // directory browsing (`readdir`/`getattr`/`lookup`) NEVER stalls!
        let total_chunks = ((file_size + CHUNK_SIZE - 1) / CHUNK_SIZE) as u32;
        let first_chunk = (start / CHUNK_SIZE) as u32;
        let last_chunk = ((end - 1) / CHUNK_SIZE) as u32;

        let all_cached = {
            let cache = self.chunk_cache.lock();
            (first_chunk..=last_chunk).all(|cidx| cache.get(ino, cidx).is_some())
        };

        if all_cached {
            let mut out = Vec::with_capacity(end - start);
            let mut pos = start;
            {
                let cache = self.chunk_cache.lock();
                while pos < end {
                    let chunk_idx = (pos / CHUNK_SIZE) as u32;
                    let in_chunk_off = pos % CHUNK_SIZE;
                    let Some(chunk_buf) = cache.get(ino, chunk_idx) else {
                        break;
                    };
                    if in_chunk_off >= chunk_buf.len() {
                        break;
                    }
                    let avail = chunk_buf.len() - in_chunk_off;
                    let take = (end - pos).min(avail);
                    out.extend_from_slice(&chunk_buf[in_chunk_off..in_chunk_off + take]);
                    pos += take;
                    if take == 0 {
                        break;
                    }
                }
            }
            if last_chunk + 1 < total_chunks {
                self.prefetcher.request(PrefetchReq {
                    ino,
                    file_id: dev_id,
                    start_chunk: last_chunk + 1,
                    count: 2,
                    total_chunks,
                });
            }
            reply.data(&out);
            out.zeroize();
            return;
        }

        // Cache miss -> execute UART reads asynchronously on `AsyncReadWorker`!
        self.read_worker.dispatch(ReadJob {
            ino,
            dev_id,
            file_size,
            start,
            end,
            reply,
        });
    }

    fn write(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        offset: i64,
        data: &[u8],
        _write_flags: u32,
        _flags: i32,
        _lock_owner: Option<u64>,
        reply: ReplyWrite,
    ) {
        if let Err(e) = self.ensure_unlocked() {
            reply.error(e);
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
                .map(|n| !n.is_dir && n.size == 0)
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
                    n.data = None; // Stream directly to ESP32 without duplicating large files in RAM
                    n.mtime = mtime;
                    n.dirty = true;
                }
                self.chunk_cache.lock().invalidate_ino(ino);
                let writer = ActiveStreamWrite::spawn(
                    ino,
                    dev_path,
                    mode,
                    mtime,
                    node_dev_id,
                    Arc::clone(&self.client),
                    Arc::clone(&self.write_gate),
                    Arc::clone(&self.control),
                    Arc::clone(&self.chunk_cache),
                );
                self.active_writes.insert(ino, writer);
            }

            let mut deferred_reply = Some(reply);
            if let Some(w) = self.active_writes.get_mut(&ino) {
                self.control.touch_io();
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

    fn flush(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        _lock_owner: u64,
        reply: ReplyEmpty,
    ) {
        if !self.control.is_unlocked() {
            reply.error(EACCES);
            return;
        }
        self.flush_node_async(ino, reply);
    }

    fn release(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        _flags: i32,
        _lock_owner: Option<u64>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if !self.control.is_unlocked() {
            reply.ok();
            return;
        }
        self.flush_node_async(ino, reply);
    }

    fn fsync(
        &mut self,
        _req: &Request<'_>,
        ino: u64,
        _fh: u64,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        if !self.control.is_unlocked() {
            reply.error(EACCES);
            return;
        }
        self.flush_node_async(ino, reply);
    }

    fn unlink(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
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
        self.chunk_cache.lock().invalidate_ino(ino);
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

    fn rmdir(&mut self, _req: &Request<'_>, parent: u64, name: &OsStr, reply: ReplyEmpty) {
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
        self.chunk_cache.lock().invalidate_ino(ino);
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

    fn rename(
        &mut self,
        _req: &Request<'_>,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        _flags: u32,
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
