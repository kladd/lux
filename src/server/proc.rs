//! What the kernel reports about another process: /proc on Linux, libproc
//! and sysctl on macOS. Every lookup is best effort, since the process may
//! exit or exec mid-read.

use std::path::PathBuf;

/// The kernel's short command name, which may be truncated.
#[cfg(not(target_os = "macos"))]
pub fn comm(pid: i32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|comm| comm.trim().to_string())
        .unwrap_or_default()
}

/// The argument vector, without empty arguments.
#[cfg(not(target_os = "macos"))]
pub fn argv(pid: i32) -> Vec<String> {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    cmdline
        .split(|b| *b == 0)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect()
}

/// The executable's real path.
#[cfg(not(target_os = "macos"))]
pub fn exe(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(not(target_os = "macos"))]
pub fn cwd(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// The parent's pid.
#[cfg(not(target_os = "macos"))]
pub fn parent(pid: i32) -> Option<i32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The parenthesized command name may itself hold spaces and
    // parentheses, so the fields are counted from its last one.
    let (_, fields) = stat.rsplit_once(')')?;
    fields.split_whitespace().nth(1)?.parse().ok()
}

/// The parent's pid.
#[cfg(target_os = "macos")]
pub fn parent(pid: i32) -> Option<i32> {
    // SAFETY: the struct is plain integers and byte arrays, valid zeroed.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the kernel writes at most `size` bytes into `info`.
    let written =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if written < size {
        return None;
    }
    i32::try_from(info.pbi_ppid).ok()
}

/// The kernel's short command name, which may be truncated.
#[cfg(target_os = "macos")]
pub fn comm(pid: i32) -> String {
    let mut buf = [0u8; 2 * libc::MAXCOMLEN + 1];
    // SAFETY: the kernel writes at most the given size into `buf`.
    let len = unsafe { libc::proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    let len = usize::try_from(len).unwrap_or(0).min(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

/// The argument vector, without empty arguments.
#[cfg(target_os = "macos")]
pub fn argv(pid: i32) -> Vec<String> {
    procargs(pid)
        .as_deref()
        .map(parse_procargs)
        .unwrap_or_default()
}

/// The executable's real path.
#[cfg(target_os = "macos")]
pub fn exe(pid: i32) -> Option<PathBuf> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the kernel writes at most the given size into `buf`.
    let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    let len = usize::try_from(len).ok().filter(|len| *len > 0)?;
    Some(path_from_bytes(&buf[..len.min(buf.len())]))
}

#[cfg(target_os = "macos")]
pub fn cwd(pid: i32) -> Option<PathBuf> {
    // SAFETY: the struct is plain integers and byte arrays, valid zeroed.
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: the kernel writes at most `size` bytes into `info`.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if written < size {
        return None;
    }
    // Each path component array is `c_char`; flatten to the bytes before
    // the terminator.
    let path: Vec<u8> = info
        .pvi_cdir
        .vip_path
        .iter()
        .flatten()
        .map(|c| *c as u8)
        .take_while(|b| *b != 0)
        .collect();
    (!path.is_empty()).then(|| path_from_bytes(&path))
}

#[cfg(target_os = "macos")]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

/// The raw `KERN_PROCARGS2` block for a process the caller may inspect.
#[cfg(target_os = "macos")]
fn procargs(pid: i32) -> Option<Vec<u8>> {
    let mut argmax: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    // SAFETY: `argmax` is `size` bytes, and no new value is set.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            (&raw mut argmax).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let mut buf = vec![0u8; usize::try_from(argmax).ok()?];
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: `buf` is `len` bytes, and no new value is set.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    buf.truncate(len);
    Some(buf)
}

/// Arguments from a `KERN_PROCARGS2` block: an argument count, the
/// executable path, NUL padding, then the NUL-terminated arguments with
/// the environment after them.
#[cfg(any(target_os = "macos", test))]
fn parse_procargs(block: &[u8]) -> Vec<String> {
    let Some((count, rest)) = block.split_first_chunk::<4>() else {
        return Vec::new();
    };
    let count = usize::try_from(i32::from_ne_bytes(*count)).unwrap_or(0);
    let path_end = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
    let rest = &rest[path_end..];
    let args_start = rest.iter().position(|b| *b != 0).unwrap_or(rest.len());
    rest[args_start..]
        .split(|b| *b == 0)
        .take(count)
        .filter(|arg| !arg.is_empty())
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{argv, comm, cwd, exe, parent, parse_procargs};

    #[test]
    fn a_running_process_reports_its_command_arguments_and_paths() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .current_dir("/")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        // The child is forked before it execs.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while comm(pid) != "sleep" && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let seen = (comm(pid), argv(pid), exe(pid), cwd(pid));
        child.kill().unwrap();
        child.wait().unwrap();
        let (comm, argv, exe, cwd) = seen;
        assert_eq!(comm, "sleep");
        assert_eq!(argv, ["sleep", "30"]);
        assert_eq!(exe.unwrap().file_name().unwrap(), "sleep");
        assert_eq!(cwd.unwrap(), std::path::Path::new("/"));
    }

    #[test]
    fn a_child_reports_this_process_as_its_parent() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let seen = parent(child.id() as i32);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(seen, Some(std::process::id() as i32));
    }

    #[test]
    fn a_missing_process_reports_nothing() {
        // Above any pid either kernel hands out.
        let pid = i32::MAX;
        assert_eq!(comm(pid), "");
        assert!(argv(pid).is_empty());
        assert_eq!(exe(pid), None);
        assert_eq!(cwd(pid), None);
        assert_eq!(parent(pid), None);
    }

    fn block(count: i32, tail: &[u8]) -> Vec<u8> {
        [&count.to_ne_bytes()[..], tail].concat()
    }

    #[test]
    fn procargs_yield_only_the_counted_arguments() {
        let block = block(
            3,
            b"/usr/bin/node\0\0\0\0node\0/opt/bin/claude.js\0--resume\0HOME=/Users/kyle\0",
        );
        assert_eq!(
            parse_procargs(&block),
            ["node", "/opt/bin/claude.js", "--resume"]
        );
    }

    #[test]
    fn procargs_skip_empty_arguments() {
        let block = block(3, b"/bin/sh\0\0sh\0\0-c\0TERM=xterm\0");
        assert_eq!(parse_procargs(&block), ["sh", "-c"]);
    }

    #[test]
    fn truncated_procargs_yield_nothing() {
        assert!(parse_procargs(&[1, 0]).is_empty());
        assert!(parse_procargs(&block(2, b"/bin/sh")).is_empty());
    }
}
