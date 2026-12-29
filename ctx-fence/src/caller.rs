//! Who is asking. Root (through sudo, or a machine's own root tools) is you, and so is the
//! machine's owner through the helper; any other call through the helper is the account the
//! kernel says connected (the helper passes its uid on); anything else
//! runs with the caller's own rights only.

use crate::config::{self, Account, Desired, Kind};
use crate::sys::{self, Fail, Observe, Res};
use std::collections::BTreeSet;

/// The login name of the real user id.
pub fn login_name() -> String {
    // SAFETY: getuid.
    let uid = unsafe { libc::getuid() };
    sys::Machine.user_by_uid(uid).map(|u| u.name).unwrap_or_else(|| uid.to_string())
}

#[derive(Debug, Clone)]
pub enum Authority {
    /// Root (you through sudo), or the machine's owner: everything.
    You(String),
    /// An account through the helper: what being in `hire` and its own groups allow.
    Account(Box<Account>),
}

impl Authority {
    pub fn name(&self) -> String {
        match self {
            Authority::You(n) => n.clone(),
            Authority::Account(a) => a.name.clone(),
        }
    }

    /// May this caller lock, unlock or remove `target`? You: anyone. An account: an agent it
    /// asked for itself, so an agent that works for several can't be stopped by one of them.
    pub fn may_stop(&self, target: &str) -> Res<()> {
        let Authority::Account(by) = self else { return Ok(()) };
        let (_, t) = Desired::load_one(&config::etc(), target).map_err(Fail::usage)?;
        stops(by, &sys::Machine.groups_of(&by.name), &t).map_err(Fail::noperm)
    }
}

fn stops(by: &Account, holds: &BTreeSet<String>, target: &Account) -> Result<(), String> {
    if !holds.contains(config::HIRE) {
        return Err(format!("{} isn't in the group {}", by.name, config::HIRE));
    }
    if target.kind != Kind::Agent || target.name == by.name || target.hired_by.as_ref() != Some(&by.name) {
        return Err(format!("{} didn't hire {}", by.name, target.name));
    }
    Ok(())
}

/// The caller of a privileged verb. Refuses anyone who isn't root.
pub fn authority() -> Res<Authority> {
    if !sys::is_root() {
        return Err(Fail::noperm("run it with sudo (or, as yourself, plainly: it goes through ctx-fence's helper)"));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_who_hired_an_agent_stops_it() {
        let acct = |name: &str, more: &str| {
            let t = format!("name = \"{name}\"\nkind = \"agent\"\nuid = 20001\n{more}");
            config::parse_account(name, &t).unwrap()
        };
        let hire: BTreeSet<String> = ["hire".to_string()].into();
        let (pm, own) = (acct("pm", ""), acct("a", "hired_by = \"pm\"\n"));
        stops(&pm, &hire, &own).unwrap();
        assert!(stops(&pm, &BTreeSet::new(), &own).unwrap_err().contains("hire"));
        assert!(stops(&pm, &hire, &acct("a", "hired_by = \"pm2\"\n")).unwrap_err().contains("didn't hire"));
        assert!(stops(&pm, &hire, &acct("a", "")).is_err() && stops(&pm, &hire, &pm).is_err());
    }
}
