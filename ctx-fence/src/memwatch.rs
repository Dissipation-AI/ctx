//! The memory limit on macOS, which has no per-account memory limit of its own (Linux holds it in
//! the account's slice). While an account's ctx server runs, the helper process that started it
//! (root, waiting for it) watches every process of the account: when their memory together is
//! over the account's `memory` limit, it stops the largest command (its process group) and says
//! so in that command's terminal. One watcher per account at a time: the others wait on a lock
//! and take over when it ends.

/// One of the account's processes: its group and its memory (the footprint macOS counts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Proc {
    pub pid: i32,
    pub pgid: i32,
    pub bytes: u64,
}

/// The process group to stop and its memory, if `procs` together are over `limit` bytes: the
/// group using the most.
pub fn over(procs: &[Proc], limit: u64) -> Option<(i32, u64)> {
    let total: u64 = procs.iter().map(|p| p.bytes).sum();
    if total <= limit {
        return None;
    }
    let mut groups: std::collections::BTreeMap<i32, u64> = std::collections::BTreeMap::new();
    for p in procs {
        *groups.entry(p.pgid).or_default() += p.bytes;
    }
    groups.into_iter().max_by_key(|(g, b)| (*b, std::cmp::Reverse(*g)))
}

/// `bytes` for people: "8.3 GB", "512 MB".
pub fn size(bytes: u64) -> String {
    let gb = bytes as f64 / (1u64 << 30) as f64;
    if gb >= 1.0 { format!("{gb:.1} GB") } else { format!("{} MB", bytes >> 20) }
}

#[cfg(target_os = "macos")]
pub use mac::until_exit;

#[cfg(target_os = "macos")]
mod mac {
    use super::{Proc, over, size};
    use crate::{config, sys};
    use std::ffi::CStr;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::time::Duration;

    const PROC_UID_ONLY: u32 = 4;
    const TICK: Duration = Duration::from_secs(1);
    /// Ticks between readings of the record (a changed limit holds within this many seconds).
    const RELOAD: u32 = 10;

    unsafe extern "C" {
        fn devname(dev: libc::dev_t, kind: libc::mode_t) -> *const libc::c_char;
    }

    /// Wait for `pid` (the account's ctx server) to end, watching `name`'s memory meanwhile.
    pub fn until_exit(pid: i32, name: &str, uid: u32) {
        let dir = std::path::Path::new(config::RUN).join("memory");
        let _ = std::fs::create_dir_all(&dir);
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(name)).ok();
        let mut watching = false;
        let mut limit: Option<u64> = None;
        let mut tick: u32 = 0;
        let mut quiet: u32 = 0;
        loop {
            let mut status = 0;
            // SAFETY: polls our own child.
            let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            if r == pid || (r < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)) {
                return;
            }
            if !watching && let Some(f) = &lock {
                // SAFETY: flock on a file we hold open; released when this process ends.
                watching = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
            }
            if watching {
                if tick.is_multiple_of(RELOAD) {
                    limit = memory_limit(name);
                }
                tick = tick.wrapping_add(1);
                if quiet > 0 {
                    quiet -= 1;
                } else if let Some(l) = limit {
                    let procs = processes(uid);
                    if let Some((pgid, bytes)) = over(&procs, l) {
                        let total: u64 = procs.iter().map(|p| p.bytes).sum();
                        stop(name, pgid, bytes, total, l);
                        // Give the memory time to come back before measuring again.
                        quiet = 2;
                    }
                }
            }
            std::thread::sleep(TICK);
        }
    }

    /// The account's memory limit as the record says now (an agent's falls back to the machine's
    /// defaults, as its other limits do).
    fn memory_limit(name: &str) -> Option<u64> {
        let (m, a) = config::Desired::load_one(&config::etc(), name).ok()?;
        let l = if a.kind == config::Kind::Agent { a.limits.or(&m.defaults.limits) } else { a.limits };
        l.memory.as_deref().and_then(config::bytes)
    }

    fn processes(uid: u32) -> Vec<Proc> {
        let mut pids = vec![0i32; 4096];
        // SAFETY: the buffer is as large as we say.
        let n = unsafe {
            libc::proc_listpids(PROC_UID_ONLY, uid, pids.as_mut_ptr().cast(), (pids.len() * 4) as libc::c_int)
        };
        if n <= 0 {
            return Vec::new();
        }
        pids.truncate(n as usize / 4);
        pids.into_iter()
            .filter(|&p| p > 0)
            .filter_map(|pid| {
                let info = bsdinfo(pid)?;
                // PROC_UID_ONLY matches the effective uid; count only processes that are the
                // account's through and through.
                if info.pbi_uid != uid {
                    return None;
                }
                Some(Proc { pid, pgid: info.pbi_pgid as i32, bytes: footprint(pid)? })
            })
            .collect()
    }

    fn bsdinfo(pid: i32) -> Option<libc::proc_bsdinfo> {
        // SAFETY: a zeroed plain-data struct, filled by the kernel up to its size.
        unsafe {
            let mut info: libc::proc_bsdinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
            (libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), size)
                == size)
                .then_some(info)
        }
    }

    fn footprint(pid: i32) -> Option<u64> {
        // SAFETY: a zeroed plain-data struct of the flavour asked for.
        unsafe {
            let mut r: libc::rusage_info_v4 = std::mem::zeroed();
            (libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, (&mut r as *mut libc::rusage_info_v4).cast()) == 0)
                .then_some(r.ri_phys_footprint)
        }
    }

    fn stop(name: &str, pgid: i32, bytes: u64, total: u64, limit: u64) {
        let info = bsdinfo(pgid);
        let command = info
            .map(|i| {
                // SAFETY: pbi_comm is NUL-terminated within its array.
                unsafe { CStr::from_ptr(i.pbi_comm.as_ptr()) }.to_string_lossy().into_owned()
            })
            .unwrap_or_else(|| "a command".into());
        // SAFETY: signals a process group of the account's.
        let killed = unsafe { libc::killpg(pgid, libc::SIGKILL) } == 0;
        let line = format!(
            "{name}'s programs used {} of memory, over its limit of {}: {} {command} (process group {pgid}, {})",
            size(total),
            size(limit),
            if killed { "stopped" } else { "couldn't stop" },
            size(bytes)
        );
        sys::log(&line);
        // Said in the command's own terminal, where whoever ran it looks.
        if let Some(tdev) = info.map(|i| i.e_tdev).filter(|&d| d != 0 && d != u32::MAX) {
            // SAFETY: devname returns a static name or NULL.
            let p = unsafe { devname(tdev as libc::dev_t, libc::S_IFCHR) };
            if !p.is_null() {
                let dev = format!("/dev/{}", unsafe { CStr::from_ptr(p) }.to_string_lossy());
                if let Ok(mut t) = std::fs::OpenOptions::new().write(true).open(dev) {
                    let _ = write!(t, "\r\nctx-fence: {line}\r\n");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: i32, pgid: i32, mb: u64) -> Proc {
        Proc { pid, pgid, bytes: mb << 20 }
    }

    #[test]
    fn under_the_limit_nothing_stops() {
        assert_eq!(over(&[p(1, 1, 100), p(2, 2, 200)], 300 << 20), None);
    }

    #[test]
    fn over_it_the_largest_group_stops() {
        // A shell (group 10) and two commands; group 20 is two processes that together are largest.
        let procs = [p(10, 10, 50), p(20, 20, 300), p(21, 20, 300), p(30, 30, 500)];
        assert_eq!(over(&procs, 1000 << 20), Some((20, 600 << 20)));
    }

    #[test]
    fn sizes_read_as_people_say_them() {
        assert_eq!(size(512 << 20), "512 MB");
        assert_eq!(size(8 << 30), "8.0 GB");
    }
}
