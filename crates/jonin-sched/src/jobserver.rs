use std::fmt;
use std::io;
use std::sync::atomic::AtomicUsize;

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

#[cfg(windows)]
mod platform {
    use std::ffi::{c_void, CString};

    use super::{JobSlot, JobserverError, POOL_COUNTER};

    type Handle = *mut c_void;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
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
        fn ReleaseSemaphore(handle: Handle, release_count: i32, prev_count: *mut i32) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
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
            })
        }

        pub fn try_acquire(&mut self) -> Option<JobSlot> {
            if self.has_implicit {
                self.has_implicit = false;
                return Some(JobSlot {
                    implicit: true,
                    token: 0,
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
    use std::io::{Read, Write};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::PathBuf;

    use super::{JobSlot, JobserverError, POOL_COUNTER};

    #[cfg(any(target_os = "linux", target_os = "android"))]
    const O_NONBLOCK: i32 = 0o4000;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    const O_NONBLOCK: i32 = 0x0004;

    unsafe extern "C" {
        fn mkfifo(path: *const std::ffi::c_char, mode: u32) -> i32;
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
        file: File,
        has_implicit: bool,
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
                file,
                has_implicit: true,
            })
        }

        pub fn try_acquire(&mut self) -> Option<JobSlot> {
            if self.has_implicit {
                self.has_implicit = false;
                return Some(JobSlot {
                    implicit: true,
                    token: 0,
                });
            }
            let mut byte = [0u8; 1];
            match self.file.read(&mut byte) {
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
            let _ = self.file.write_all(&[slot.token]);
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
