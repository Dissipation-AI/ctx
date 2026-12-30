//! fence, the program that keeps agents' accounts, where a machine has it (its own repository,
//! ctx-fence). ctx works without it and isn't linked with it: the operating system says who is an
//! agent (the group `ctx-agents`), and anything else is asked of the `fence` program. See SPEC,
//! "ctx and fence".

use ctx_protocol::peer;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// fence's record of the machine's accounts.
const RECORD: &str =
    if cfg!(target_os = "macos") { "/Library/Application Support/ctx-fence" } else { "/etc/ctx-fence" };

/// The group every agent's account is in.
const AGENTS: &str = "ctx-agents";

/// Whether this machine's accounts are kept by fence (its record names the machine's owner).
pub fn present() -> bool {
    Path::new(RECORD).join("machine.toml").is_file()
}

/// The installed program. By its full path: another program may have the name on somebody's PATH.
pub fn program() -> Option<PathBuf> {
    ["/usr/bin/fence", "/usr/local/bin/fence"].map(PathBuf::from).into_iter().find(|p| p.is_file())
}

/// What `fence show machine as json` says.
#[derive(Debug, Clone, Deserialize)]
pub struct Machine {
    pub owner: String,
    pub spaces_root: PathBuf,
    pub services: Vec<String>,
}

/// The machine, as fence's record has it now.
pub fn machine() -> Option<Machine> {
    if !present() {
        return None;
    }
    let mut c = Command::new(program()?);
    let o = c.args(["show", "machine", "as", "json"]).stdin(Stdio::null()).stderr(Stdio::inherit()).output().ok()?;
    serde_json::from_slice(&o.stdout).ok()
}

/// [`machine`] as it was when this program first asked.
fn at_start() -> Option<&'static Machine> {
    static IT: OnceLock<Option<Machine>> = OnceLock::new();
    IT.get_or_init(machine).as_ref()
}

/// Where the machine's spaces are, if it has any.
pub fn spaces_root() -> Option<&'static Path> {
    at_start().map(|m| m.spaces_root.as_path())
}

/// This process's account, by its uid and not by what `$USER` says.
fn own_name() -> String {
    peer::account_of(peer::own_uid()).map(|a| a.name).unwrap_or_default()
}

/// Whether this server's account is an agent's or a service's, not a person's: its tabs are
/// agents' tabs whoever opened them. Read once.
pub fn not_a_person() -> bool {
    static IT: OnceLock<bool> = OnceLock::new();
    *IT.get_or_init(|| {
        let me = own_name();
        peer::in_group(&me, AGENTS) || at_start().is_some_and(|m| m.services.contains(&me))
    })
}

/// Whether an account of this machine is a person's, not an agent's or a service's.
pub fn is_person(name: &str) -> bool {
    if peer::account_named(name).is_none() || peer::in_group(name, AGENTS) {
        return false;
    }
    // The owner is who usually asks; for anybody else, the record as it is now.
    at_start().is_some_and(|m| m.owner == name) || machine().is_none_or(|m| !m.services.iter().any(|s| s == name))
}

/// Whether an account's file in fence's record says it's a person's. Asked only when the program,
/// which knows, isn't there; anything unexpected in the file means no.
#[cfg(any(target_os = "linux", test))]
fn a_persons(file: &str) -> bool {
    file.lines().take_while(|l| !l.starts_with('[')).any(|l| l.split_whitespace().eq(["kind", "=", "\"human\""]))
}

/// What a server starting on Linux does about its account's fences.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, PartialEq)]
enum Start {
    /// Go on: it's inside them, or the account has none.
    Go,
    /// Start again through this program, which puts it inside them.
    Through(PathBuf),
}

/// What is known when a server starts.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone)]
struct Seen {
    /// The account is in the group `ctx-agents`.
    agent: bool,
    /// It has a file in fence's record that doesn't say it's a person's: a service, maybe.
    maybe_fenced: bool,
    /// The machine has a record.
    record: bool,
    /// This very process came through `fence confine`.
    came_through: bool,
    /// The kernel holds it to no_new_privs and a seccomp filter.
    held: bool,
    program: Option<PathBuf>,
}

/// No agent's program runs outside the fences: when in doubt, no server.
#[cfg(any(target_os = "linux", test))]
fn start(s: Seen) -> Result<Start, String> {
    if s.came_through {
        // `fence confine` lets people through as they are. An agent it let through unfenced is wrong.
        return if s.agent && !s.held { Err("fence started it without the fences".into()) } else { Ok(Start::Go) };
    }
    if !s.agent && !s.record {
        return Ok(Start::Go);
    }
    match s.program {
        Some(p) => Ok(Start::Through(p)),
        None if s.agent || s.maybe_fenced => {
            Err("the program fence, which does that, isn't installed; without it nothing starts as this account".into())
        }
        None => Ok(Start::Go),
    }
}

/// On Linux, a server whose account has fences starts itself again through `fence confine`, which
/// puts this process inside them (no_new_privs, seccomp, Landlock) before it runs anything.
/// Started by fence's helper or its door it is fenced already, and this adds the same rules again;
/// started any other way (`su` to the account, say) it would otherwise run the account's programs
/// unfenced. A locked or removed agent gets no server. Returns when the server may go on.
#[cfg(target_os = "linux")]
pub fn confine_server() -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    /// `fence confine` sets it to the process id of what it starts, which exec keeps. A child that
    /// inherits it has another id.
    const CAME_THROUGH: &str = "FENCE_CONFINED";
    let me = own_name();
    let id = std::env::var(CAME_THROUGH).ok();
    // Not for the tabs' shells, nor for this server when it restarts itself: that asks again.
    // SAFETY: single-threaded at this point, before anything reads the environment.
    unsafe { std::env::remove_var(CAME_THROUGH) };
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let says = |key: &str, value: &str| status.lines().any(|l| l.split_whitespace().eq([key, value]));
    let seen = Seen {
        agent: peer::in_group(&me, AGENTS),
        maybe_fenced: match std::fs::read_to_string(Path::new(RECORD).join("agents.d").join(format!("{me}.toml"))) {
            Ok(file) => !a_persons(&file),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        },
        record: present(),
        came_through: id.as_deref() == Some(std::process::id().to_string().as_str()),
        held: says("NoNewPrivs:", "1") && says("Seccomp:", "2"),
        program: program(),
    };
    match start(seen)? {
        Start::Go => Ok(()),
        Start::Through(fence) => {
            let ctx = std::env::current_exe().map_err(|e| e.to_string())?;
            let e = Command::new(&fence).arg("confine").arg(ctx).arg("server").exec();
            Err(format!("couldn't run {}: {e}", fence.display()))
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn confine_server() -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_agent_server_goes_on_outside_the_fences() {
        let fence = || Some(PathBuf::from("/usr/bin/fence"));
        let through = || Ok(Start::Through("/usr/bin/fence".into()));
        let person = Seen {
            agent: false,
            maybe_fenced: false,
            record: true,
            came_through: false,
            held: false,
            program: fence(),
        };
        let agent = Seen { agent: true, maybe_fenced: true, ..person.clone() };
        // Whatever the kernel says already: a tool of the agent's own may have set as much.
        assert_eq!(start(agent.clone()), through());
        assert_eq!(start(Seen { held: true, ..agent.clone() }), through());
        assert_eq!(start(Seen { record: false, ..agent.clone() }), through());
        assert_eq!(start(Seen { came_through: true, held: true, ..agent.clone() }), Ok(Start::Go));
        // It says it came through and the kernel doesn't hold it.
        assert!(start(Seen { came_through: true, ..agent.clone() }).is_err());
        // No program to do it: no server, for a service too.
        assert!(start(Seen { program: None, ..agent.clone() }).is_err());
        assert!(start(Seen { program: None, record: false, ..agent }).is_err());
        assert!(start(Seen { program: None, maybe_fenced: true, ..person.clone() }).is_err());
        // fence says who is a person; a machine without fence has nobody to ask.
        assert_eq!(start(person.clone()), through());
        assert_eq!(start(Seen { came_through: true, ..person.clone() }), Ok(Start::Go));
        assert_eq!(start(Seen { program: None, ..person.clone() }), Ok(Start::Go));
        assert_eq!(start(Seen { record: false, ..person }), Ok(Start::Go));
        assert!(a_persons("name = \"you\"\nkind = \"human\"\nuid = 501\n"));
        assert!(!a_persons("name = \"db\"\nkind = \"service\"\ngroups = [\"hire\"]\n"));
        assert!(!a_persons(""));
    }
}
