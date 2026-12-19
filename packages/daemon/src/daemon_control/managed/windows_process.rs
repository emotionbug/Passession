use super::{ProcessFacts, environment_pairs, owned_entry};
use anyhow::{Context, Result};
use std::{
    ffi::OsString,
    io,
    mem::MaybeUninit,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::null_mut,
};
use windows_sys::{
    Wdk::System::Threading::{
        NtQueryInformationProcess, ProcessBasicInformation, ProcessWow64Information,
    },
    Win32::{
        Foundation::{ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE, LocalFree, STILL_ACTIVE},
        System::{
            Diagnostics::{
                Debug::ReadProcessMemory,
                ToolHelp::{
                    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                    TH32CS_SNAPPROCESS,
                },
            },
            Memory::{MEMORY_BASIC_INFORMATION, VirtualQueryEx},
            RemoteDesktop::ProcessIdToSessionId,
            Threading::{
                OpenProcess, PROCESS_BASIC_INFORMATION, PROCESS_NAME_WIN32,
                PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
                QueryFullProcessImageNameW,
            },
        },
        UI::Shell::CommandLineToArgvW,
    },
};

fn open(pid: u32, access: u32) -> Option<OwnedHandle> {
    let handle = unsafe { OpenProcess(access, 0, pid) };
    (!handle.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn image(handle: HANDLE, buffer: &mut [u16]) -> Option<PathBuf> {
    let mut len = buffer.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buffer.as_mut_ptr(), &mut len)
    };
    (ok != 0).then(|| OsString::from_wide(&buffer[..len as usize]).into())
}

pub(super) fn image_path(pid: u32) -> Option<PathBuf> {
    let process = open(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    image(process.as_raw_handle(), &mut [0; 32768])
}

fn basic_info(handle: HANDLE) -> Option<PROCESS_BASIC_INFORMATION> {
    let mut info = PROCESS_BASIC_INFORMATION::default();
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            ProcessBasicInformation,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
            null_mut(),
        )
    };
    (status >= 0 && info.ExitStatus == STILL_ACTIVE).then_some(info)
}

// RTL_USER_PROCESS_PARAMETERS through Environment. The public SDK reserves
// the current directory fields. P is the *target* pointer width, including WOW64.
#[repr(C)]
struct RemoteString<P> {
    length: u16,
    capacity: u16,
    buffer: P,
}

#[repr(C)]
struct RemoteParameters<P> {
    header: [u32; 4],
    console_handle: P,
    console_flags: u32,
    std_handles: [P; 3],
    cwd: RemoteString<P>,
    cwd_handle: P,
    dll_path: RemoteString<P>,
    image_path: RemoteString<P>,
    command: RemoteString<P>,
    environment: P,
}

struct Parameters {
    cwd: RemoteString<usize>,
    command: RemoteString<usize>,
    environment: usize,
}

// SAFETY: T must accept every bit pattern. Remote pointers are addresses
// only; they are never dereferenced in the inspecting process.
unsafe fn read_value<T>(handle: HANDLE, address: usize) -> Option<T> {
    let mut value = MaybeUninit::<T>::uninit();
    let mut read = 0;
    let ok = unsafe {
        ReadProcessMemory(
            handle,
            address as _,
            value.as_mut_ptr().cast(),
            size_of::<T>(),
            &mut read,
        )
    };
    (ok != 0 && read == size_of::<T>()).then(|| unsafe { value.assume_init() })
}

fn parameters(handle: HANDLE, info: &PROCESS_BASIC_INFORMATION) -> Option<Parameters> {
    // SAFETY: P must be u32 or u64. The PEB starts with four flag bytes
    // (padded to pointer width) and three pointers before ProcessParameters.
    unsafe fn from_peb<P: Into<u64>>(handle: HANDLE, peb: usize) -> Option<Parameters> {
        let address: P = unsafe { read_value(handle, peb.checked_add(4 * size_of::<P>())?)? };
        let params: RemoteParameters<P> = unsafe { read_value(handle, address.into() as usize)? };
        let wide = |s: RemoteString<P>| RemoteString {
            length: s.length,
            capacity: s.capacity,
            buffer: s.buffer.into() as usize,
        };
        Some(Parameters {
            cwd: wide(params.cwd),
            command: wide(params.command),
            environment: params.environment.into() as usize,
        })
    }

    let mut wow64 = 0usize;
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            ProcessWow64Information,
            (&raw mut wow64).cast(),
            size_of_val(&wow64) as u32,
            null_mut(),
        )
    };
    if status < 0 {
        return None;
    }
    unsafe {
        if wow64 != 0 {
            from_peb::<u32>(handle, wow64)
        } else if cfg!(target_pointer_width = "64") {
            from_peb::<u64>(handle, info.PebBaseAddress as usize)
        } else {
            from_peb::<u32>(handle, info.PebBaseAddress as usize)
        }
    }
}

fn read_wide(handle: HANDLE, address: usize, dest: &mut [u16]) -> Option<()> {
    let bytes = size_of_val(dest);
    let mut read = 0;
    let ok = unsafe {
        ReadProcessMemory(
            handle,
            address as _,
            dest.as_mut_ptr().cast(),
            bytes,
            &mut read,
        )
    };
    (ok != 0 && read == bytes).then_some(())
}

impl RemoteString<usize> {
    fn read(&self, handle: HANDLE) -> Option<Vec<u16>> {
        if self.length == 0 || self.length > self.capacity || self.length % 2 != 0 {
            return None;
        }
        let len = usize::from(self.length) / 2;
        let mut buffer = vec![0; len + 1];
        read_wide(handle, self.buffer, &mut buffer[..len])?;
        Some(buffer)
    }
}

impl Parameters {
    fn cwd(&self, handle: HANDLE) -> Option<PathBuf> {
        let path = self.cwd.read(handle)?;
        Some(OsString::from_wide(&path[..path.len() - 1]).into())
    }

    fn command(&self, handle: HANDLE) -> Result<Vec<String>> {
        let Some(line) = self.command.read(handle) else {
            return Ok(Vec::new());
        };
        let mut count = 0;
        let args = unsafe { CommandLineToArgvW(line.as_ptr(), &mut count) };
        if args.is_null() {
            return Ok(Vec::new());
        }
        // CommandLineToArgvW returns one LocalFree allocation containing
        // both the pointer array and the NUL-terminated UTF-16 strings.
        unsafe {
            let result = std::slice::from_raw_parts(args, count as usize)
                .iter()
                .map(|&arg| {
                    let mut len = 0;
                    while *arg.add(len) != 0 {
                        len += 1;
                    }
                    String::from_utf16(std::slice::from_raw_parts(arg, len))
                        .context("Process arguments are not UTF-8")
                })
                .collect();
            LocalFree(args.cast());
            result
        }
    }

    fn environment(&self, handle: HANDLE) -> Option<Vec<OsString>> {
        let mut region = MEMORY_BASIC_INFORMATION::default();
        if unsafe {
            VirtualQueryEx(
                handle,
                self.environment as _,
                &mut region,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        } == 0
        {
            return None;
        }
        let end = (region.BaseAddress as usize).checked_add(region.RegionSize)?;
        let limit = end.checked_sub(self.environment)? / 2;
        // The supervisor's environment is a double-NUL terminated block;
        // don't copy the entire containing heap region.
        let mut buffer = Vec::new();
        while buffer.len() < limit {
            let start = buffer.len();
            buffer.resize(limit.min(start + 2048), 0);
            read_wide(handle, self.environment + start * 2, &mut buffer[start..])?;
            if buffer[start.saturating_sub(1)..]
                .windows(2)
                .any(|pair| pair == [0, 0])
            {
                return Some(
                    buffer
                        .split(|&ch| ch == 0)
                        .take_while(|entry| entry.contains(&(b'=' as u16)))
                        .map(OsString::from_wide)
                        .collect(),
                );
            }
        }
        None
    }
}

pub(super) fn supervisor_environment(pid: u32) -> Result<Vec<OsString>> {
    let process = open(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)
        .context("Daemon supervisor is unavailable")?;
    let handle = process.as_raw_handle();
    basic_info(handle)
        .and_then(|info| parameters(handle, &info))
        .and_then(|params| params.environment(handle))
        .context("Cannot inspect daemon launch options")
}

pub(super) fn process_facts(pid: u32, with_environment: bool) -> Result<Option<ProcessFacts>> {
    let Some(process) = open(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)
        .or_else(|| open(pid, PROCESS_QUERY_LIMITED_INFORMATION))
    else {
        return Ok(None);
    };
    let handle = process.as_raw_handle();
    let Some(info) = basic_info(handle) else {
        return Ok(None);
    };
    let mut session = 0;
    let mut facts = ProcessFacts {
        parent: (info.InheritedFromUniqueProcessId != 0)
            .then_some(info.InheritedFromUniqueProcessId as u32),
        session: (unsafe { ProcessIdToSessionId(pid, &mut session) } != 0).then_some(session),
        ..Default::default()
    };
    if let Some(params) = parameters(handle, &info) {
        facts.cmd = params.command(handle)?;
        facts.cwd = params.cwd(handle);
        if with_environment && let Some(environment) = params.environment(handle) {
            facts.environ = environment_pairs(&environment);
        }
    }
    Ok(Some(facts))
}

/// Inspect only executable and working-directory paths during store cleanup.
pub(super) fn occupied_entries(root: &Path) -> Result<Vec<PathBuf>> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error().into());
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut entries = Vec::new();
    let mut buffer = [0; 32768];
    let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while found != 0 {
        let pid = entry.th32ProcessID;
        if let Some(process) = open(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)
            .or_else(|| open(pid, PROCESS_QUERY_LIMITED_INFORMATION))
        {
            let handle = process.as_raw_handle();
            let cwd = basic_info(handle)
                .and_then(|info| parameters(handle, &info))
                .and_then(|params| params.cwd(handle));
            for path in [image(handle, &mut buffer), cwd].into_iter().flatten() {
                if let Some(entry) = owned_entry(root, &path) {
                    entries.push(entry);
                }
            }
        }
        found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
        return Err(error.into());
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_parameters_match_the_running_test_binary() -> Result<()> {
        let pid = std::process::id();
        let facts = process_facts(pid, true)?.context("Missing process")?;
        assert_eq!(facts.cmd, std::env::args().collect::<Vec<_>>());
        assert_eq!(
            facts.cwd.context("Missing cwd")?.canonicalize()?,
            std::env::current_dir()?.canonicalize()?
        );
        assert!(
            facts
                .environ
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case("SystemRoot"))
        );
        assert_eq!(
            image_path(pid).context("Missing image")?.canonicalize()?,
            std::env::current_exe()?.canonicalize()?
        );
        Ok(())
    }

    #[test]
    fn occupancy_uses_the_store_prefix_for_ordinary_win32_paths() {
        for (root, path) in [
            (r"\\?\C:\install", r"C:\install\runtimes\one\psess.exe"),
            (r"\\?\UNC\host\store", r"\\host\store\runtimes\one"),
        ] {
            let root = Path::new(root);
            assert_eq!(
                owned_entry(root, Path::new(path)),
                Some(root.join(r"runtimes\one"))
            );
        }
    }
}
