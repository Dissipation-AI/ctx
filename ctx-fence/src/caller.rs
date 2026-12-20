//! Who is asking. Root (through sudo, or a machine's own root tools) is you, and so is the
//! machine's owner through the helper; any other call through the helper is the account the
//! kernel says connected (the helper passes its uid on); anything else
//! runs with the caller's own rights only.

use crate::config::{self, Account, Desired};
use crate::sys::{self, Fail, Observe, Res};

/// The login name of the real user id.
pub fn login_name() -> String {
    // SAFETY: getuid.
    let uid = unsafe { libc::getuid() };
    sys::Machine.user_by_uid(uid).map(|u| u.name).unwrap_or_else(|| uid.to_string())
}

#[derive(Debug, Clone)]
pub enum Authority {
    /// Root (you through sudo): everything.
    You(String),
    /// An account through the helper: a PM if its file `manages` something.
    Account(Box<Account>),
}

impl Authority {
    pub fn name(&self) -> String {
        match self {
            Authority::You(n) => n.clone(),
            Authority::Account(a) => a.name.clone(),
        }
    }

    /// May this caller act on the account `target` (lock, fire, grant)? You: anyone. A PM:
    /// accounts in its namespaces, never itself.
    pub fn may_manage(&self, target: &str) -> Res<()> {
        match self {
            Authority::You(_) => Ok(()),
            Authority::Account(a) if a.name == target => {
                Err(Fail::noperm(format!("{} can't do this to itself", a.name)))
            }
            Authority::Account(a) if a.manages_name(target) && !a.manages.iter().any(|ns| ns == target) => {
                // Only agents: a person or service that happens to share the prefix isn't the PM's.
                let d = crate::config::Desired::load(&crate::config::etc()).map_err(Fail::config)?;
                match d.accounts.get(target) {
                    Some(t) if t.kind == crate::config::Kind::Agent => Ok(()),
                    Some(t) if t.kind == crate::config::Kind::Service && a.is_executive() => Ok(()),
                    Some(_) => Err(Fail::noperm(format!("{target} isn't an agent; only you manage it"))),
                    None => Err(Fail::usage(format!("there's no {target}"))),
                }
            }
            Authority::Account(a) if a.manages.is_empty() => {
                Err(Fail::noperm(format!("{} manages no namespace", a.name)))
            }
            Authority::Account(a) => {
                Err(Fail::noperm(format!("{target} isn't in {}'s namespaces ({})", a.name, a.manages.join(", "))))
            }
        }
    }
}

/// The caller of a privileged verb. Refuses anyone who isn't root.
pub fn authority() -> Res<Authority> {
    if !sys::is_root() {
        return Err(Fail::noperm(
            "run it with sudo (or, as a PM or agent, plainly: it goes through ctx-fence's helper)",
        ));
    }
    let Ok(uid) = std::env::var(crate::helper::CALLER_ENV) else {
        let who = std::env::var("SUDO_USER").ok().filter(|u| config::valid_name(u)).unwrap_or_else(|| "root".into());
        return Ok(Authority::You(who));
    };
    let uid: u32 = uid.trim().parse().map_err(|_| Fail::noperm("the caller's uid isn't a number"))?;
    let user = sys::Machine.user_by_uid(uid).ok_or_else(|| Fail::noperm(format!("uid {uid} has no account")))?;
    // The machine's owner (machine.toml) may do through the helper what it may with sudo.
    let machine = std::fs::read_to_string(config::etc().join("machine.toml"))
        .map_err(|e| Fail::config(format!("machine.toml: {e}")))
        .and_then(|t| config::parse_machine(&t).map_err(Fail::config))?;
    if machine.owner == user.name {
        return Ok(Authority::You(user.name));
    }
    let (_, a) = Desired::load_one(&config::etc(), &user.name)
        .map_err(|e| Fail::noperm(format!("{} isn't in the record: {e}", user.name)))?;
    if a.uid != uid {
        return Err(Fail::noperm(format!("{}'s file says uid {}, but the caller is uid {uid}", a.name, a.uid)));
    }
    if a.state != config::State::Active || crate::plan::lock_path(&a.name).exists() {
        return Err(Fail::noperm(format!("{} is locked or fired", a.name)));
    }
    Ok(Authority::Account(Box::new(a)))
}
