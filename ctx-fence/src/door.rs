//! The door: the one way anything starts as an account, and where its fences go on. sshd runs
//! `ctx-fence door` as its forced command for `ctx-agents` (already the account, by then); the
//! helper runs [`confine`] after it has become the account to start its ctx server. Either way: check the
//! account may start, fence it (no_new_privs, seccomp, then Landlock), and exec. The fences pass
//! to every child and can't be removed.

use crate::config::{self, Account, Desired, GrantAccess, Kind, State};
use crate::sys::{Fail, Res};
use std::path::PathBuf;

const SFTP: &str = "/usr/lib/openssh/sftp-server";

/// The account's own runtime folder (ctx's socket): made at login by `ctx-fence pam-session`.
pub fn runtime_dir(name: &str) -> PathBuf {
    crate::config::run_path("run").join(name)
}

/// The folders the account may read (and execute from) and read and write.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Paths {
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
}

/// `{name}` in a machine.toml door path is the account's name.
fn expand(p: &str, name: &str) -> PathBuf {
    PathBuf::from(p.replace("{name}", name))
}

/// What `a` may reach (ctx-os SPEC "ctxos launch" step 6).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn paths(d: &Desired, a: &Account) -> Paths {
    let m = &d.machine;
    let name = &a.name;
    let mut read: Vec<PathBuf> =
        ["/usr", "/etc", "/opt", "/var/lib", "/proc", "/sys"].iter().map(PathBuf::from).collect();
    // /etc/resolv.conf is a link into this folder on systemd-resolved machines: no DNS without it.
    read.push("/run/systemd/resolve".into());
    read.extend(m.door.read.iter().map(|p| expand(p, name)));
    // Connecting to another account's ctx server needs no rule here: Landlock doesn't govern
    // sockets with a path, the access lists `apply` puts on them do.
    let mut write: Vec<PathBuf> = vec![
        m.home_root.join(name),
        "/tmp".into(),
        "/var/tmp".into(),
        "/dev/shm".into(),
        runtime_dir(name),
        m.spaces_root.clone(),
    ];
    if let Some(s) = &m.scratch_root {
        write.push(s.join(name));
    }
    write.extend(m.door.write.iter().map(|p| expand(p, name)));
    for dev in
        ["/dev/null", "/dev/zero", "/dev/full", "/dev/random", "/dev/urandom", "/dev/tty", "/dev/pts", "/dev/ptmx"]
    {
        write.push(dev.into());
    }
    for e in std::fs::read_dir("/dev").into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with("nvidia") {
            write.push(e.path());
        }
    }
    for g in &a.grants {
        match g.access {
            GrantAccess::Read => read.push(g.path.clone()),
            GrantAccess::Write => write.push(g.path.clone()),
        }
    }
    Paths { read, write }
}

/// The record, and `name`'s file in it, if `name` may start now: active, fenced (an agent or a
/// service; people aren't fenced) and not locked.
pub fn may_start(name: &str) -> Res<(Desired, Account)> {
    let d = Desired::load(&config::etc()).map_err(|e| Fail::noperm(format!("the record doesn't load: {e}")))?;
    let a = d.accounts.get(name).cloned().ok_or_else(|| Fail::noperm(format!("{name} isn't in the record")))?;
    if a.kind == Kind::Human {
        return Err(Fail::noperm(format!("{name} is a person: the door fences agents and services")));
    }
    if a.state != State::Active {
        return Err(Fail::noperm(format!("{name} isn't active")));
    }
    if crate::plan::lock_path(name).exists() {
        return Err(Fail::noperm(format!("{name} is locked")));
    }
    Ok((d, a))
}

/// The environment the door gives every account it starts: its own runtime folder, `/tmp`
/// (private per account, from pam_namespace), the spaces folder, and machine.toml's PATH folders
/// first.
pub fn environment(d: &Desired, name: &str, path: &str) -> Vec<(String, String)> {
    let mut first: Vec<String> = d.machine.door.path.clone();
    for p in path.split(':') {
        if !p.is_empty() && !first.iter().any(|x| x == p) {
            first.push(p.to_string());
        }
    }
    let mut env = vec![
        ("PATH".into(), first.join(":")),
        // ctx's own name for where spaces are (ctx-accounts::accounts::spaces_dir).
        ("CTX_SPACES_DIR".into(), d.machine.spaces_root.display().to_string()),
    ];
    // Linux: made at login by `ctx-fence pam-session`; /tmp is the account's own (pam_namespace).
    // macOS: each account's temporary folder is its own already (set after the switch).
    if cfg!(target_os = "linux") {
        env.push(("XDG_RUNTIME_DIR".into(), runtime_dir(name).display().to_string()));
        env.push(("TMPDIR".into(), "/tmp".into()));
    }
    env
}

/// When an account's processes that hold older access end, at one of its next logins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restart {
    /// At the next one, whatever they do: they hold something taken away.
    NextLogin,
    /// At the first one that finds them idle: they only lack something added.
    WhenIdle,
}

impl Restart {
    fn mark(self, name: &str) -> PathBuf {
        config::run_path("restart").join(match self {
            Restart::NextLogin => name.to_string(),
            Restart::WhenIdle => format!("{name}.idle"),
        })
    }
}

/// Marks that `name`'s running processes hold older access and are to end at a later login
/// ([`restart_if_marked`]). The mark's time is what counts: what started after it stays.
pub fn restart_later(name: &str, when: Restart) -> std::io::Result<()> {
    std::fs::create_dir_all(config::run_path("restart"))?;
    let f = when.mark(name);
    std::fs::write(&f, b"")?;
    // Rewriting an empty file may keep its time: set it.
    std::fs::File::options().write(true).open(&f)?.set_modified(std::time::SystemTime::now())
}

/// At a login: if `name` was marked ([`restart_later`]), end its processes that started before the
/// mark (this login's own started after it). Linux; runs as the account, before it is fenced, so
/// it may signal them.
pub fn restart_if_marked(name: &str, uid: u32) -> Holds {
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut holds = Holds::Current;
    #[cfg(target_os = "linux")]
    for when in [Restart::NextLogin, Restart::WhenIdle] {
        let Ok(mark) = std::fs::metadata(when.mark(name)).and_then(|m| m.modified()) else { continue };
        let Some(boot) = std::fs::read_to_string("/proc/stat")
            .ok()
            .and_then(|s| s.lines().find_map(|l| l.strip_prefix("btime ")).and_then(|v| v.trim().parse::<u64>().ok()))
        else {
            return holds;
        };
        // SAFETY: sysconf.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
        let mark = mark.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        // SAFETY: getpid.
        let me = unsafe { libc::getpid() };
        let old: Vec<Proc> = ctx_accounts::accounts::processes_of(uid)
            .into_iter()
            .filter(|p| *p != me)
            .filter_map(Proc::read)
            .filter(|p| boot + p.started / hz < mark)
            .collect();
        if when == Restart::WhenIdle && !idle(&old) {
            holds = Holds::Older;
            continue;
        }
        for p in &old {
            // SAFETY: kill by pid, the account's own processes just listed.
            unsafe { libc::kill(p.pid, libc::SIGKILL) };
        }
        if !old.is_empty() {
            crate::sys::log(&format!("door: ended {} process(es) of {name} that held its old access", old.len()));
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (name, uid);
    holds
}

/// What the account's running ctx server may reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holds {
    Current,
    /// Less than a new login: it is at work, and was left to it.
    Older,
}

/// The program and arguments that run `command` with `shell`, shown in a piped tab of the
/// account's ctx server if ctx is here (SPEC, "Agents run in ctx tabs"). The server runs it, or,
/// if that lacks what the account was given since, this login does and the server shows it.
pub fn in_a_tab(shell: &str, command: &str, server: Holds) -> Vec<String> {
    let run = [shell.to_string(), "-c".into(), command.to_string()];
    let Some(ctx) = on_path("ctx") else { return [&[shell.to_string()], &run[..]].concat() };
    let how = if server == Holds::Current { "piped" } else { "piped-runner" };
    [&[ctx.clone(), ctx, how.to_string()], &run[..]].concat()
}

/// A process, as /proc shows it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Default)]
struct Proc {
    pid: i32,
    parent: i32,
    /// Clock ticks after boot.
    started: u64,
    command: Vec<String>,
    cgroup: String,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl Proc {
    fn read(pid: i32) -> Option<Proc> {
        let file = |n: &str| std::fs::read_to_string(format!("/proc/{pid}/{n}")).ok();
        let stat = file("stat")?;
        // Fields after the command name, which may hold spaces: the parent is the 4th field, the
        // start time the 22nd.
        let rest: Vec<&str> = stat[stat.rfind(')')? + 2..].split(' ').collect();
        Some(Proc {
            pid,
            parent: rest.get(1)?.parse().ok()?,
            started: rest.get(19)?.parse().ok()?,
            command: file("cmdline")?.split('\0').filter(|a| !a.is_empty()).map(String::from).collect(),
            cgroup: file("cgroup").unwrap_or_default().trim().to_string(),
        })
    }
    fn is_ctx_server(&self) -> bool {
        matches!(&self.command[..], [ctx, server, ..] if ctx.rsplit('/').next() == Some("ctx") && server == "server")
    }
}

/// Whether none of an account's processes is doing anything: its ctx server, shells waiting at
/// their prompts in its tabs, and the login's own service manager.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn idle(all: &[Proc]) -> bool {
    let shell = |p: &Proc| {
        let base = p.command.first().and_then(|c| c.trim_start_matches('-').rsplit('/').next().map(String::from));
        base.is_some_and(|b| ["sh", "bash", "zsh", "dash", "fish"].contains(&b.as_str())) && p.command.len() == 1
    };
    let in_tab = |p: &Proc| all.iter().any(|s| s.pid == p.parent && s.is_ctx_server());
    let busy = |p: &Proc| all.iter().any(|c| c.parent == p.pid);
    let manager = |p: &Proc| p.cgroup.ends_with("/init.scope") || p.cgroup.ends_with("/dbus.service");
    all.iter().all(|p| p.is_ctx_server() || manager(p) || (shell(p) && in_tab(p) && !busy(p)))
}

/// sshd's forced command: the caller is the account already.
pub fn ssh() -> Res<i32> {
    let name = crate::caller::login_name();
    let (d, a) = may_start(&name)?;
    let server = restart_if_marked(&name, a.uid);
    let user = crate::sys::Observe::user(&crate::sys::Machine, &name).ok_or_else(|| Fail::noperm("no such account"))?;
    let shell = if user.shell.is_empty() { "/bin/bash".to_string() } else { user.shell.clone() };
    let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
    // SAFETY: single-threaded; nothing else reads the environment meanwhile.
    unsafe {
        for (k, v) in environment(&d, &name, &path) {
            std::env::set_var(k, v);
        }
    }
    // A key limited to one command (`command="…"` on its line) gets that command, as sshd itself
    // would give it without the door's ForceCommand, with what was asked in SSH_ORIGINAL_COMMAND.
    let keys = std::fs::read_to_string(std::path::Path::new(AUTHORIZED_KEYS).join(&name)).unwrap_or_default();
    let auth = match std::env::var_os("SSH_USER_AUTH") {
        Some(p) => Some(std::fs::read_to_string(&p).map_err(|e| Fail::noperm(format!("SSH_USER_AUTH: {e}")))?),
        None => None,
    };
    let forced = key_command(&keys, auth.as_deref())?;
    confine(&d, &a)?;
    let command = match forced {
        Some(c) => Some(c),
        None => std::env::var("SSH_ORIGINAL_COMMAND").ok(),
    };
    let argv: Vec<String> = match command.as_deref().map(str::trim) {
        None | Some("") => {
            // A login shell: argv[0] starting with '-'.
            let base = shell.rsplit('/').next().unwrap_or("sh");
            vec![shell.clone(), format!("-{base}")]
        }
        Some(c) if c == SFTP || c == "internal-sftp" || c.starts_with(&format!("{SFTP} ")) => {
            vec![SFTP.into(), SFTP.into()]
        }
        // A command (Paperclip's runs among them): on plain pipes as always.
        Some(c) => in_a_tab(&shell, c, server),
    };
    exec(&argv)
}

/// Root's key files for accounts behind the door (dist's sshd drop-in: `AuthorizedKeysFile`).
pub const AUTHORIZED_KEYS: &str = "/etc/ssh/authorized_keys";

/// The `command="…"` of the key this login used, if its line has one. `keys` is the account's
/// authorized key file; `auth` is sshd's `ExposeAuthInfo` file (`publickey <type> <base64>`
/// lines). sshd's ForceCommand (the door) overrides a key's command, so the door applies it.
/// Fails closed: if any line has a command and the key used can't be known, nothing runs.
pub fn key_command(keys: &str, auth: Option<&str>) -> Res<Option<String>> {
    let lines: Vec<KeyLine> = keys.lines().filter_map(parse_key_line).collect();
    if !lines.iter().any(|l| l.command.is_some()) {
        return Ok(None);
    }
    let Some(auth) = auth else {
        return Err(Fail::noperm(
            "a key here is limited to one command, but sshd didn't say which key was used (ExposeAuthInfo)",
        ));
    };
    let used: Vec<(&str, &str)> = auth
        .lines()
        .filter_map(|l| {
            let mut w = l.split_whitespace();
            (w.next() == Some("publickey")).then_some(())?;
            Some((w.next()?, w.next()?))
        })
        .collect();
    let matched: Vec<&KeyLine> =
        lines.iter().filter(|l| used.iter().any(|(t, k)| *t == l.kind && *k == l.key)).collect();
    if matched.is_empty() {
        return Err(Fail::noperm("the key used isn't in the account's key file"));
    }
    let commands: Vec<&Option<String>> = matched.iter().map(|l| &l.command).collect();
    if commands.windows(2).any(|w| w[0] != w[1]) {
        return Err(Fail::noperm("the keys used carry different commands"));
    }
    Ok(commands[0].clone())
}

#[derive(Debug, PartialEq)]
struct KeyLine {
    command: Option<String>,
    kind: String,
    key: String,
}

/// One authorized_keys line (sshd(8) AUTHORIZED_KEYS FILE FORMAT): `[options] type base64 [comment]`.
fn parse_key_line(line: &str) -> Option<KeyLine> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let is_type = |w: &str| w.starts_with("ssh-") || w.starts_with("ecdsa-") || w.starts_with("sk-");
    let (opts, rest) = if is_type(line.split_whitespace().next()?) {
        ("", line)
    } else {
        // Options run to the first space outside double quotes; `\"` is a quote inside one.
        let (mut quoted, mut escaped, mut end) = (false, false, line.len());
        for (i, c) in line.char_indices() {
            match c {
                _ if escaped => escaped = false,
                '\\' if quoted => escaped = true,
                '"' => quoted = !quoted,
                ' ' | '\t' if !quoted => {
                    end = i;
                    break;
                }
                _ => {}
            }
        }
        (&line[..end], line[end..].trim_start())
    };
    let mut w = rest.split_whitespace();
    let (kind, key) = (w.next()?.to_string(), w.next()?.to_string());
    let mut command = None;
    let mut rest = opts;
    while !rest.is_empty() {
        let (opt, tail) = split_option(rest);
        if let Some(v) = opt.strip_prefix("command=\"").and_then(|v| v.strip_suffix('"')) {
            command = Some(v.replace("\\\"", "\""));
        }
        rest = tail;
    }
    Some(KeyLine { command, kind, key })
}

/// The first option of a comma-separated list (commas inside quotes don't count), and the rest.
fn split_option(s: &str) -> (&str, &str) {
    let (mut quoted, mut escaped) = (false, false);
    for (i, c) in s.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => return (&s[..i], &s[i + 1..]),
            _ => {}
        }
    }
    (s, "")
}

/// `program`'s full path on the account's PATH, if it's there.
fn on_path(program: &str) -> Option<String> {
    let path = std::env::var("PATH").ok()?;
    path.split(':').filter(|d| d.starts_with('/')).map(|d| format!("{d}/{program}")).find(|p| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

/// execv(argv[0]) with argv[1..] as its argument vector; returns only on failure.
pub fn exec(argv: &[String]) -> Res<i32> {
    use std::ffi::CString;
    let prog = CString::new(argv[0].clone()).map_err(|_| Fail::failed("bad program"))?;
    let args: Vec<CString> = argv[1..]
        .iter()
        .map(|s| CString::new(s.clone()).map_err(|_| Fail::usage("an argument holds a NUL byte")))
        .collect::<Res<_>>()?;
    let mut ptrs: Vec<*const libc::c_char> = args.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    // SAFETY: NUL-terminated strings and a null-terminated vector that outlive the call.
    unsafe { libc::execv(prog.as_ptr(), ptrs.as_ptr()) };
    Err(Fail::failed(format!("couldn't run {}: {}", argv[0], std::io::Error::last_os_error())))
}

/// macOS offers nothing like Landlock or seccomp to a tool like this one: there the fences are
/// the account itself, its groups and file access lists, and the limits set when it starts
/// (SPEC, "Terminal, accounts, machine").
#[cfg(not(target_os = "linux"))]
pub fn confine(_d: &Desired, _a: &Account) -> Res<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn confine(d: &Desired, a: &Account) -> Res<()> {
    // SAFETY: prctl with constant arguments.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(Fail::failed("couldn't set no_new_privs"));
    }
    seccomp::apply().map_err(|e| Fail::config(format!("seccomp: {e}")))?;
    landlock(d, a)
}

#[cfg(target_os = "linux")]
fn landlock(d: &Desired, a: &Account) -> Res<()> {
    use landlock::{
        ABI, Access, AccessFs, CompatLevel, Compatible, Ruleset, RulesetAttr, RulesetCreatedAttr, Scope,
        path_beneath_rules,
    };
    let abi = ABI::V6;
    let p = paths(d, a);
    let err = |e: landlock::RulesetError| Fail::config(format!("Landlock (ABI 6 or newer needed): {e}"));
    let status = Ruleset::default()
        // No weaker fallback: a kernel without ABI 6 refuses the login.
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(abi))
        .map_err(err)?
        .scope(Scope::from_all(abi))
        .map_err(err)?
        .create()
        .map_err(err)?
        .add_rules(path_beneath_rules(&p.read, AccessFs::from_read(abi)))
        .map_err(err)?
        .add_rules(path_beneath_rules(&p.write, AccessFs::from_all(abi)))
        .map_err(err)?
        .restrict_self()
        .map_err(err)?;
    if status.ruleset != landlock::RulesetStatus::FullyEnforced {
        return Err(Fail::config(format!("Landlock isn't fully enforced here ({:?})", status.ruleset)));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub mod seccomp {
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter, SeccompRule,
        TargetArch,
    };
    use std::collections::BTreeMap;

    /// Syscalls that return EPERM (SPEC "the door" step 5).
    pub fn denied() -> Vec<i64> {
        vec![
            libc::SYS_ptrace,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_unshare,
            libc::SYS_setns,
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_pivot_root,
            libc::SYS_move_mount,
            libc::SYS_open_tree,
            libc::SYS_fsopen,
            libc::SYS_fsmount,
            libc::SYS_fsconfig,
            libc::SYS_bpf,
            libc::SYS_keyctl,
            libc::SYS_add_key,
            libc::SYS_request_key,
            libc::SYS_perf_event_open,
            libc::SYS_userfaultfd,
            libc::SYS_kexec_load,
            libc::SYS_kexec_file_load,
            libc::SYS_init_module,
            libc::SYS_finit_module,
            libc::SYS_delete_module,
            libc::SYS_acct,
            libc::SYS_swapon,
            libc::SYS_swapoff,
        ]
    }

    /// Every namespace flag `clone` takes.
    pub const NAMESPACES: [u64; 8] = [
        libc::CLONE_NEWNS as u64,
        libc::CLONE_NEWCGROUP as u64,
        libc::CLONE_NEWUTS as u64,
        libc::CLONE_NEWIPC as u64,
        libc::CLONE_NEWUSER as u64,
        libc::CLONE_NEWPID as u64,
        libc::CLONE_NEWNET as u64,
        0x80, // CLONE_NEWTIME
    ];

    fn arch() -> Result<TargetArch, String> {
        TargetArch::try_from(std::env::consts::ARCH).map_err(|e| format!("{e:?}"))
    }

    /// The filters, in the order they're installed. Each one kills the process on another
    /// architecture's system calls (i386 or arm32 compatibility).
    pub fn programs() -> Result<Vec<BpfProgram>, String> {
        let e = |e: seccompiler::BackendError| e.to_string();
        let mut rules: BTreeMap<i64, Vec<SeccompRule>> = denied().into_iter().map(|n| (n, Vec::new())).collect();
        // clone with any namespace flag: one rule per flag (rules are alternatives).
        let clone_rules = NAMESPACES
            .iter()
            .map(|f| {
                SeccompRule::new(vec![
                    SeccompCondition::new(0, SeccompCmpArgLen::Qword, SeccompCmpOp::MaskedEq(*f), *f).map_err(e)?,
                ])
                .map_err(e)
            })
            .collect::<Result<Vec<_>, String>>()?;
        rules.insert(libc::SYS_clone, clone_rules);
        let deny = SeccompFilter::new(rules, SeccompAction::Allow, SeccompAction::Errno(libc::EPERM as u32), arch()?)
            .map_err(e)?;
        // clone3 passes its flags in memory the filter can't read: ENOSYS makes libc use clone.
        let clone3 = SeccompFilter::new(
            [(libc::SYS_clone3, Vec::new())].into(),
            SeccompAction::Allow,
            SeccompAction::Errno(libc::ENOSYS as u32),
            arch()?,
        )
        .map_err(e)?;
        let mut out: Vec<BpfProgram> = vec![deny.try_into().map_err(e)?, clone3.try_into().map_err(e)?];
        if cfg!(target_arch = "x86_64") {
            out.push(no_x32());
        }
        Ok(out)
    }

    /// x32 system calls share x86_64's architecture number but set bit 30 of the call number:
    /// kill the process on any.
    fn no_x32() -> BpfProgram {
        use seccompiler::sock_filter;
        const LD_W_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
        const JSET_K: u16 = 0x45; // BPF_JMP | BPF_JSET | BPF_K
        const RET_K: u16 = 0x06; // BPF_RET | BPF_K
        vec![
            sock_filter { code: LD_W_ABS, jt: 0, jf: 0, k: 0 }, // seccomp_data.nr
            sock_filter { code: JSET_K, jt: 0, jf: 1, k: 0x4000_0000 },
            sock_filter { code: RET_K, jt: 0, jf: 0, k: 0x8000_0000 }, // SECCOMP_RET_KILL_PROCESS
            sock_filter { code: RET_K, jt: 0, jf: 0, k: 0x7fff_0000 }, // SECCOMP_RET_ALLOW
        ]
    }

    pub fn apply() -> Result<(), String> {
        for p in programs()? {
            seccompiler::apply_filter(&p).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAPERCLIP: &str = "restrict,pty,from=\"127.0.0.1\" ssh-ed25519 AAAApaper paperclip\n";
    const MERGER: &str = "restrict,from=\"127.0.0.1\",command=\"/usr/bin/ctxos-merger upload-pack \\\"x,y\\\"\" ssh-ed25519 AAAAmerge merger\n";

    #[test]
    fn no_command_lines_means_nothing_forced_even_without_auth_info() {
        assert_eq!(key_command(PAPERCLIP, None).unwrap(), None);
        assert_eq!(key_command("", None).unwrap(), None);
    }

    #[test]
    fn the_used_keys_command_is_applied() {
        let keys = format!("{PAPERCLIP}{MERGER}");
        let got = key_command(&keys, Some("publickey ssh-ed25519 AAAAmerge\n")).unwrap();
        assert_eq!(got.as_deref(), Some("/usr/bin/ctxos-merger upload-pack \"x,y\""));
        assert_eq!(key_command(&keys, Some("publickey ssh-ed25519 AAAApaper\n")).unwrap(), None);
    }

    #[test]
    fn unknown_key_or_missing_auth_info_fails_closed() {
        let keys = format!("{PAPERCLIP}{MERGER}");
        assert!(key_command(&keys, None).is_err());
        assert!(key_command(&keys, Some("publickey ssh-ed25519 AAAAother\n")).is_err());
        assert!(key_command(&keys, Some("password\n")).is_err());
    }

    #[test]
    fn idle_is_only_shells_at_their_prompts() {
        let p = |pid, parent, command: &[&str], cgroup: &str| Proc {
            pid,
            parent,
            started: 0,
            command: command.iter().map(|c| c.to_string()).collect(),
            cgroup: cgroup.into(),
        };
        let server = p(10, 1, &["/usr/bin/ctx", "server"], "");
        let shell = p(11, 10, &["-bash"], "");
        let manager = p(5, 1, &["/usr/lib/systemd/systemd", "--user"], "0::/user.slice/user@20001.service/init.scope");
        assert!(idle(&[]) && idle(&[server.clone(), shell.clone(), manager.clone()]));
        // A shell running something, a script, a program in a tab, a service of its own, a login's shell.
        for other in [
            p(12, 11, &["sleep", "9"], ""),
            p(12, 10, &["bash", "work.sh"], ""),
            p(12, 10, &["agy"], ""),
            p(12, 5, &["python3", "x.py"], "0::/user.slice/user@20001.service/app.slice/x.service"),
            p(12, 1, &["-bash"], ""),
        ] {
            assert!(!idle(&[server.clone(), shell.clone(), manager.clone(), other.clone()]), "{other:?}");
        }
    }

    #[test]
    fn plain_lines_and_comments_parse() {
        let l = parse_key_line("ssh-ed25519 AAAA c").unwrap();
        assert_eq!((l.kind.as_str(), l.key.as_str(), l.command), ("ssh-ed25519", "AAAA", None));
        assert!(parse_key_line("# x").is_none());
        let l = parse_key_line("command=\"a b\",restrict ecdsa-sha2-nistp256 BBBB").unwrap();
        assert_eq!(l.command.as_deref(), Some("a b"));
        assert_eq!(l.kind, "ecdsa-sha2-nistp256");
    }
}
