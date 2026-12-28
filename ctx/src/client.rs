//! Talking to the server: connect (starting it through launchd if needed), say hello, send one
//! request, read the answer.

use ctx_protocol::config::Paths;
use ctx_protocol::*;
use std::io::{self, IsTerminal};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub const LABEL: &str = "com.ctx.server";

pub fn paths() -> Paths {
    Paths::resolve(ctx_server::sys::user_temp_dir(), ctx_server::sys::uid(), &ctx_server::sys::home())
}

pub struct Connection {
    pub stream: UnixStream,
}

/// Why connecting failed, in words for the person.
pub struct NoServer(pub String);

fn hello(kind: ClientKind) -> Hello {
    Hello {
        protocol: PROTOCOL_VERSION,
        client_version: VERSION.into(),
        kind,
        folder: std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_else(|_| ctx_server::sys::home()),
        in_tab: std::env::var("CTX_TAB").ok().and_then(|t| t.parse().ok()),
        declared_name: std::env::var("CTX_AGENT_NAME").ok().filter(|s| !s.trim().is_empty()),
        interactive: io::stdin().is_terminal() && io::stdout().is_terminal(),
    }
}

impl Connection {
    /// Connect, starting the server if it isn't running, and handle a version mismatch.
    pub fn open(kind: ClientKind) -> Result<Connection, NoServer> {
        let paths = paths();
        let socket = paths.client_socket();
        let mut restarted = false;
        loop {
            let stream = match UnixStream::connect(&socket) {
                Ok(s) => s,
                // A sandbox (an agent's, say) that blocks the socket: the server may well be running.
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                    return Err(NoServer(format!(
                        "Can't reach the ctx server: connecting to {} was denied. If this runs in a sandbox, run it outside.",
                        socket.display()
                    )));
                }
                // An agent account's tab: the server is yours, and only you can start it.
                Err(e) if std::env::var_os("CTX_SOCKET").is_some() => {
                    return Err(NoServer(format!("Can't reach the ctx server at {}: {e}", socket.display())));
                }
                // A server holds the lock: it runs but didn't take us yet (its queue was full, or
                // it is just starting). Wait for it rather than start a second one.
                Err(_) if ctx_server::sys::lock_held(&paths.server_lock()) => {
                    wait_for_socket(&socket, Duration::from_secs(10)).map_err(|_| {
                        NoServer(format!(
                            "The ctx server is running but didn't answer at {}. {}",
                            socket.display(),
                            log_hint(&paths)
                        ))
                    })?
                }
                Err(_) => {
                    start_server(&paths)?;
                    wait_for_socket(&socket, Duration::from_secs(5)).map_err(|_| {
                        NoServer(format!(
                            "The ctx server didn't start (no socket at {}). {}",
                            socket.display(),
                            log_hint(&paths)
                        ))
                    })?
                }
            };
            let mut stream = stream;
            write_message(&mut stream, &hello(kind))
                .map_err(|e| NoServer(format!("Couldn't talk to the ctx server: {e}")))?;
            let welcome: Option<Welcome> =
                read_message(&mut stream).map_err(|e| NoServer(format!("The ctx server didn't answer: {e}")))?;
            match welcome {
                Some(Welcome::Accepted { .. }) => return Ok(Connection { stream }),
                Some(Welcome::VersionMismatch { busy_tabs, server_protocol, .. }) => {
                    // Nothing is running and this ctx is the newer one: restart the server to pick
                    // up this version. (An older ctx restarting a newer server gets the same server.)
                    if busy_tabs.is_empty() && !restarted && server_protocol < PROTOCOL_VERSION {
                        use std::io::Write;
                        let mut frame = (ctx_server::server::RESTART_MAGIC.len() as u32).to_le_bytes().to_vec();
                        frame.extend_from_slice(ctx_server::server::RESTART_MAGIC);
                        let _ = stream.write_all(&frame);
                        drop(stream);
                        restarted = true;
                        wait_for_restart(&socket);
                        continue;
                    }
                    return Err(NoServer(mismatch_message(server_protocol, &busy_tabs)));
                }
                None => return Err(NoServer("The ctx server closed the connection.".into())),
            }
        }
    }

    /// Connect only if a server is already running (never starts one).
    pub fn open_quiet() -> Result<Connection, NoServer> {
        let mut stream = UnixStream::connect(paths().client_socket()).map_err(|e| NoServer(e.to_string()))?;
        write_message(&mut stream, &hello(ClientKind::Cli)).map_err(|e| NoServer(e.to_string()))?;
        match read_message::<Welcome>(&mut stream) {
            Ok(Some(Welcome::Accepted { .. })) => Ok(Connection { stream }),
            _ => Err(NoServer("no server".into())),
        }
    }

    pub fn send(&mut self, env: &Envelope) -> io::Result<()> {
        write_message(&mut self.stream, env)
    }

    pub fn receive(&mut self) -> io::Result<Response> {
        read_message(&mut self.stream)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "The ctx server closed the connection."))
    }

    pub fn request(&mut self, env: &Envelope) -> io::Result<Response> {
        self.send(env)?;
        self.receive()
    }
}

fn log_hint(paths: &Paths) -> String {
    format!("Its log is {}.", paths.server_log().display())
}

fn wait_for_socket(socket: &std::path::Path, limit: Duration) -> io::Result<UnixStream> {
    let start = Instant::now();
    loop {
        if let Ok(s) = UnixStream::connect(socket) {
            return Ok(s);
        }
        if start.elapsed() > limit {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "no server"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// After asking for a restart: wait for the old server to go and the new one to listen.
fn wait_for_restart(socket: &std::path::Path) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
        if let Ok(mut s) = UnixStream::connect(socket)
            && write_message(&mut s, &hello(ClientKind::Cli)).is_ok()
            && let Ok(Some(Welcome::Accepted { .. })) = read_message::<Welcome>(&mut s)
        {
            return;
        }
    }
}

/// The plist that runs `ctx server` as a LaunchAgent.
pub fn plist(exe: &std::path::Path, log: &std::path::Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>server</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardErrorPath</key>
    <string>{}</string>
    <key>StandardOutPath</key>
    <string>{}</string>
</dict>
</plist>
"#,
        xml(&exe.display().to_string()),
        xml(&log.display().to_string()),
        xml(&log.display().to_string())
    )
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub fn plist_path() -> PathBuf {
    PathBuf::from(ctx_server::sys::home()).join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

/// The app that runs the server, when there is one: the app this program is bundled in
/// (`CTX.app/Contents/Resources/bin/ctx`), else the one that last registered the server (CTX.app
/// writes its path as the first line of `<data>/server-registration`). Its main program.
fn app_program(exe: &std::path::Path, paths: &Paths) -> Option<PathBuf> {
    let own = exe.ancestors().find(|a| a.extension().is_some_and(|e| e == "app")).map(PathBuf::from);
    let registered = || {
        let s = std::fs::read_to_string(paths.data.join("server-registration")).ok()?;
        Some(PathBuf::from(s.lines().next()?))
    };
    let app = own.or_else(registered)?;
    let info = app.join("Contents/Info.plist");
    let name = std::process::Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleExecutable", "raw", "-o", "-"])
        .arg(&info)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let program = app.join("Contents/MacOS").join(String::from_utf8_lossy(&name.stdout).trim());
    program.exists().then_some(program)
}

/// Have the app register and start the server (`CTX --start-server`), so launchd keeps one
/// registration for it whoever starts it: two with the same label make macOS refuse one at login.
fn start_through_app(program: &std::path::Path) -> Result<(), NoServer> {
    let out = std::process::Command::new(program)
        .arg("--start-server")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| NoServer(format!("Couldn't run {}: {e}", program.display())))?;
    if out.status.success() { Ok(()) } else { Err(NoServer(String::from_utf8_lossy(&out.stderr).trim().to_string())) }
}

/// Start the server for this account.
fn start_server(paths: &Paths) -> Result<(), NoServer> {
    if Paths::is_custom() {
        return Err(NoServer(format!(
            "No ctx server is running for CTX_HOME={}. Start one there with: ctx server",
            std::env::var("CTX_HOME").unwrap_or_default()
        )));
    }
    let exe = std::env::current_exe().map_err(|e| NoServer(format!("Couldn't find the ctx program: {e}")))?;
    let exe = exe.canonicalize().unwrap_or(exe);
    if cfg!(target_os = "macos") { start_launchd(&exe, paths) } else { start_detached(&exe, paths) }
}

/// Linux: no launchd and, for agents, no systemd user manager (CTXOS turns it off for them), so
/// the server is a detached child in its own session, outliving this command (logind's default
/// KillUserProcesses=no) and staying in the account's slice and confinement.
fn start_detached(exe: &std::path::Path, paths: &Paths) -> Result<(), NoServer> {
    use std::os::unix::process::CommandExt;
    let _ = std::fs::create_dir_all(&paths.data);
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.server_log())
        .map_err(|e| NoServer(format!("Couldn't open {}: {e}", paths.server_log().display())))?;
    let err = log.try_clone().map_err(|e| NoServer(e.to_string()))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("server").stdin(std::process::Stdio::null()).stdout(log).stderr(err);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
    }
    let mut child = cmd.spawn().map_err(|e| NoServer(format!("Couldn't start the ctx server: {e}")))?;
    // Reaped by a thread so it never lingers as a zombie of this (short-lived) client.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// macOS: start the server as a LaunchAgent (never as our own child: it would inherit this
/// terminal's macOS permissions).
fn start_launchd(exe: &std::path::Path, paths: &Paths) -> Result<(), NoServer> {
    if let Some(app) = app_program(exe, paths) {
        return start_through_app(&app);
    }
    let _ = std::fs::create_dir_all(&paths.data);
    let plist_file = plist_path();
    let wanted = plist(exe, &paths.server_log());
    let uid = ctx_server::sys::uid();
    let domain = format!("gui/{uid}");
    // Registered already (CTX.app registers its own copy with SMAppService): just start it,
    // rather than replacing that registration with ours.
    let loaded = std::process::Command::new("/bin/launchctl")
        .args(["print", &format!("{domain}/{LABEL}")])
        .output()
        .is_ok_and(|o| o.status.success());
    if loaded && !plist_file.exists() {
        let k = std::process::Command::new("/bin/launchctl").args(["kickstart", &format!("{domain}/{LABEL}")]).output();
        if k.is_ok_and(|o| o.status.success()) {
            return Ok(());
        }
    }
    let current = std::fs::read_to_string(&plist_file).unwrap_or_default();
    if current != wanted {
        if let Some(d) = plist_file.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        // Replace an older definition (another ctx binary path).
        let _ = std::process::Command::new("/bin/launchctl").args(["bootout", &format!("{domain}/{LABEL}")]).output();
        std::fs::write(&plist_file, wanted)
            .map_err(|e| NoServer(format!("Couldn't write {}: {e}", plist_file.display())))?;
    }
    let out = std::process::Command::new("/bin/launchctl")
        .args(["bootstrap", &domain, &plist_file.display().to_string()])
        .output();
    match out {
        Ok(o) if o.status.success() => Ok(()),
        _ => {
            // Already loaded (for example registered by CTX.app): ask launchd to start it.
            let k =
                std::process::Command::new("/bin/launchctl").args(["kickstart", &format!("{domain}/{LABEL}")]).output();
            match k {
                Ok(o) if o.status.success() => Ok(()),
                Ok(o) => Err(NoServer(format!(
                    "launchd couldn't start the ctx server: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                ))),
                Err(e) => Err(NoServer(format!("Couldn't run launchctl: {e}"))),
            }
        }
    }
}

/// The running server speaks another protocol and has busy tabs, so it didn't restart by itself.
/// Written here rather than taken from the server, whose advice may predate what works.
fn mismatch_message(server_protocol: u32, busy: &[u64]) -> String {
    if server_protocol > PROTOCOL_VERSION {
        return older_than_server(server_protocol);
    }
    format!(
        "The running ctx server speaks protocol {server_protocol}, and this ctx speaks {PROTOCOL_VERSION}. {}",
        ctx_server::server::restart_advice(busy)
    )
}

/// This ctx is older than the running server: restarting the server would bring back the same
/// newer one (and stop busy tabs), so the advice is to use a newer ctx.
fn older_than_server(server_protocol: u32) -> String {
    let me = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "this ctx".into());
    format!(
        "This ctx ({me}) is older than the running ctx server (protocol {PROTOCOL_VERSION}, the server {server_protocol}). Restarting the server won't help. This puts every piece of ctx on one version: sudo ctx update"
    )
}

/// `ctx restart server` when the running server is another version, so it can't take the request:
/// None when it's this version (or none runs). Restarts it with the request every version since
/// this one knows, else through launchd. Asks first (an error) when tabs are busy.
pub fn restart_mismatched(without_asking: bool) -> Option<Result<String, String>> {
    let socket = paths().client_socket();
    let mut stream = UnixStream::connect(&socket).ok()?;
    write_message(&mut stream, &hello(ClientKind::Cli)).ok()?;
    let Ok(Some(Welcome::VersionMismatch { server_protocol, busy_tabs, .. })) = read_message::<Welcome>(&mut stream)
    else {
        return None;
    };
    if server_protocol > PROTOCOL_VERSION {
        return Some(Err(older_than_server(server_protocol)));
    }
    if !busy_tabs.is_empty() && !without_asking {
        return Some(Err(mismatch_message(server_protocol, &busy_tabs)));
    }
    use std::io::Write;
    let magic = ctx_server::server::RESTART_ANYWAY_MAGIC;
    let mut frame = (magic.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(magic);
    let _ = stream.write_all(&frame);
    drop(stream);
    let restarted = || {
        UnixStream::connect(&socket).is_ok_and(|mut s| {
            write_message(&mut s, &hello(ClientKind::Cli)).is_ok()
                && matches!(read_message::<Welcome>(&mut s), Ok(Some(Welcome::Accepted { .. })))
        })
    };
    wait_for_restart(&socket);
    if restarted() {
        return Some(Ok(format!("Restarted the server (protocol {server_protocol} → {PROTOCOL_VERSION}).")));
    }
    // A server from before RESTART_ANYWAY_MAGIC: launchd stops and starts it. Its tabs end
    // (CTX.app offers to reopen them).
    if cfg!(target_os = "macos") && !Paths::is_custom() {
        let job = format!("gui/{}/{LABEL}", ctx_server::sys::uid());
        let k = std::process::Command::new("/bin/launchctl").args(["kickstart", "-k", &job]).output();
        if let Ok(o) = &k
            && !o.status.success()
        {
            return Some(Err(format!(
                "launchd couldn't restart the ctx server: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            )));
        }
        wait_for_restart(&socket);
        if restarted() {
            return Some(Ok(format!(
                "Restarted the server (protocol {server_protocol} → {PROTOCOL_VERSION}). It was too old to keep its tabs open; CTX.app offers to reopen them."
            )));
        }
    }
    Some(Err(format!("The ctx server didn't restart. {}", log_hint(&paths()))))
}

/// What the running server is, asked in a way every version answers.
pub struct Running {
    pub version: String,
    pub protocol: u32,
    /// Tabs with something running in them.
    pub busy: Vec<u64>,
}

/// Say hello as protocol 0, which no server speaks: each answers with its own version and leaves
/// the connection open for a restart request.
fn hello_as_a_stranger() -> Option<(UnixStream, Running)> {
    let mut stream = UnixStream::connect(paths().client_socket()).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    write_message(&mut stream, &Hello { protocol: 0, ..hello(ClientKind::Cli) }).ok()?;
    match read_message::<Welcome>(&mut stream) {
        Ok(Some(Welcome::VersionMismatch { server_version, server_protocol, busy_tabs, .. })) => {
            Some((stream, Running { version: server_version, protocol: server_protocol, busy: busy_tabs }))
        }
        _ => None,
    }
}

/// The running server, whatever its version; None when none runs.
pub fn running() -> Option<Running> {
    hello_as_a_stranger().map(|(_, r)| r)
}

/// Have the running server start again from its program file, whatever version is there now, and
/// wait until one speaking `protocol` answers. It stops what runs in the tabs; they come back.
pub fn restart_into(protocol: u32) -> Result<(), String> {
    use std::io::Write;
    let Some((mut stream, _)) = hello_as_a_stranger() else { return Err("no ctx server is running".into()) };
    let magic = ctx_server::server::RESTART_ANYWAY_MAGIC;
    let mut frame = (magic.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(magic);
    stream.write_all(&frame).map_err(|e| e.to_string())?;
    drop(stream);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(100));
        if running().is_some_and(|r| r.protocol == protocol) {
            return Ok(());
        }
    }
    Err(format!("the ctx server didn't come back as protocol {protocol}. {}", log_hint(&paths())))
}

/// After `ctx restart server`: wait until the new server answers.
pub fn wait_for_new_server() {
    let socket = paths().client_socket();
    std::thread::sleep(Duration::from_millis(100));
    wait_for_restart(&socket);
}

#[cfg(test)]
mod mismatch_tests {
    use super::*;

    #[test]
    fn an_older_ctx_says_to_update_not_to_restart() {
        let m = mismatch_message(PROTOCOL_VERSION + 1, &[3]);
        assert!(m.contains("older than the running ctx server") && m.contains("won't help"), "{m}");
        assert!(!m.contains("ctx restart server"), "{m}");
        // A newer ctx still offers the restart.
        let m = mismatch_message(PROTOCOL_VERSION - 1, &[3]);
        assert!(!m.contains("older than"), "{m}");
    }
}
