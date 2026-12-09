#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    let result = std::env::current_exe().and_then(|launcher| {
        let daemon = daemon_path(&launcher);
        windows::run(&daemon, std::env::args_os().skip(1))
    });
    std::process::exit(result.unwrap_or(1) as i32);
}

#[cfg(not(windows))]
fn main() {
    eprintln!("senatedw is a Windows Task Scheduler launcher");
    std::process::exit(1);
}

#[cfg(any(windows, test))]
fn daemon_path(launcher: &std::path::Path) -> std::path::PathBuf {
    launcher.with_file_name("senated.exe")
}

/// Append one quoted argument for the Windows CRT, doubling backslashes
/// before embedded quotes and before the closing quote.
#[cfg(any(windows, test))]
fn append_argument(line: &mut Vec<u16>, arg: impl IntoIterator<Item = u16>) {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    line.extend([b' ' as u16, QUOTE]);
    let mut slashes = 0;
    for unit in arg {
        match unit {
            SLASH => slashes += 1,
            QUOTE => {
                line.extend(std::iter::repeat_n(SLASH, 2 * slashes + 1));
                slashes = 0;
                line.push(QUOTE);
            }
            _ => {
                line.extend(std::iter::repeat_n(SLASH, slashes));
                slashes = 0;
                line.push(unit);
            }
        }
    }
    line.extend(std::iter::repeat_n(SLASH, 2 * slashes));
    line.push(QUOTE);
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod windows {
    use std::ffi::OsString;
    use std::io;
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{
        GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CreateProcessW, DeleteProcThreadAttributeList,
        EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
    };

    struct Attributes(Vec<usize>);

    impl Attributes {
        fn new() -> io::Result<Self> {
            let mut size = 0;
            // SAFETY: A null list requests the required storage size.
            unsafe { InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut size) };
            if size == 0 {
                return Err(io::Error::last_os_error());
            }
            // Pointer-sized elements provide the alignment of the native list.
            let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
            // SAFETY: The buffer has the size returned by the sizing call.
            check(unsafe {
                InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 2, 0, &mut size)
            })?;
            Ok(Self(storage))
        }

        fn raw(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
            self.0.as_mut_ptr().cast()
        }
    }

    impl Drop for Attributes {
        fn drop(&mut self) {
            // SAFETY: The list was initialized successfully and is still allocated.
            unsafe { DeleteProcThreadAttributeList(self.raw()) };
        }
    }

    fn check(ok: i32) -> io::Result<()> {
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub(super) fn run(daemon: &Path, args: impl IntoIterator<Item = OsString>) -> io::Result<u32> {
        let path: Vec<u16> = daemon.as_os_str().encode_wide().chain([0]).collect();
        // argv[0] is a quoted executable path. Windows file names cannot contain quotes.
        let mut line: Vec<u16> = [b'"' as u16]
            .into_iter()
            .chain(path.iter().copied().take(path.len() - 1))
            .chain([b'"' as u16])
            .collect();
        for arg in args {
            super::append_argument(&mut line, arg.encode_wide());
        }
        line.push(0);

        // SAFETY: Null attributes and name create an anonymous, non-inheritable job.
        let job = unsafe { CreateJobObjectW(null(), null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The successful call transferred ownership of this handle.
        let job = unsafe { OwnedHandle::from_raw_handle(job) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // The daemon owns separate jobs for managed agents. Detached terminal
        // hosts also have their own lifecycle across daemon restarts.
        limits.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
        // SAFETY: The handle is open and the information class matches the buffer.
        check(unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of_val(&limits) as u32,
            )
        })?;

        let security = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: null_mut(),
            bInheritHandle: 1,
        };
        const NUL: [u16; 4] = [b'N' as u16, b'U' as u16, b'L' as u16, 0];
        // SAFETY: The device name is NUL-terminated and the attributes are initialized.
        let stdio = unsafe {
            CreateFileW(
                NUL.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                &security,
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if stdio == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: The successful call transferred ownership of this handle.
        let stdio = unsafe { OwnedHandle::from_raw_handle(stdio) };
        let handles = [stdio.as_raw_handle()];
        let jobs = [job.as_raw_handle()];
        let mut attributes = Attributes::new()?;
        for (key, value) in [
            (PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles),
            (PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs),
        ] {
            // SAFETY: The value arrays and their handles outlive the attribute list.
            check(unsafe {
                UpdateProcThreadAttribute(
                    attributes.raw(),
                    0,
                    key as usize,
                    value.as_ptr().cast(),
                    size_of::<HANDLE>(),
                    null_mut(),
                    null_mut(),
                )
            })?;
        }
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = handles[0];
        startup.StartupInfo.hStdOutput = handles[0];
        startup.StartupInfo.hStdError = handles[0];
        startup.lpAttributeList = attributes.raw();
        let mut child = PROCESS_INFORMATION::default();
        // SAFETY: The paths, mutable command line, startup info and attributes
        // are valid for the call. Only the NUL handle is inherited.
        check(unsafe {
            CreateProcessW(
                path.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
                null(),
                null(),
                &startup.StartupInfo,
                &mut child,
            )
        })?;
        // SAFETY: CreateProcessW returned two owned handles.
        let process = unsafe { OwnedHandle::from_raw_handle(child.hProcess) };
        drop(unsafe { OwnedHandle::from_raw_handle(child.hThread) });
        drop(attributes);
        drop(stdio);

        // SAFETY: The process handle stays open throughout both calls.
        if unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error());
        }
        let mut code = 0;
        check(unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) })?;
        Ok(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_is_a_sibling_regardless_of_working_directory() {
        let dir = std::path::Path::new("path with spaces").join("議会");
        assert_eq!(
            daemon_path(&dir.join("senatedw.exe")),
            dir.join("senated.exe")
        );
    }

    #[test]
    fn arguments_keep_empty_values_quotes_backslashes_and_utf16() {
        for (arg, expected) in [
            ("", r#" """#),
            ("a b", r#" "a b""#),
            (r#"a\"b"#, r#" "a\\\"b""#),
            (r"議会\", r#" "議会\\""#),
        ] {
            let mut line = Vec::new();
            append_argument(&mut line, arg.encode_utf16());
            assert_eq!(line, expected.encode_utf16().collect::<Vec<_>>());
        }
        let mut line = Vec::new();
        append_argument(&mut line, [0xd800]);
        assert_eq!(line, [32, 34, 0xd800, 34]);
    }
}
