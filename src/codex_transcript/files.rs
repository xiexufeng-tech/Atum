use std::path::{Path, PathBuf};

fn relevant(path: &Path) -> bool {
    super::rollout::is_rollout(path)
        || path
            .file_name()
            .is_some_and(|n| n == super::daemon::EVENTS || n == super::daemon::STATE_DB)
}

pub(super) fn open_files(pid: u32) -> Vec<PathBuf> {
    matching_files(pid, relevant)
}

#[cfg(target_os = "linux")]
pub(super) fn matching_files(pid: u32, matches: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .filter(|path| matches(path))
        .collect()
}

#[cfg(target_os = "macos")]
pub(super) fn matching_files(pid: u32, matches: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    use std::ffi::OsStr;
    use std::mem::{size_of, size_of_val, MaybeUninit};
    use std::os::unix::ffi::OsStrExt;

    // Darwin sys/proc_info.h. libc exposes vnode_info_path but not its fd wrapper.
    #[repr(C)]
    struct FileInfo {
        open_flags: u32,
        status: u32,
        offset: libc::off_t,
        kind: i32,
        guard_flags: u32,
    }
    #[repr(C)]
    struct VnodeFdInfoWithPath {
        file: FileInfo,
        vnode: libc::vnode_info_path,
    }
    const PROC_PIDFDVNODEPATHINFO: i32 = 2;
    let pid = pid as libc::pid_t;
    // The kernel returns a size estimate. Reserve extra slots for concurrent opens.
    let size =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if size <= 0 {
        return Vec::new();
    }
    let mut slots = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0
        };
        (size as usize / size_of::<libc::proc_fdinfo>() + 32).min(65536)
    ];
    let byte_count = size_of_val(&slots[..]) as i32;
    let read = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            slots.as_mut_ptr().cast(),
            byte_count,
        )
    };
    if read <= 0 || read >= byte_count {
        return Vec::new();
    }
    slots.truncate(read as usize / size_of::<libc::proc_fdinfo>());
    slots
        .iter()
        .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32)
        .filter_map(|fd| {
            let mut info = MaybeUninit::<VnodeFdInfoWithPath>::zeroed();
            let size = size_of::<VnodeFdInfoWithPath>() as i32;
            let result = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    fd.proc_fd,
                    PROC_PIDFDVNODEPATHINFO,
                    info.as_mut_ptr().cast(),
                    size,
                )
            };
            if result != size {
                return None;
            }
            // Only the initialized, bounded path field is inspected.
            let info = unsafe { info.assume_init() };
            let path = info.vnode.vip_path.as_flattened();
            let end = path.iter().position(|c| *c == 0)?;
            let bytes = unsafe { std::slice::from_raw_parts(path.as_ptr().cast::<u8>(), end) };
            let path = std::path::Path::new(OsStr::from_bytes(bytes));
            matches(path).then(|| path.to_path_buf())
        })
        .collect()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) fn matching_files(_pid: u32, _matches: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    Vec::new()
}
