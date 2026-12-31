//! Thread notices for title images. The prepared copies have no entry point
//! and no TLS callbacks, so the Windows loader tells them nothing when a
//! thread starts or ends.
//!
//! Only threads that actually execute title code receive title
//! `DLL_THREAD_ATTACH` / `DLL_THREAD_DETACH` notices:
//! - title threads created through `placement::CreateThread` (`title_start`,
//!   registered via [`register_title_thread_entry`]) and external threads whose
//!   start routine lies outside our executable (excluding `ntdll.dll` threadpool
//!   workers) receive `DLL_THREAD_ATTACH` from our `.CRT$XLAV` TLS callback;
//! - pure-Rust infrastructure threads spawned via `std::thread` inside our
//!   executable never execute title code and are skipped in `.CRT$XLAV` so
//!   Rust's `thread_start` initializes static TLS untouched (no `OwnTls`
//!   memcpy-restore over live Rust `thread_local!` destructors);
//! - layer Rust threads that do execute title callbacks (`xasync`,
//!   `gameinput: poll`, `lifecycle`) attach explicitly via
//!   [`attach_current_thread`] once Rust's thread startup has completed;
//! - startup images are published atomically via [`publish_boot_attached`]
//!   only after all startup `DLL_PROCESS_ATTACH` and exe TLS callbacks finish.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::{DLL_PROCESS_DETACH, LoadedImage};

const DLL_THREAD_ATTACH: u32 = 2;
const DLL_THREAD_DETACH: u32 = 3;

/// Per-thread bit flags stored in a destructor-less Win32 TLS slot (`TlsAlloc`)
/// so `.CRT$XLAV` never touches Rust static TLS or registers destructors.
const FLAG_ATTACHED: usize = 1 << 0;
const FLAG_IN_NOTIFY: usize = 1 << 1;

/// Startup boot-attach publication state (`Release` on store, `Acquire` on load).
const BOOT_IDLE: u8 = 0;
const BOOT_IN_PROGRESS: u8 = 1;
const BOOT_DONE: u8 = 2;

static BOOT_STATE: AtomicU8 = AtomicU8::new(BOOT_IDLE);

/// Destructor-less Win32 TLS slot index (`TLS_OUT_OF_INDEXES` if unavailable).
static TLS_SLOT: OnceLock<u32> = OnceLock::new();

fn tls_slot() -> u32 {
    *TLS_SLOT.get_or_init(|| {
        // SAFETY: allocates one process-wide Win32 TLS slot; zero-initialized on every thread.
        unsafe { windows_sys::Win32::System::Threading::TlsAlloc() }
    })
}

fn tls_flags() -> usize {
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
    use windows_sys::Win32::System::Threading::{TLS_OUT_OF_INDEXES, TlsGetValue};
    let slot = tls_slot();
    if slot == TLS_OUT_OF_INDEXES {
        return 0;
    }
    // SAFETY: preserves LastError around TlsGetValue (which clears LastError on success).
    unsafe {
        let err = GetLastError();
        let val = TlsGetValue(slot) as usize;
        SetLastError(err);
        val
    }
}

fn set_tls_flags(flags: usize) {
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
    use windows_sys::Win32::System::Threading::{TLS_OUT_OF_INDEXES, TlsSetValue};
    let slot = tls_slot();
    if slot == TLS_OUT_OF_INDEXES {
        return;
    }
    // SAFETY: valid process-wide slot from TlsAlloc; preserves LastError.
    unsafe {
        let err = GetLastError();
        TlsSetValue(slot, flags as *const c_void);
        SetLastError(err);
    }
}

/// Fast lock-free table of registered Win32 start routines inside our own
/// executable that start title threads (e.g. `placement::title_start`), with a
/// mutex-guarded overflow list if more than 8 are ever registered.
static TITLE_ENTRY_SLOTS: [AtomicUsize; 8] = [const { AtomicUsize::new(0) }; 8];
static TITLE_ENTRY_OVERFLOW: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// Registers a Win32 thread start routine inside our executable (such as
/// `placement::title_start`) as a title thread entry point so `.CRT$XLAV`
/// delivers `DLL_THREAD_ATTACH` / `DLL_THREAD_DETACH` to threads created with
/// that routine while continuing to skip pure-Rust `std::thread` threads.
pub fn register_title_thread_entry(entry: usize) {
    if entry == 0 {
        return;
    }
    let _ = tls_slot();
    for slot in &TITLE_ENTRY_SLOTS {
        let cur = slot.load(Ordering::Acquire);
        if cur == entry {
            return;
        }
        if cur == 0
            && slot
                .compare_exchange(0, entry, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            return;
        }
    }
    let mut overflow = TITLE_ENTRY_OVERFLOW.lock().unwrap_or_else(|e| e.into_inner());
    if !overflow.contains(&entry) {
        overflow.push(entry);
    }
}

fn is_title_thread_entry(addr: usize) -> bool {
    if addr == 0 {
        return false;
    }
    for slot in &TITLE_ENTRY_SLOTS {
        let cur = slot.load(Ordering::Acquire);
        if cur == addr {
            return true;
        }
        if cur == 0 {
            return false;
        }
    }
    TITLE_ENTRY_OVERFLOW
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&addr)
}

#[cfg(test)]
static TEST_NOTIFY_HOOK: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
fn run_test_hook(reason: u32) -> bool {
    let hook = TEST_NOTIFY_HOOK.load(Ordering::Acquire);
    if hook == 0 {
        return false;
    }
    // SAFETY: installed only with `fn(u32)` by unit tests in this module.
    let f: fn(u32) = unsafe { std::mem::transmute(hook) };
    f(reason);
    true
}

#[cfg(not(test))]
#[inline]
fn run_test_hook(_reason: u32) -> bool {
    false
}

#[cfg(test)]
fn has_test_hook() -> bool {
    TEST_NOTIFY_HOOK.load(Ordering::Acquire) != 0
}

#[cfg(not(test))]
#[inline]
fn has_test_hook() -> bool {
    false
}

struct Mapped {
    image: Arc<LoadedImage>,
    /// Its `DLL_PROCESS_ATTACH` is done; only then does it get thread notices.
    attached: bool,
    /// `DisableThreadLibraryCalls`: no more `DllMain` thread notices.
    quiet: bool,
}

/// Every title image we mapped, in load order.
static IMAGES: Mutex<Vec<Mapped>> = Mutex::new(Vec::new());

fn images() -> std::sync::MutexGuard<'static, Vec<Mapped>> {
    IMAGES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Snapshot the executable's bounds before suspending any thread. Never
/// block a stall report on a thread holding the image list lock.
pub(crate) fn title_bounds() -> Option<(usize, usize)> {
    let images = IMAGES.try_lock().ok()?;
    let image = &images.iter().find(|m| !m.image.info().is_dll())?.image;
    Some((image.base(), image.info().size_of_image as usize))
}

pub(crate) fn mapped(image: &LoadedImage) {
    // SAFETY: reads our own static, so the linker keeps it (and its section).
    unsafe { std::ptr::from_ref(&ON_THREAD).read_volatile() };
    let _ = tls_slot();
    let image = Arc::new(image.clone());
    let mut images = images();
    images.retain(|m| m.image.base() != image.base());
    images.push(Mapped {
        image,
        attached: false,
        quiet: false,
    });
}

fn register_at_exit() {
    static AT_EXIT: std::sync::Once = std::sync::Once::new();
    // Registered before the title's own exit functions, so it runs after
    // them, as `ExitProcess` follows `exit`'s functions on Windows.
    // SAFETY: registers a function with the host CRT's exit table.
    AT_EXIT.call_once(|| unsafe {
        atexit(detach_all);
    });
}

/// Marks the start of startup `DLL_PROCESS_ATTACH` in `spawn_main`: suppresses
/// `DLL_THREAD_ATTACH` on concurrent startup threads until
/// [`publish_boot_attached`] publishes all startup images atomically.
pub(crate) fn begin_boot_attach() {
    let _ = tls_slot();
    BOOT_STATE.store(BOOT_IN_PROGRESS, Ordering::Release);
}

/// Atomically publishes all startup DLLs and the main executable in attach
/// order once their `DLL_PROCESS_ATTACH` and TLS callbacks have finished.
pub(crate) fn publish_boot_attached(bases: &[usize]) {
    let _ = tls_slot();
    {
        let mut images = images();
        for &base in bases {
            if let Some(i) = images.iter().position(|m| m.image.base() == base) {
                let mut m = images.remove(i);
                m.attached = true;
                images.push(m);
            }
        }
    }
    if !bases.is_empty() {
        register_at_exit();
    }
    // `title-main` already ran `DLL_PROCESS_ATTACH` and does not receive
    // `DLL_THREAD_ATTACH`, but should receive `DLL_THREAD_DETACH` if it exits
    // normally without calling `exit()`.
    set_tls_flags(tls_flags() | FLAG_ATTACHED);
    BOOT_STATE.store(BOOT_DONE, Ordering::Release);
}

/// Its `DLL_PROCESS_ATTACH` is done (for late `LoadLibrary` DLLs or standalone
/// attaches). The list keeps attach order, which is the Windows loader's
/// initialisation order.
pub(crate) fn attached(base: usize) {
    let _ = tls_slot();
    let mut images = images();
    if let Some(i) = images.iter().position(|m| m.image.base() == base) {
        let mut m = images.remove(i);
        m.attached = true;
        images.push(m);
    }
    drop(images);
    register_at_exit();
    // Outside `spawn_main` boot, enable thread notices; during `spawn_main`
    // boot (`BOOT_IN_PROGRESS`), wait for `publish_boot_attached`.
    let _ = BOOT_STATE.compare_exchange(BOOT_IDLE, BOOT_DONE, Ordering::Release, Ordering::Relaxed);
}

fn boot_attach_done() -> bool {
    BOOT_STATE.load(Ordering::Acquire) == BOOT_DONE
}

pub(crate) fn detached(base: usize) {
    if let Some(m) = images().iter_mut().find(|m| m.image.base() == base) {
        m.attached = false;
    }
}

unsafe extern "C" {
    fn atexit(f: extern "C" fn()) -> i32;
}

/// Set once the process is ending: no more thread notices.
static EXITING: AtomicBool = AtomicBool::new(false);

/// How long title images may take to detach before the process ends anyway
/// (a thread ended while holding a lock their detach code wants).
const DETACH_DEADLINE: Duration = Duration::from_secs(5);

/// Process exit (the CRT's `exit`, which titles call), in `ExitProcess`'s
/// order: the title's exit functions have run; every other thread ends
/// (title threads and ours); every attached image gets
/// `DLL_PROCESS_DETACH`, DLLs in reverse initialisation order, then the
/// exe's TLS callbacks; then the CRT ends the process.
extern "C" fn detach_all() {
    let attached: Vec<_> = images()
        .iter_mut()
        .filter(|m| m.attached)
        .map(|m| {
            m.attached = false;
            m.image.clone()
        })
        .collect();
    let (dlls, exes): (Vec<_>, Vec<_>) =
        attached.into_iter().rev().partition(|i| i.info().is_dll());
    tracing::info!(
        images = dlls.len() + exes.len(),
        "process exit: ending other threads, detaching title images"
    );
    EXITING.store(true, Ordering::SeqCst);
    // As on Windows, a lock a thread held when it ended stays taken; detach
    // code that waits for one would hang the exit. The watchdog runs before
    // the other threads end: a thread that ends can hold the heap lock or
    // the loader lock, and a new thread needs both to start. After the
    // deadline it only ends the process; it does not log, because logging
    // needs the heap and the log writer's lock.
    // Its thread id, set when it runs its own code; 0 until then.
    static WATCHDOG: AtomicU32 = AtomicU32::new(0);
    drop(std::thread::spawn(|| {
        // SAFETY: a plain query of the calling thread.
        let id = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        WATCHDOG.store(id, Ordering::SeqCst);
        std::thread::sleep(DETACH_DEADLINE);
        end_process();
    }));
    // Its start (loader notices, Rust's thread set-up) is done only when
    // it runs its own code. The loader notices need the loader lock. This
    // thread can hold it, or a thread that waits for this thread can hold
    // it. Then the watchdog does not start, so this wait has the same
    // deadline.
    let waiting = Instant::now();
    let watchdog = loop {
        match WATCHDOG.load(Ordering::SeqCst) {
            0 if waiting.elapsed() >= DETACH_DEADLINE => end_process(),
            0 => std::thread::yield_now(),
            id => break id,
        }
    };
    larp_core::logging::shutdown();
    // TerminateThread would strand the stderr lock if the pipe is full.
    let logger = larp_core::logging::worker_thread_id().unwrap_or(0);
    end_other_threads(&[watchdog, logger]);
    for image in dlls.iter().chain(&exes) {
        // SAFETY: attached images are bound. A non-null third argument
        // tells the entry points the process is ending.
        unsafe {
            image.notify(
                DLL_PROCESS_DETACH,
                true,
                std::ptr::without_provenance_mut(1),
            )
        };
    }
}

/// Ends this process when the title images do not detach in time. It does
/// not use the heap or any lock: a thread that ended can hold them.
fn end_process() {
    larp_core::logging::shutdown();
    // SAFETY: ends this process, which is exiting anyway.
    unsafe {
        windows_sys::Win32::System::Threading::TerminateProcess(
            windows_sys::Win32::System::Threading::GetCurrentProcess(),
            1,
        )
    };
}

/// Ends every thread of the process but this one and those in `keep` (and
/// the ones started while doing so), as `ExitProcess` does first; except
/// the system's thread-pool workers, which `TerminateThread` refuses (the
/// process fails fast) and which run no title code (no title image uses
/// that pool).
fn end_other_threads(keep: &[u32]) {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, GetCurrentThreadId, OpenThread, THREAD_TERMINATE, TerminateThread,
        THREAD_QUERY_INFORMATION,
    };
    // SAFETY: plain queries of the calling process and thread.
    let (process, me) = unsafe { (GetCurrentProcessId(), GetCurrentThreadId()) };
    let mut ended = std::collections::HashSet::new();
    loop {
        // SAFETY: a snapshot of every thread, walked with a sized entry.
        let others: Vec<u32> = unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                break;
            }
            let mut entry = THREADENTRY32 {
                dwSize: size_of::<THREADENTRY32>() as u32,
                ..std::mem::zeroed()
            };
            let mut ids = Vec::new();
            let mut more = Thread32First(snapshot, &mut entry) != 0;
            while more {
                if entry.th32OwnerProcessID == process
                    && entry.th32ThreadID != me
                    && !keep.contains(&entry.th32ThreadID)
                {
                    ids.push(entry.th32ThreadID);
                }
                more = Thread32Next(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
            ids
        };
        let new: Vec<u32> = others.into_iter().filter(|id| ended.insert(*id)).collect();
        if new.is_empty() {
            break;
        }
        for id in new {
            // SAFETY: a thread of this process, which is exiting.
            unsafe {
                let thread = OpenThread(THREAD_TERMINATE | THREAD_QUERY_INFORMATION, 0, id);
                if !thread.is_null() {
                    if !starts_in(thread, c"ntdll.dll") {
                        TerminateThread(thread, 0);
                    }
                    CloseHandle(thread);
                }
            }
        }
    }
}

pub(crate) fn unmapped(base: usize) {
    images().retain(|m| m.image.base() != base);
}

/// `DisableThreadLibraryCalls` for a title image; `None` if `base` is not
/// one. Fails, as on Windows, for an image with static TLS.
pub fn disable_thread_calls(base: usize) -> Option<bool> {
    let mut images = images();
    let m = images.iter_mut().find(|m| m.image.base() == base)?;
    if m.image.info().tls.is_some() {
        return Some(false);
    }
    m.quiet = true;
    Some(true)
}

/// Attaches the calling thread to all currently published title images
/// (idempotent per thread). Called by layer Rust threads that execute title
/// callbacks (e.g. `placement::title_thread` in `xasync`, `gameinput: poll`,
/// `lifecycle`) once Rust's `std::thread` startup has completed, and as an
/// idempotent safety net at the top of `placement::title_start`.
pub fn attach_current_thread() {
    if EXITING.load(Ordering::SeqCst) || !boot_attach_done() {
        return;
    }
    notify_attach_current_thread();
}

fn notify_attach_current_thread() {
    let flags = tls_flags();
    if flags & (FLAG_ATTACHED | FLAG_IN_NOTIFY) != 0 {
        return;
    }
    // A snapshot: title code may map and attach another DLL from here.
    let notify: Vec<_> = images()
        .iter()
        .filter(|m| m.attached)
        .map(|m| (m.image.clone(), !m.quiet))
        .collect();
    if notify.is_empty() && !has_test_hook() {
        return;
    }
    set_tls_flags(flags | FLAG_ATTACHED | FLAG_IN_NOTIFY);
    // Ahead of the title's notices, which may write the watched words.
    #[cfg(feature = "diagnostics")]
    crate::tls_watch::arm_this_thread();
    for (image, dll_main) in &notify {
        // SAFETY: attached images have their imports bound.
        unsafe { image.notify(DLL_THREAD_ATTACH, *dll_main, std::ptr::null_mut()) };
    }
    let _ = run_test_hook(DLL_THREAD_ATTACH);
    set_tls_flags(tls_flags() & !FLAG_IN_NOTIFY);
}

fn notify_detach_current_thread() {
    let flags = tls_flags();
    if flags & FLAG_ATTACHED == 0 || flags & FLAG_IN_NOTIFY != 0 {
        return;
    }
    set_tls_flags((flags & !FLAG_ATTACHED) | FLAG_IN_NOTIFY);
    if boot_attach_done() {
        let notify: Vec<_> = images()
            .iter()
            .filter(|m| m.attached)
            .map(|m| (m.image.clone(), !m.quiet))
            .collect();
        for (image, dll_main) in notify.iter().rev() {
            // SAFETY: attached images have their imports bound.
            unsafe { image.notify(DLL_THREAD_DETACH, *dll_main, std::ptr::null_mut()) };
        }
        let _ = run_test_hook(DLL_THREAD_DETACH);
    }
    set_tls_flags(tls_flags() & !FLAG_IN_NOTIFY);
}

/// Windows calls every pointer between the CRT's markers `.CRT$XLA` and
/// `.CRT$XLZ`; `XLAV` sorts ahead of the usual `XLB`, so ours runs before
/// Rust's TLS destructor callback on both attach and detach.
#[used]
#[unsafe(link_section = ".CRT$XLAV")]
static ON_THREAD: unsafe extern "system" fn(*mut c_void, u32, *mut c_void) = on_thread;

unsafe extern "system" fn on_thread(_: *mut c_void, reason: u32, _: *mut c_void) {
    if reason != DLL_THREAD_ATTACH && reason != DLL_THREAD_DETACH {
        return;
    }
    if EXITING.load(Ordering::SeqCst) {
        return; // our exit watchdog, or threads ending with the process
    }
    if reason == DLL_THREAD_ATTACH {
        if !boot_attach_done() || !should_notify_on_os_attach() {
            return;
        }
        notify_attach_current_thread();
    } else {
        notify_detach_current_thread();
    }
}

/// Whether this newly created OS thread should receive title
/// `DLL_THREAD_ATTACH` inside `.CRT$XLAV`:
/// - `false` for pure-Rust `std::thread` threads whose start routine lies in
///   our executable (unless registered via [`register_title_thread_entry`],
///   such as `placement::title_start`), so Rust's `thread_start` initializes
///   static TLS cleanly without any memcpy-restore;
/// - `false` for `ntdll.dll` system threadpool workers (no title code);
/// - `true` for registered title-entry routines and external non-exe threads.
fn should_notify_on_os_attach() -> bool {
    // SAFETY: the calling thread's pseudo handle.
    let thread = unsafe { windows_sys::Win32::System::Threading::GetCurrentThread() };
    let Some(start) = thread_start_address(thread) else {
        return false;
    };
    if address_in_module(start, c"") {
        is_title_thread_entry(start)
    } else {
        !address_in_module(start, c"ntdll.dll")
    }
}

fn thread_start_address(thread: windows_sys::Win32::Foundation::HANDLE) -> Option<usize> {
    use windows_sys::Wdk::System::Threading::{
        NtQueryInformationThread, ThreadQuerySetWin32StartAddress,
    };
    let mut start = 0usize;
    // SAFETY: writes one pointer-sized start address.
    let status = unsafe {
        NtQueryInformationThread(
            thread,
            ThreadQuerySetWin32StartAddress,
            (&raw mut start).cast(),
            size_of::<usize>() as u32,
            std::ptr::null_mut(),
        )
    };
    (status == 0 && start != 0).then_some(start)
}

fn address_in_module(addr: usize, module: &std::ffi::CStr) -> bool {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleHandleA, GetModuleHandleExW,
    };
    let mut found = std::ptr::null_mut();
    let name = if module.is_empty() {
        std::ptr::null()
    } else {
        module.as_ptr().cast()
    };
    // SAFETY: looks up the module containing an address, taking no reference.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            addr as *const u16,
            &mut found,
        ) != 0
            && found == GetModuleHandleA(name)
    }
}

/// Whether `thread`'s start routine lies in the module named `module`
/// (empty: our exe).
fn starts_in(thread: windows_sys::Win32::Foundation::HANDLE, module: &std::ffi::CStr) -> bool {
    thread_start_address(thread).is_some_and(|start| address_in_module(start, module))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::AtomicUsize;

    static TEST_SERIAL: Mutex<()> = Mutex::new(());
    static ATTACH_CALLS: AtomicUsize = AtomicUsize::new(0);
    static DETACH_CALLS: AtomicUsize = AtomicUsize::new(0);
    static GUARD_INITS: AtomicUsize = AtomicUsize::new(0);
    static GUARD_DROPS: AtomicUsize = AtomicUsize::new(0);
    static DOUBLE_DROPS: AtomicUsize = AtomicUsize::new(0);
    static PANICS: AtomicUsize = AtomicUsize::new(0);

    struct DropCounter {
        dropped: AtomicBool,
    }

    impl DropCounter {
        fn new() -> Self {
            GUARD_INITS.fetch_add(1, Ordering::Relaxed);
            Self {
                dropped: AtomicBool::new(false),
            }
        }
    }

    impl Drop for DropCounter {
        fn drop(&mut self) {
            if self.dropped.swap(true, Ordering::AcqRel) {
                DOUBLE_DROPS.fetch_add(1, Ordering::Relaxed);
            } else {
                GUARD_DROPS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    thread_local! {
        static TL_GUARD: RefCell<Option<DropCounter>> = const { RefCell::new(None) };
    }

    fn touch_thread_locals() {
        let res = std::panic::catch_unwind(|| {
            let _ = std::thread::current().id();
            TL_GUARD.with(|cell| {
                let mut borrow = cell.borrow_mut();
                if borrow.is_none() {
                    *borrow = Some(DropCounter::new());
                }
            });
        });
        if res.is_err() {
            PANICS.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn mock_title_notify(reason: u32) {
        match reason {
            DLL_THREAD_ATTACH => {
                ATTACH_CALLS.fetch_add(1, Ordering::Relaxed);
                touch_thread_locals();
            }
            DLL_THREAD_DETACH => {
                // During OS DLL_THREAD_DETACH, Rust has already torn down
                // `std::thread::current()` and thread-local destructors, so a
                // detach callback must not re-access Rust's `CURRENT` TLS.
                DETACH_CALLS.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    unsafe extern "system" fn mock_title_start(_: *mut c_void) -> u32 {
        attach_current_thread(); // idempotent if .CRT$XLAV already attached
        touch_thread_locals();
        0
    }

    #[test]
    fn rust_and_title_threads_never_corrupt_static_tls_or_attach_before_boot_done() {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{CreateThread, INFINITE, WaitForSingleObject};

        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // Ensure ON_THREAD is linked into this test binary.
        unsafe { std::ptr::from_ref(&ON_THREAD).read_volatile() };

        ATTACH_CALLS.store(0, Ordering::SeqCst);
        DETACH_CALLS.store(0, Ordering::SeqCst);
        GUARD_INITS.store(0, Ordering::SeqCst);
        GUARD_DROPS.store(0, Ordering::SeqCst);
        DOUBLE_DROPS.store(0, Ordering::SeqCst);
        PANICS.store(0, Ordering::SeqCst);

        register_title_thread_entry(mock_title_start as *const () as usize);
        TEST_NOTIFY_HOOK.store(mock_title_notify as *const () as usize, Ordering::Release);

        // Phase 1: while startup boot attach is in progress, no concurrent
        // thread may receive DLL_THREAD_ATTACH on half-initialized DLLs.
        begin_boot_attach();
        let early_rust = std::thread::spawn(touch_thread_locals);
        // SAFETY: valid thread start routine in this process.
        let early_title = unsafe {
            CreateThread(
                std::ptr::null(),
                0,
                Some(mock_title_start),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
            )
        };
        assert!(!early_title.is_null());
        early_rust.join().unwrap();
        // SAFETY: valid thread handle returned by CreateThread.
        unsafe {
            WaitForSingleObject(early_title, INFINITE);
            CloseHandle(early_title);
        }
        assert_eq!(ATTACH_CALLS.load(Ordering::SeqCst), 0, "no thread attach before boot completes");
        assert_eq!(DETACH_CALLS.load(Ordering::SeqCst), 0, "no thread detach before boot completes");

        // Phase 2: publish startup images atomically.
        publish_boot_attached(&[]);

        const RUST_THREADS: usize = 64;
        const TITLE_THREADS: usize = 32;
        const CALLBACK_THREADS: usize = 16;

        let mut rust_handles = Vec::with_capacity(RUST_THREADS + CALLBACK_THREADS);
        for _ in 0..RUST_THREADS {
            rust_handles.push(std::thread::spawn(|| {
                touch_thread_locals();
            }));
        }
        for _ in 0..CALLBACK_THREADS {
            rust_handles.push(std::thread::spawn(|| {
                attach_current_thread();
                attach_current_thread(); // idempotent
                touch_thread_locals();
            }));
        }
        let mut title_handles = Vec::with_capacity(TITLE_THREADS);
        for _ in 0..TITLE_THREADS {
            // SAFETY: valid Win32 thread entry routine.
            let h = unsafe {
                CreateThread(
                    std::ptr::null(),
                    0,
                    Some(mock_title_start),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                )
            };
            assert!(!h.is_null());
            title_handles.push(h);
        }

        for h in rust_handles {
            h.join().unwrap();
        }
        for h in title_handles {
            // SAFETY: valid handle returned by CreateThread.
            unsafe {
                WaitForSingleObject(h, INFINITE);
                CloseHandle(h);
            }
        }

        TEST_NOTIFY_HOOK.store(0, Ordering::Release);
        BOOT_STATE.store(BOOT_IDLE, Ordering::Release);
        set_tls_flags(tls_flags() & !FLAG_ATTACHED);

        assert_eq!(PANICS.load(Ordering::SeqCst), 0, "zero std::thread::current() panics");
        assert_eq!(DOUBLE_DROPS.load(Ordering::SeqCst), 0, "zero double-drops of Rust thread_local!");
        assert_eq!(
            ATTACH_CALLS.load(Ordering::SeqCst),
            TITLE_THREADS + CALLBACK_THREADS,
            "only CreateThread title_start + explicit callback threads get DLL_THREAD_ATTACH"
        );
        assert_eq!(
            DETACH_CALLS.load(Ordering::SeqCst),
            TITLE_THREADS + CALLBACK_THREADS,
            "every attached thread gets DLL_THREAD_DETACH"
        );
        assert_eq!(
            GUARD_DROPS.load(Ordering::SeqCst),
            GUARD_INITS.load(Ordering::SeqCst),
            "every initialized thread_local! dropped exactly once"
        );
    }
}
