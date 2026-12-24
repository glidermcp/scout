//! Observe the original parent without launching a shell or polling process names.

#[cfg(unix)]
pub struct Parent(libc::pid_t);

#[cfg(unix)]
impl Parent {
    pub fn capture() -> std::io::Result<Self> {
        // SAFETY: getppid has no pointer arguments or preconditions.
        Ok(Self(unsafe { libc::getppid() }))
    }

    pub fn exited(&self) -> bool {
        // Reparenting changes the relationship even if the old PID is reused.
        // SAFETY: getppid has no pointer arguments or preconditions.
        unsafe { libc::getppid() != self.0 }
    }
}

#[cfg(windows)]
mod windows {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, GetProcessTimes, OpenProcess,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    pub struct Parent(HANDLE);

    impl Drop for Parent {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: each non-null instance owns one handle and closes it once.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    impl Parent {
        pub fn capture() -> std::io::Result<Self> {
            // SAFETY: all pointers refer to initialized structures of the required size.
            unsafe {
                let raw = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
                if raw == INVALID_HANDLE_VALUE {
                    return Err(std::io::Error::last_os_error());
                }
                let snapshot = Self(raw);
                let mut entry: PROCESSENTRY32W = std::mem::zeroed();
                entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
                let mut available = Process32FirstW(snapshot.0, &mut entry);
                while available != 0 {
                    if entry.th32ProcessID == GetCurrentProcessId() {
                        let handle = OpenProcess(
                            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                            0,
                            entry.th32ParentProcessID,
                        );
                        if handle.is_null() {
                            let error = std::io::Error::last_os_error();
                            if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
                                return Ok(Self(std::ptr::null_mut())); // Parent already exited.
                            }
                            return Err(error);
                        }
                        let parent = Self(handle);
                        // A reused PID can point at a process born after this child.
                        if created_at(parent.0)? > created_at(GetCurrentProcess())? {
                            return Ok(Self(std::ptr::null_mut()));
                        }
                        return Ok(parent);
                    }
                    available = Process32NextW(snapshot.0, &mut entry);
                }
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "the parent process was not found",
                ))
            }
        }

        pub fn exited(&self) -> bool {
            // An open handle identifies the original process even after PID reuse.
            // SAFETY: this handle stays valid until Drop; the wait is nonblocking.
            self.0.is_null() || unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
        }
    }

    fn created_at(handle: HANDLE) -> std::io::Result<u64> {
        let mut creation: FILETIME = Default::default();
        let mut exit: FILETIME = Default::default();
        let mut kernel: FILETIME = Default::default();
        let mut user: FILETIME = Default::default();
        // SAFETY: callers supply a live process handle; all outputs are writable.
        if unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) } == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
    }
}

#[cfg(windows)]
pub use windows::Parent;
