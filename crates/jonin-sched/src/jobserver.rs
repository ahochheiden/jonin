use std::fmt;
use std::io;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobserverAuth {
    #[cfg(windows)]
    Semaphore(String),
    #[cfg(unix)]
    Fifo(String),
    UnsupportedPipe,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobSlot {
    pub implicit: bool,
    pub token: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobserverError {
    InvalidSlotCount,
    UnsupportedProtocol(&'static str),
    Os(String),
}

impl fmt::Display for JobserverError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSlotCount => write!(f, "at least 2 job slots needed"),
            Self::UnsupportedProtocol(msg) => write!(f, "{msg}"),
            Self::Os(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for JobserverError {}

/// Parse a GNU Make `MAKEFLAGS` string for `--jobserver-auth=...` or `--jobserver-fds=...`.
pub fn parse_makeflags(makeflags: &str) -> Option<JobserverAuth> {
    let mut found: Option<JobserverAuth> = None;
    for token in makeflags.split_whitespace() {
        let value = token
            .strip_prefix("--jobserver-auth=")
            .or_else(|| token.strip_prefix("--jobserver-fds="));
        let Some(val) = value else {
            continue;
        };
        if val == "-1,-1" || val == "-2,-2" {
            found = Some(JobserverAuth::Disabled);
            continue;
        }
        #[cfg(windows)]
        {
            if val.starts_with("fifo:") || val.contains(',') {
                found = Some(JobserverAuth::UnsupportedPipe);
            } else if !val.is_empty() {
                found = Some(JobserverAuth::Semaphore(val.to_owned()));
            }
        }
        #[cfg(unix)]
        {
            if let Some(path) = val.strip_prefix("fifo:") {
                if !path.is_empty() {
                    found = Some(JobserverAuth::Fifo(path.to_owned()));
                }
            } else if val.contains(',') {
                found = Some(JobserverAuth::UnsupportedPipe);
            }
        }
    }
    found
}

static POOL_COUNTER: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
struct WaitState {
    wanted: bool,
    shutdown: bool,
    delivered: Vec<u8>,
}

#[derive(Default)]
struct WaitShared {
    state: Mutex<WaitState>,
    changed: Condvar,
}

impl WaitShared {
    fn lock(&self) -> MutexGuard<'_, WaitState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct TokenWaiter {
    shared: Arc<WaitShared>,
    source: Arc<platform::TokenSource>,
    thread: Option<thread::JoinHandle<()>>,
}

impl TokenWaiter {
    fn spawn(source: platform::TokenSource, wake: Box<dyn Fn() + Send>) -> io::Result<Self> {
        let shared = Arc::new(WaitShared::default());
        let source = Arc::new(source);
        let thread = thread::Builder::new()
            .name(String::from("jonin-jobserver"))
            .spawn({
                let shared = Arc::clone(&shared);
                let source = Arc::clone(&source);
                move || wait_for_tokens(&shared, &source, &*wake)
            })?;
        Ok(Self {
            shared,
            source,
            thread: Some(thread),
        })
    }

    fn request(&self) {
        let mut state = self.shared.lock();
        if !state.wanted && state.delivered.is_empty() {
            state.wanted = true;
            drop(state);
            self.shared.changed.notify_one();
        }
    }

    fn cancel(&self) {
        let mut state = self.shared.lock();
        let was_wanted = std::mem::replace(&mut state.wanted, false);
        let unused = std::mem::take(&mut state.delivered);
        drop(state);
        if was_wanted {
            self.source.cancel();
        }
        for token in unused {
            self.source.put_back(token);
        }
    }

    fn take(&self) -> Option<u8> {
        self.shared.lock().delivered.pop()
    }
}

impl Drop for TokenWaiter {
    fn drop(&mut self) {
        self.shared.lock().shutdown = true;
        self.cancel();
        self.source.cancel();
        self.shared.changed.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn wait_for_tokens(shared: &WaitShared, source: &platform::TokenSource, wake: &dyn Fn()) {
    loop {
        let mut state = shared.lock();
        while !state.wanted && !state.shutdown {
            state = shared
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        if state.shutdown {
            return;
        }
        drop(state);

        let Some(token) = source.wait(shared) else {
            continue;
        };
        let mut state = shared.lock();
        if state.wanted {
            state.wanted = false;
            state.delivered.push(token);
            drop(state);
            wake();
        } else {
            drop(state);
            source.put_back(token);
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::{c_void, CString};
    use std::io;
    use std::thread;
    use std::time::Duration;

    use super::{JobSlot, JobserverError, TokenWaiter, WaitShared, POOL_COUNTER};

    type Handle = *mut c_void;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    const INFINITE: u32 = u32::MAX;
    const SEMAPHORE_ALL_ACCESS: u32 = 0x001F_0003;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateSemaphoreA(
            attrs: *const c_void,
            initial_count: i32,
            maximum_count: i32,
            name: *const i8,
        ) -> Handle;
        fn OpenSemaphoreA(desired_access: u32, inherit: i32, name: *const i8) -> Handle;
        fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
        fn WaitForMultipleObjects(
            count: u32,
            handles: *const Handle,
            wait_all: i32,
            millis: u32,
        ) -> u32;
        fn CreateEventA(
            attrs: *const c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const i8,
        ) -> Handle;
        fn SetEvent(handle: Handle) -> i32;
        fn ReleaseSemaphore(handle: Handle, release_count: i32, prev_count: *mut i32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    pub(super) struct TokenSource {
        semaphore: usize,
        cancel: usize,
    }

    impl TokenSource {
        pub(super) fn wait(&self, _shared: &WaitShared) -> Option<u8> {
            let handles = [self.cancel as Handle, self.semaphore as Handle];
            let res = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
            match res {
                WAIT_OBJECT_0 => None,
                1 => Some(b'+'),
                _ => {
                    thread::sleep(Duration::from_millis(10));
                    None
                }
            }
        }

        pub(super) fn cancel(&self) {
            unsafe {
                let _ = SetEvent(self.cancel as Handle);
            }
        }

        pub(super) fn put_back(&self, _token: u8) {
            unsafe {
                let _ = ReleaseSemaphore(self.semaphore as Handle, 1, std::ptr::null_mut());
            }
        }
    }

    impl Drop for TokenSource {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.cancel as Handle);
            }
        }
    }

    pub struct JobserverPool {
        handle: Handle,
        job_count: usize,
        name: String,
    }

    // SAFETY: Windows semaphore kernel handles are thread safe.
    unsafe impl Send for JobserverPool {}
    unsafe impl Sync for JobserverPool {}

    impl JobserverPool {
        pub fn create(slot_count: usize) -> Result<Self, JobserverError> {
            if slot_count < 2 {
                return Err(JobserverError::InvalidSlotCount);
            }
            let seq = POOL_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let name = format!("jonin_jobserver_pool_{}_{}", std::process::id(), seq);
            let cname =
                CString::new(name.as_str()).map_err(|err| JobserverError::Os(err.to_string()))?;
            let count = i32::try_from(slot_count - 1)
                .map_err(|_| JobserverError::Os(String::from("slot count exceeds i32::MAX")))?;
            // SAFETY: cname is a valid NUL terminated string; kernel creates the semaphore.
            let handle =
                unsafe { CreateSemaphoreA(std::ptr::null(), count, count, cname.as_ptr()) };
            if handle.is_null() {
                return Err(JobserverError::Os(format!(
                    "CreateSemaphoreA failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            Ok(Self {
                handle,
                job_count: slot_count,
                name,
            })
        }

        pub fn makeflags_value(&self) -> String {
            format!(" -j{} --jobserver-auth={}", self.job_count, self.name)
        }
    }

    impl Drop for JobserverPool {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: handle was returned by CreateSemaphoreA and closed once here.
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
            }
        }
    }

    pub struct JobserverClient {
        handle: Handle,
        has_implicit: bool,
        waiter: Option<TokenWaiter>,
    }

    // SAFETY: Windows semaphore kernel handles are thread safe.
    unsafe impl Send for JobserverClient {}

    impl JobserverClient {
        pub fn connect(sem_name: &str) -> Result<Self, JobserverError> {
            let cname =
                CString::new(sem_name).map_err(|err| JobserverError::Os(err.to_string()))?;
            // SAFETY: cname is a valid NUL terminated string.
            let handle = unsafe { OpenSemaphoreA(SEMAPHORE_ALL_ACCESS, 0, cname.as_ptr()) };
            if handle.is_null() {
                return Err(JobserverError::Os(format!(
                    "OpenSemaphoreA('{sem_name}') failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            Ok(Self {
                handle,
                has_implicit: true,
                waiter: None,
            })
        }

        pub fn wake_on_token(&mut self, wake: Box<dyn Fn() + Send>) -> io::Result<()> {
            let cancel = unsafe { CreateEventA(std::ptr::null(), 0, 0, std::ptr::null()) };
            if cancel.is_null() {
                return Err(io::Error::last_os_error());
            }
            let source = TokenSource {
                semaphore: self.handle as usize,
                cancel: cancel as usize,
            };
            self.waiter = Some(TokenWaiter::spawn(source, wake)?);
            Ok(())
        }

        pub fn request_token(&self) -> bool {
            self.waiter.as_ref().is_some_and(|waiter| {
                waiter.request();
                true
            })
        }

        pub fn cancel_request(&self) {
            if let Some(waiter) = &self.waiter {
                waiter.cancel();
            }
        }

        pub fn try_acquire(&mut self) -> Option<JobSlot> {
            if self.has_implicit {
                self.has_implicit = false;
                return Some(JobSlot {
                    implicit: true,
                    token: 0,
                });
            }
            if let Some(token) = self.waiter.as_ref().and_then(TokenWaiter::take) {
                return Some(JobSlot {
                    implicit: false,
                    token,
                });
            }
            // SAFETY: handle is open and valid for self's lifetime.
            let res = unsafe { WaitForSingleObject(self.handle, 0) };
            match res {
                WAIT_OBJECT_0 => Some(JobSlot {
                    implicit: false,
                    token: b'+',
                }),
                WAIT_TIMEOUT => None,
                _ => None,
            }
        }

        pub fn release(&mut self, slot: JobSlot) {
            if slot.implicit {
                self.has_implicit = true;
                return;
            }
            // SAFETY: handle is open and valid; releases 1 slot back to the semaphore.
            unsafe {
                let _ = ReleaseSemaphore(self.handle, 1, std::ptr::null_mut());
            }
        }
    }

    impl Drop for JobserverClient {
        fn drop(&mut self) {
            self.waiter = None;
            if !self.handle.is_null() {
                // SAFETY: handle was returned by OpenSemaphoreA and closed once here.
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
            }
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::ffi::CString;
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use super::{JobSlot, JobserverError, TokenWaiter, WaitShared, POOL_COUNTER};

    #[cfg(target_os = "linux")]
    type NfdsT = std::ffi::c_ulong;
    #[cfg(not(target_os = "linux"))]
    type NfdsT = std::ffi::c_uint;

    const POLLIN: i16 = 1;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const O_NONBLOCK: i32 = 0o4000;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const O_NONBLOCK: i32 = 0x0004;

    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    unsafe extern "C" {
        fn mkfifo(path: *const std::ffi::c_char, mode: u32) -> i32;
        fn poll(fds: *mut PollFd, nfds: NfdsT, timeout: i32) -> i32;
    }

    pub(super) struct TokenSource {
        file: Arc<File>,
    }

    impl TokenSource {
        pub(super) fn wait(&self, shared: &WaitShared) -> Option<u8> {
            loop {
                let mut fd = PollFd {
                    fd: self.file.as_raw_fd(),
                    events: POLLIN,
                    revents: 0,
                };
                let ready = unsafe { poll(&raw mut fd, 1, 100) };
                {
                    let state = shared.lock();
                    if !state.wanted || state.shutdown {
                        return None;
                    }
                }
                if ready < 0 {
                    thread::sleep(Duration::from_millis(10));
                } else if ready > 0 {
                    let mut byte = [0u8; 1];
                    if matches!((&*self.file).read(&mut byte), Ok(1)) {
                        return Some(byte[0]);
                    }
                }
            }
        }

        pub(super) fn cancel(&self) {}

        pub(super) fn put_back(&self, token: u8) {
            let _ = (&*self.file).write_all(&[token]);
        }
    }

    pub struct JobserverPool {
        _keepalive: File,
        fifo_path: PathBuf,
        job_count: usize,
    }

    impl JobserverPool {
        pub fn create(slot_count: usize) -> Result<Self, JobserverError> {
            if slot_count < 2 {
                return Err(JobserverError::InvalidSlotCount);
            }
            let seq = POOL_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let fifo_path = std::env::temp_dir().join(format!(
                "jonin_jobserver_fifo_{}_{}",
                std::process::id(),
                seq
            ));
            let _ = fs::remove_file(&fifo_path);
            let cpath = CString::new(fifo_path.to_string_lossy().as_bytes())
                .map_err(|err| JobserverError::Os(err.to_string()))?;
            // SAFETY: cpath is a valid NUL terminated path.
            let rc = unsafe { mkfifo(cpath.as_ptr(), 0o600) };
            if rc != 0 {
                return Err(JobserverError::Os(format!(
                    "mkfifo failed: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let mut keepalive = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&fifo_path)
                .map_err(|err| JobserverError::Os(err.to_string()))?;
            let tokens = vec![b'+'; slot_count - 1];
            keepalive
                .write_all(&tokens)
                .map_err(|err| JobserverError::Os(err.to_string()))?;
            Ok(Self {
                _keepalive: keepalive,
                fifo_path,
                job_count: slot_count,
            })
        }

        pub fn makeflags_value(&self) -> String {
            format!(
                " -j{} --jobserver-auth=fifo:{}",
                self.job_count,
                self.fifo_path.display()
            )
        }
    }

    impl Drop for JobserverPool {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.fifo_path);
        }
    }

    pub struct JobserverClient {
        file: Arc<File>,
        has_implicit: bool,
        waiter: Option<TokenWaiter>,
    }

    impl JobserverClient {
        pub fn connect(fifo_path: &str) -> Result<Self, JobserverError> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(O_NONBLOCK)
                .open(fifo_path)
                .map_err(|err| JobserverError::Os(err.to_string()))?;
            Ok(Self {
                file: Arc::new(file),
                has_implicit: true,
                waiter: None,
            })
        }

        pub fn wake_on_token(&mut self, wake: Box<dyn Fn() + Send>) -> io::Result<()> {
            let source = TokenSource {
                file: Arc::clone(&self.file),
            };
            self.waiter = Some(TokenWaiter::spawn(source, wake)?);
            Ok(())
        }

        pub fn request_token(&self) -> bool {
            self.waiter.as_ref().is_some_and(|waiter| {
                waiter.request();
                true
            })
        }

        pub fn cancel_request(&self) {
            if let Some(waiter) = &self.waiter {
                waiter.cancel();
            }
        }

        pub fn try_acquire(&mut self) -> Option<JobSlot> {
            if self.has_implicit {
                self.has_implicit = false;
                return Some(JobSlot {
                    implicit: true,
                    token: 0,
                });
            }
            if let Some(token) = self.waiter.as_ref().and_then(TokenWaiter::take) {
                return Some(JobSlot {
                    implicit: false,
                    token,
                });
            }
            let mut byte = [0u8; 1];
            match (&*self.file).read(&mut byte) {
                Ok(1) => Some(JobSlot {
                    implicit: false,
                    token: byte[0],
                }),
                _ => None,
            }
        }

        pub fn release(&mut self, slot: JobSlot) {
            if slot.implicit {
                self.has_implicit = true;
                return;
            }
            let _ = (&*self.file).write_all(&[slot.token]);
        }
    }
}

pub use platform::{JobserverClient, JobserverPool};

pub fn connect_from_auth(auth: &JobserverAuth) -> Result<Option<JobserverClient>, JobserverError> {
    match auth {
        #[cfg(windows)]
        JobserverAuth::Semaphore(name) => JobserverClient::connect(name).map(Some),
        #[cfg(unix)]
        JobserverAuth::Fifo(path) => JobserverClient::connect(path).map(Some),
        JobserverAuth::UnsupportedPipe => Err(JobserverError::UnsupportedProtocol(
            "pipe-based jobserver protocol is not supported",
        )),
        JobserverAuth::Disabled => Ok(None),
    }
}

pub fn create_local_client_from_pool(pool: &JobserverPool) -> io::Result<JobserverClient> {
    let flags = pool.makeflags_value();
    let auth =
        parse_makeflags(&flags).ok_or_else(|| io::Error::other("failed to parse own MAKEFLAGS"))?;
    connect_from_auth(&auth)
        .map_err(|err| io::Error::other(err.to_string()))?
        .ok_or_else(|| io::Error::other("jobserver pool disabled"))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn jobserver_pool_and_client_roundtrip() {
        const SLOTS: usize = 6;
        let pool = JobserverPool::create(SLOTS).expect("create pool");
        let makeflags = pool.makeflags_value();
        assert!(makeflags.contains("-j6 --jobserver-auth="));

        let mut client = create_local_client_from_pool(&pool).expect("connect client");
        let first = client.try_acquire().expect("implicit slot");
        assert!(first.implicit);

        let mut acquired = vec![first];
        for _ in 1..SLOTS {
            let slot = client.try_acquire().expect("explicit slot");
            assert!(!slot.implicit);
            acquired.push(slot);
        }
        assert_eq!(client.try_acquire(), None);

        let released = acquired.pop().expect("pop slot");
        client.release(released);
        let reacquired = client.try_acquire().expect("reacquired slot");
        assert!(!reacquired.implicit);
    }

    fn starved_client(pool: &JobserverPool) -> (JobserverClient, JobSlot) {
        let mut client = create_local_client_from_pool(pool).expect("connect client");
        assert!(client.try_acquire().expect("implicit slot").implicit);
        let slot = client.try_acquire().expect("explicit slot");
        assert_eq!(client.try_acquire(), None);
        (client, slot)
    }

    fn acquire_within(client: &mut JobserverClient, limit: Duration) -> Option<JobSlot> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(slot) = client.try_acquire() {
                return Some(slot);
            }
            if Instant::now() > deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn jobserver_waiter_wakes_with_a_released_token() {
        let pool = JobserverPool::create(2).expect("create pool");
        let (mut client, slot) = starved_client(&pool);
        let (tx, rx) = mpsc::channel();
        client
            .wake_on_token(Box::new(move || {
                let _ = tx.send(());
            }))
            .expect("start waiter");

        assert!(client.request_token());
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        client.release(slot);
        rx.recv_timeout(Duration::from_secs(10)).expect("woken");
        assert!(!client.try_acquire().expect("delivered slot").implicit);
        assert_eq!(client.try_acquire(), None);
    }

    #[test]
    fn jobserver_cancelled_request_leaves_the_token_in_the_pool() {
        let pool = JobserverPool::create(2).expect("create pool");
        let (mut client, slot) = starved_client(&pool);
        client.wake_on_token(Box::new(|| {})).expect("start waiter");

        assert!(client.request_token());
        client.cancel_request();
        client.release(slot);
        let mut other = create_local_client_from_pool(&pool).expect("connect other");
        assert!(other.try_acquire().expect("implicit slot").implicit);
        assert!(acquire_within(&mut other, Duration::from_secs(10)).is_some());
    }

    #[test]
    fn jobserver_dropped_client_returns_a_delivered_token() {
        let pool = JobserverPool::create(2).expect("create pool");
        let (mut client, slot) = starved_client(&pool);
        let (tx, rx) = mpsc::channel();
        client
            .wake_on_token(Box::new(move || {
                let _ = tx.send(());
            }))
            .expect("start waiter");

        assert!(client.request_token());
        client.release(slot);
        rx.recv_timeout(Duration::from_secs(10)).expect("woken");
        drop(client);
        let mut other = create_local_client_from_pool(&pool).expect("connect other");
        assert!(other.try_acquire().expect("implicit slot").implicit);
        assert!(other.try_acquire().is_some());
    }

    #[test]
    fn jobserver_rejects_single_slot_pool() {
        assert_eq!(
            JobserverPool::create(1).err(),
            Some(JobserverError::InvalidSlotCount)
        );
    }

    #[test]
    fn parse_makeflags_handles_disabled_and_pipe() {
        assert_eq!(
            parse_makeflags("-j8 --jobserver-fds=-1,-1"),
            Some(JobserverAuth::Disabled)
        );
        assert_eq!(
            parse_makeflags("-j8 --jobserver-auth=3,4"),
            Some(JobserverAuth::UnsupportedPipe)
        );
        assert_eq!(parse_makeflags("-s -w"), None);
    }
}
