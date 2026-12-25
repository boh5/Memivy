//! Background filesystem watcher using native macOS FSEvents (`CoreServices` + libdispatch)
//! with dual debouncing:
//! - 150ms coalescing -> incremental `cache.db` stat-sync (`SF_DATALESS`-safe, hash-verified)
//! - 1.5s coalescing -> deterministic `index.md` regeneration (writes ONLY if bytes differ)
//!
//! Self-writes update `cache.db` before releasing `write.lock`, so echoed FSEvents hit the
//! no-op fast path and never loop.
use super::VaultStore;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const CACHE_DEBOUNCE: Duration = Duration::from_millis(150);
const INDEX_REGEN_DEBOUNCE: Duration = Duration::from_millis(1_500);
const MAX_BURST_WAIT: Duration = Duration::from_millis(500);

#[derive(Debug)]
enum WatchSignal {
    Dirty,
}

/// Active background watcher handle. Dropping stops the FSEvents stream, signals the
/// `AtomicBool` stop flag, drops the last channel sender so `rx` disconnects immediately
/// (preventing deadlock even if a burst filled the bounded channel), and joins cleanly.
pub struct VaultWatcher {
    #[cfg(target_os = "macos")]
    platform: Option<macos_fsevents::StreamHandle>,
    stop: Arc<AtomicBool>,
    tx: Option<SyncSender<WatchSignal>>,
    worker: Option<JoinHandle<()>>,
}

impl VaultWatcher {
    /// Start watching `store.vault_root()` in the background.
    /// `on_change` is invoked whenever external or cross-process disk changes update `cache.db`
    /// or `.memivy/` metadata.
    pub fn start(
        store: VaultStore,
        on_change: impl Fn() + Send + Sync + 'static,
    ) -> super::types::Result<Self> {
        let (tx, rx) = mpsc::sync_channel::<WatchSignal>(64);
        let on_change = Arc::new(on_change);
        let stop = Arc::new(AtomicBool::new(false));

        #[cfg(target_os = "macos")]
        let platform = Some(macos_fsevents::start_stream(
            store.vault_root(),
            tx.clone(),
        )?);

        let worker_store = store.clone();
        let worker_stop = stop.clone();
        let worker = thread::Builder::new()
            .name("memivy-vault-watcher".into())
            .spawn(move || {
                run_debouncer(worker_store, rx, worker_stop, on_change);
            })
            .map_err(|_| super::types::VaultError::Io)?;

        Ok(Self {
            #[cfg(target_os = "macos")]
            platform,
            stop,
            tx: Some(tx),
            worker: Some(worker),
        })
    }

    /// Trigger an explicit rescan (e.g. on macOS `NSWorkspaceDidWakeNotification`).
    pub fn trigger_rescan(&self) {
        if let Some(ref tx) = self.tx {
            let _ = tx.try_send(WatchSignal::Dirty);
        }
    }
}

impl Drop for VaultWatcher {
    fn drop(&mut self) {
        // 1. Stop FSEventStream first so its cloned sender is released.
        #[cfg(target_os = "macos")]
        {
            self.platform.take();
        }
        // 2. Set stop flag and drop the final sender so `rx` wakes & disconnects immediately,
        //    even if the bounded channel had 64 queued Dirty signals.
        self.stop.store(true, Ordering::SeqCst);
        self.tx.take();
        // 3. Join debouncer thread cleanly.
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn run_debouncer(
    store: VaultStore,
    rx: mpsc::Receiver<WatchSignal>,
    stop: Arc<AtomicBool>,
    on_change: Arc<dyn Fn() + Send + Sync>,
) {
    let mut cache_dirty_first: Option<Instant> = None;
    let mut cache_dirty_last: Option<Instant> = None;
    let mut index_dirty_last: Option<Instant> = None;
    let mut last_seen_ui = store
        .cache_db()
        .latest_ui_change_seq()
        .unwrap_or_else(|_| (String::new(), 0));

    while !stop.load(Ordering::SeqCst) {
        let now = Instant::now();
        let cache_wait = cache_dirty_last.map(|last| {
            let debounce_due = last + CACHE_DEBOUNCE;
            let burst_due = cache_dirty_first.unwrap_or(last) + MAX_BURST_WAIT;
            debounce_due.min(burst_due).saturating_duration_since(now)
        });
        let index_wait = index_dirty_last
            .map(|last| (last + INDEX_REGEN_DEBOUNCE).saturating_duration_since(now));

        let wait = match (cache_wait, index_wait) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let msg = match wait {
            Some(dur) => match rx.recv_timeout(dur) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            },
            None => match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            },
        };

        if stop.load(Ordering::SeqCst) {
            break;
        }

        if let Some(WatchSignal::Dirty) = msg {
            let t = Instant::now();
            cache_dirty_first.get_or_insert(t);
            cache_dirty_last = Some(t);
            continue;
        }

        let now = Instant::now();
        if let Some(last) = cache_dirty_last {
            let due =
                (last + CACHE_DEBOUNCE).min(cache_dirty_first.unwrap_or(last) + MAX_BURST_WAIT);
            if now >= due {
                cache_dirty_first = None;
                cache_dirty_last = None;
                if let Ok(summary) = store.sync_from_disk_internal(true) {
                    if summary.wiki_metadata_changed {
                        index_dirty_last = Some(Instant::now());
                    }
                    let current_ui = store
                        .cache_db()
                        .latest_ui_change_seq()
                        .unwrap_or_else(|_| last_seen_ui.clone());
                    let ui_advanced = current_ui != last_seen_ui;
                    last_seen_ui = current_ui;
                    if summary.changed_wiki > 0
                        || summary.changed_raw > 0
                        || summary.removed > 0
                        || summary.changed_meta
                        || ui_advanced
                    {
                        on_change();
                    }
                }
            }
        }

        if let Some(last) = index_dirty_last
            && Instant::now() >= last + INDEX_REGEN_DEBOUNCE
        {
            index_dirty_last = None;
            let _ = store.regenerate_index_if_changed();
        }
    }
}

#[cfg(target_os = "macos")]
mod macos_fsevents {
    use super::WatchSignal;
    use crate::vault::types::{Result, VaultError};
    use std::{
        ffi::{CString, c_char, c_void},
        path::Path,
        ptr,
        sync::{Arc, mpsc::SyncSender},
    };

    type CFAllocatorRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFStringRef = *const c_void;
    type FSEventStreamRef = *mut c_void;
    type ConstFSEventStreamRef = *const c_void;
    type DispatchQueueT = *mut c_void;
    type FSEventStreamEventId = u64;
    type FSEventStreamCreateFlags = u32;
    type FSEventStreamEventFlags = u32;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_FSEVENT_STREAM_EVENT_ID_SINCE_NOW: u64 = 0xFFFF_FFFF_FFFF_FFFF;
    const K_FSEVENT_STREAM_CREATE_FLAG_NO_DEFER: u32 = 0x0000_0002;
    const K_FSEVENT_STREAM_CREATE_FLAG_WATCH_ROOT: u32 = 0x0000_0004;
    const K_FSEVENT_STREAM_CREATE_FLAG_FILE_EVENTS: u32 = 0x0000_0010;

    #[repr(C)]
    struct FSEventStreamContext {
        version: isize,
        info: *mut c_void,
        retain: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
        release: Option<unsafe extern "C" fn(*const c_void)>,
        copy_description: Option<unsafe extern "C" fn(*const c_void) -> *const c_void>,
    }

    type FSEventStreamCallback = unsafe extern "C" fn(
        stream_ref: ConstFSEventStreamRef,
        client_callback_info: *mut c_void,
        num_events: usize,
        event_paths: *mut c_void,
        event_flags: *const FSEventStreamEventFlags,
        event_ids: *const FSEventStreamEventId,
    );

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFTypeArrayCallBacks: c_void;
        fn CFStringCreateWithBytes(
            alloc: CFAllocatorRef,
            bytes: *const u8,
            num_bytes: isize,
            encoding: u32,
            is_external_representation: u8,
        ) -> CFStringRef;
        fn CFArrayCreate(
            allocator: CFAllocatorRef,
            values: *const *const c_void,
            num_values: isize,
            call_backs: *const c_void,
        ) -> CFArrayRef;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn FSEventStreamCreate(
            allocator: CFAllocatorRef,
            callback: FSEventStreamCallback,
            context: *mut FSEventStreamContext,
            paths_to_watch: CFArrayRef,
            since_when: FSEventStreamEventId,
            latency: f64,
            flags: FSEventStreamCreateFlags,
        ) -> FSEventStreamRef;
        fn FSEventStreamSetDispatchQueue(stream_ref: FSEventStreamRef, q: DispatchQueueT);
        fn FSEventStreamStart(stream_ref: FSEventStreamRef) -> u8;
        fn FSEventStreamStop(stream_ref: FSEventStreamRef);
        fn FSEventStreamInvalidate(stream_ref: FSEventStreamRef);
        fn FSEventStreamRelease(stream_ref: FSEventStreamRef);
    }

    unsafe extern "C" {
        fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> DispatchQueueT;
        fn dispatch_release(object: DispatchQueueT);
    }

    unsafe extern "C" fn release_sender(info: *const c_void) {
        if !info.is_null() {
            unsafe {
                drop(Arc::from_raw(info as *const SyncSender<WatchSignal>));
            }
        }
    }

    unsafe extern "C" fn stream_callback(
        _stream_ref: ConstFSEventStreamRef,
        client_info: *mut c_void,
        _num_events: usize,
        _event_paths: *mut c_void,
        _event_flags: *const FSEventStreamEventFlags,
        _event_ids: *const FSEventStreamEventId,
    ) {
        if client_info.is_null() {
            return;
        }
        let tx = unsafe { &*(client_info as *const SyncSender<WatchSignal>) };
        let _ = tx.try_send(WatchSignal::Dirty);
    }

    pub struct StreamHandle {
        stream: FSEventStreamRef,
        queue: DispatchQueueT,
    }

    // FSEventStreamRef and DispatchQueueT are thread-safe to stop/release from Drop.
    unsafe impl Send for StreamHandle {}

    impl Drop for StreamHandle {
        fn drop(&mut self) {
            unsafe {
                FSEventStreamStop(self.stream);
                FSEventStreamInvalidate(self.stream);
                FSEventStreamRelease(self.stream);
                dispatch_release(self.queue);
            }
        }
    }

    pub fn start_stream(root: &Path, tx: SyncSender<WatchSignal>) -> Result<StreamHandle> {
        let path_bytes = root.as_os_str().as_encoded_bytes();
        let label = CString::new("com.memivy.vault.fsevents").map_err(|_| VaultError::Invalid)?;
        let sender_arc = Arc::new(tx);
        let sender_ptr = Arc::into_raw(sender_arc) as *mut c_void;

        unsafe {
            let cf_str = CFStringCreateWithBytes(
                ptr::null(),
                path_bytes.as_ptr(),
                path_bytes.len() as isize,
                K_CF_STRING_ENCODING_UTF8,
                0,
            );
            if cf_str.is_null() {
                drop(Arc::from_raw(sender_ptr as *const SyncSender<WatchSignal>));
                return Err(VaultError::Io);
            }
            let values = [cf_str];
            let cf_arr = CFArrayCreate(
                ptr::null(),
                values.as_ptr(),
                1,
                &kCFTypeArrayCallBacks as *const c_void,
            );
            CFRelease(cf_str);
            if cf_arr.is_null() {
                drop(Arc::from_raw(sender_ptr as *const SyncSender<WatchSignal>));
                return Err(VaultError::Io);
            }

            let mut ctx = FSEventStreamContext {
                version: 0,
                info: sender_ptr,
                retain: None,
                release: Some(release_sender),
                copy_description: None,
            };
            let flags = K_FSEVENT_STREAM_CREATE_FLAG_NO_DEFER
                | K_FSEVENT_STREAM_CREATE_FLAG_WATCH_ROOT
                | K_FSEVENT_STREAM_CREATE_FLAG_FILE_EVENTS;
            let stream = FSEventStreamCreate(
                ptr::null(),
                stream_callback,
                &mut ctx,
                cf_arr,
                K_FSEVENT_STREAM_EVENT_ID_SINCE_NOW,
                0.15,
                flags,
            );
            CFRelease(cf_arr);
            if stream.is_null() {
                drop(Arc::from_raw(sender_ptr as *const SyncSender<WatchSignal>));
                return Err(VaultError::Io);
            }

            let queue = dispatch_queue_create(label.as_ptr(), ptr::null());
            if queue.is_null() {
                FSEventStreamRelease(stream);
                return Err(VaultError::Io);
            }
            FSEventStreamSetDispatchQueue(stream, queue);
            if FSEventStreamStart(stream) == 0 {
                FSEventStreamInvalidate(stream);
                FSEventStreamRelease(stream);
                dispatch_release(queue);
                return Err(VaultError::Io);
            }
            Ok(StreamHandle { stream, queue })
        }
    }
}
