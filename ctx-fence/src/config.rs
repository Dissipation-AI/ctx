//! The record: `<etc>/machine.toml` (the machine), `<etc>/agents.d/<name>.toml` (one file per
//! account) and `<etc>/spaces.d/<space>.toml`. See ctx-os/SPEC.md, "The agent TOML" and "Spaces
//! and projects"; what CTXOS adds (Paperclip, secrets, sudo lines, merge rights, SSH keys) is in
//! CTXOS's own files, not here.
//!
//! Unknown keys are errors everywhere: a typo must never silently drop a limit.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Where the record lives. Fixed: the door runs as the agent, and a path the caller could
/// change would let it pick its own rules.
#[cfg(target_os = "macos")]
pub const ETC: &str = "/Library/Application Support/ctx-fence";
#[cfg(not(target_os = "macos"))]
pub const ETC: &str = "/etc/ctx-fence";

/// Root's runtime folder (locks, the helper's socket, accounts' runtime folders): gone at boot.
#[cfg(target_os = "macos")]
pub const RUN: &str = "/var/run/ctx-fence";
#[cfg(not(target_os = "macos"))]
pub const RUN: &str = "/run/ctx-fence";

/// What `apply` remembers between runs.
#[cfg(target_os = "macos")]
pub const STATE: &str = "/var/db/ctx-fence";
#[cfg(not(target_os = "macos"))]
pub const STATE: &str = "/var/lib/ctx-fence";

pub fn run_path(name: &str) -> PathBuf {
    PathBuf::from(RUN).join(name)
}

pub fn etc() -> PathBuf {
    PathBuf::from(ETC)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Agent,
    Service,
    Human,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Active,
    Fired,
}

/// Resource limits. Sizes are strings such as `16G` or `512M`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_high: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_weight: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tasks: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<String>,
}

impl Limits {
    /// These limits, with anything unset taken from `defaults`.
    pub fn or(&self, defaults: &Limits) -> Limits {
        Limits {
            memory: self.memory.clone().or_else(|| defaults.memory.clone()),
            memory_high: self.memory_high.clone().or_else(|| defaults.memory_high.clone()),
            swap: self.swap.clone().or_else(|| defaults.swap.clone()),
            cpu_weight: self.cpu_weight.or(defaults.cpu_weight),
            tasks: self.tasks.or(defaults.tasks),
            disk: self.disk.clone().or_else(|| defaults.disk.clone()),
        }
    }
}

/// Read or write: for a path, a space or a project. Ordered: write holds read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GrantAccess {
    Read,
    Write,
}

impl GrantAccess {
    pub fn word(self) -> &'static str {
        match self {
            GrantAccess::Read => "read",
            GrantAccess::Write => "write",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    pub path: PathBuf,
    pub access: GrantAccess,
}

/// `agents.d/<name>.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    pub name: String,
    pub kind: Kind,
    pub uid: u32,
    #[serde(default)]
    pub full_name: String,
    #[serde(default)]
    pub state: State,
    /// The colour ctx shows its tabs in (`#rrggbb`), if not the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colour: Option<String>,
    #[serde(default)]
    pub groups: Vec<String>,
    /// Spaces it reaches: the shared folder and every project that isn't scoped.
    #[serde(default)]
    pub spaces: BTreeMap<String, GrantAccess>,
    /// Single projects, `<space>/<project>`, with or without their space.
    #[serde(default)]
    pub projects: BTreeMap<String, GrantAccess>,
    /// Namespaces it administers: it makes and changes accounts and spaces named in them.
    #[serde(default)]
    pub manages: Vec<String>,
    /// Service accounts it looks after: it may switch into them and reads their tabs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub maintains: Vec<String>,
    /// Accounts whose tabs and recordings it may read: names, or `<namespace>/*`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observes: Vec<String>,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default, rename = "grant", skip_serializing_if = "Vec::is_empty")]
    pub grants: Vec<Grant>,
}

impl Account {
    pub fn is_active_agent(&self) -> bool {
        self.kind == Kind::Agent && self.state == State::Active
    }
    /// The executive: manages every namespace.
    pub fn is_executive(&self) -> bool {
        self.manages.iter().any(|n| n == ALL)
    }
    /// Whether `name` (an account, space or project's space) is in one of its namespaces.
    pub fn manages_name(&self, name: &str) -> bool {
        self.manages.iter().any(|ns| ns == ALL || crate::plan::in_namespace(name, ns))
    }
    /// Its access to `space` (its namespaces give write).
    pub fn space_access(&self, space: &str) -> Option<GrantAccess> {
        if self.manages_name(space) { Some(GrantAccess::Write) } else { self.spaces.get(space).copied() }
    }
    /// Its access to `space/project`: its own entry, or its space's unless the project is scoped.
    pub fn project_access(&self, spaces: &BTreeMap<String, Space>, space: &str, project: &str) -> Option<GrantAccess> {
        let scoped = spaces.get(space).and_then(|s| s.projects.get(project)).is_none_or(|p| p.scoped);
        let own = self.projects.get(&format!("{space}/{project}")).copied();
        let by_space = if scoped && !self.manages_name(space) { None } else { self.space_access(space) };
        own.max(by_space)
    }

    /// Whether it observes `name`: named, in a `<namespace>/*` entry, or maintained.
    pub fn observes_name(&self, name: &str) -> bool {
        self.maintains.iter().any(|m| m == name)
            || self.observes.iter().any(|o| match o.strip_suffix("/*") {
                Some(ns) => crate::plan::in_namespace(name, ns),
                None => o == name,
            })
    }
}

/// `manages = ["*"]`: every namespace (the executive). Only you set it.
pub const ALL: &str = "*";

/// One project of a space.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    /// `owner/name` on GitHub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Only accounts given this project reach it, not the space's members.
    #[serde(default)]
    pub scoped: bool,
}

/// `spaces.d/<space>.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Space {
    pub name: String,
    #[serde(default)]
    pub projects: BTreeMap<String, Project>,
}

/// Folder names inside a space or project that projects can't take.
const RESERVED: [&str; 2] = ["shared", "repo"];

/// The groups of a space and of a project (SPEC "Spaces and projects").
pub fn space_group(space: &str) -> String {
    format!("s-{space}")
}
pub fn space_write_group(space: &str) -> String {
    format!("s-{space}-w")
}
pub fn project_group(space: &str, project: &str) -> String {
    format!("p-{space}-{project}")
}
pub fn project_write_group(space: &str, project: &str) -> String {
    format!("p-{space}-{project}-w")
}

/// `space/project` split.
pub fn split_project(s: &str) -> Option<(&str, &str)> {
    let (a, b) = s.split_once('/')?;
    (valid_name(a) && valid_name(b)).then_some((a, b))
}

/// Parse one space file; `stem` is its file name without `.toml`.
pub fn parse_space(stem: &str, text: &str) -> Result<Space, String> {
    let s: Space = toml::from_str(text).map_err(|e| format!("spaces.d/{stem}.toml: {e}"))?;
    check_space(stem, &s).map_err(|e| format!("spaces.d/{stem}.toml: {e}"))?;
    Ok(s)
}

fn check_space(stem: &str, s: &Space) -> Result<(), String> {
    if s.name != stem {
        return Err(format!("name = \"{}\" but the file is {stem}.toml; they must match", s.name));
    }
    // s-<space>-w must fit in a group name (32).
    if !valid_name(&s.name) || s.name.len() > 28 {
        return Err(format!(
            "\"{}\" isn't a valid space name (a-z, 0-9 and -, starting with a letter, at most 28)",
            s.name
        ));
    }
    for (p, proj) in &s.projects {
        // p-<space>-<project>-w must fit in 32.
        if !valid_name(p) || s.name.len() + p.len() > 27 {
            return Err(format!(
                "\"{p}\" isn't a valid project name here (a-z, 0-9 and -; space and project together at most 27)"
            ));
        }
        if RESERVED.contains(&p.as_str()) {
            return Err(format!("\"{p}\" is a folder name in every space; choose another project name"));
        }
        if let Some(r) = &proj.repo {
            let ok = r.split_once('/').is_some_and(|(o, n)| {
                let part = |x: &str| {
                    !x.is_empty()
                        && !x.starts_with('.')
                        && x.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                };
                part(o) && part(n)
            });
            if !ok {
                return Err(format!("project {p}: repo \"{r}\" must be owner/name"));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Defaults {
    #[serde(default)]
    pub limits: Limits,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_total: Option<String>,
    #[serde(default)]
    pub overcommit: bool,
}

/// `machine.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    /// The person whose ctx may open tabs as any account through the door (the machine's owner).
    pub owner: String,
    pub uid_range: [u32; 2],
    #[serde(default = "default_home_root")]
    pub home_root: PathBuf,
    /// Per-account scratch folders (big files), if the machine has a place for them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch_root: Option<PathBuf>,
    #[serde(default = "default_spaces_root")]
    pub spaces_root: PathBuf,
    /// The account that owns projects' shared repos (CTXOS's merger); root's until it exists.
    #[serde(default = "default_repo_owner")]
    pub repo_owner: String,
    #[serde(default)]
    pub delegable_groups: Vec<String>,
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default)]
    pub budget: Budget,
    #[serde(default)]
    pub door: Door,
}

/// What a machine adds to every fenced account's reach and PATH (CTXOS: its delivered secrets,
/// and its shims first on PATH). `{name}` stands for the account's name.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Door {
    #[serde(default)]
    pub read: Vec<String>,
    #[serde(default)]
    pub write: Vec<String>,
    /// Folders put first on PATH.
    #[serde(default)]
    pub path: Vec<String>,
}

// A Mac's machine.toml names its own (/Users, /Users/Shared/Spaces): its installer writes them.
fn default_home_root() -> PathBuf {
    "/home".into()
}
fn default_spaces_root() -> PathBuf {
    "/srv/spaces".into()
}
fn default_repo_owner() -> String {
    "merger".into()
}

/// Account and space names: `^[a-z][a-z0-9-]{0,30}$`.
pub fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 31
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// A size such as `16G`, `512M`, `1T`, `1024K` or plain bytes, in bytes.
pub fn bytes(size: &str) -> Option<u64> {
    let s = size.trim();
    let (n, mult) = match s.chars().last()? {
        'K' | 'k' => (&s[..s.len() - 1], 1u64 << 10),
        'M' | 'm' => (&s[..s.len() - 1], 1 << 20),
        'G' | 'g' => (&s[..s.len() - 1], 1 << 30),
        'T' | 't' => (&s[..s.len() - 1], 1 << 40),
        c if c.is_ascii_digit() => (s, 1),
        _ => return None,
    };
    n.parse::<u64>().ok()?.checked_mul(mult)
}

pub fn parse_machine(text: &str) -> Result<Machine, String> {
    let m: Machine = toml::from_str(text).map_err(|e| format!("machine.toml: {e}"))?;
    if m.uid_range[0] == 0 || m.uid_range[0] > m.uid_range[1] {
        return Err("machine.toml: uid_range must be [low, high] with 0 < low <= high".into());
    }
    if !valid_name(&m.owner) {
        return Err(format!("machine.toml: owner \"{}\" isn't an account name", m.owner));
    }
    let scratch = m.scratch_root.clone().unwrap_or_else(|| "/".into());
    for (what, p) in [("home_root", &m.home_root), ("scratch_root", &scratch), ("spaces_root", &m.spaces_root)] {
        if !p.is_absolute() {
            return Err(format!("machine.toml: {what} must be an absolute path"));
        }
    }
    for p in m.door.read.iter().chain(&m.door.write).chain(&m.door.path) {
        if !p.starts_with('/') || p.contains("..") || p.contains(':') {
            return Err(format!("machine.toml: door path \"{p}\" must be absolute, without .. or :"));
        }
    }
    if !valid_name(&m.repo_owner) {
        return Err(format!("machine.toml: repo_owner \"{}\" isn't an account name", m.repo_owner));
    }
    check_limits("machine.toml defaults", &m.defaults.limits)?;
    if let Some(t) = &m.budget.memory_total
        && bytes(t).is_none()
    {
        return Err(format!("machine.toml: budget.memory_total \"{t}\" isn't a size"));
    }
    Ok(m)
}

/// Parse one account file; `stem` is its file name without `.toml`, which must be its name.
pub fn parse_account(stem: &str, text: &str) -> Result<Account, String> {
    let a: Account = toml::from_str(text).map_err(|e| format!("agents.d/{stem}.toml: {e}"))?;
    check_account(stem, &a).map_err(|e| format!("agents.d/{stem}.toml: {e}"))?;
    Ok(a)
}

fn check_limits(what: &str, l: &Limits) -> Result<(), String> {
    for (k, v) in [("memory", &l.memory), ("memory_high", &l.memory_high), ("swap", &l.swap), ("disk", &l.disk)] {
        if let Some(v) = v
            && bytes(v).is_none()
        {
            return Err(format!("{what}: {k} \"{v}\" isn't a size (say 16G or 512M)"));
        }
    }
    if let (Some(h), Some(m)) = (&l.memory_high, &l.memory)
        && bytes(h) > bytes(m)
    {
        return Err(format!("{what}: memory_high is above memory"));
    }
    if l.cpu_weight.is_some_and(|w| !(1..=10000).contains(&w)) {
        return Err(format!("{what}: cpu_weight must be 1 to 10000"));
    }
    if l.tasks == Some(0) {
        return Err(format!("{what}: tasks must be at least 1"));
    }
    Ok(())
}

/// The rules one file must meet on its own.
fn check_account(stem: &str, a: &Account) -> Result<(), String> {
    if a.name != stem {
        return Err(format!("name = \"{}\" but the file is {stem}.toml; they must match", a.name));
    }
    if !valid_name(&a.name) {
        return Err(format!(
            "\"{}\" isn't a valid account name (a-z, 0-9 and -, starting with a letter, at most 31)",
            a.name
        ));
    }
    if a.name.starts_with("s-") || a.name.starts_with("p-") {
        return Err("names starting with s- or p- are spaces' and projects' groups".into());
    }
    if a.uid == 0 {
        return Err("uid 0 is root's".into());
    }
    for g in a.groups.iter().chain(a.spaces.keys()) {
        if !valid_name(g) {
            return Err(format!("\"{g}\" isn't a valid group or space name"));
        }
    }
    for ns in &a.manages {
        if ns != ALL && !valid_name(ns) {
            return Err(format!("\"{ns}\" isn't a valid namespace (a name, or \"*\" for all)"));
        }
    }
    for p in a.projects.keys() {
        if split_project(p).is_none() {
            return Err(format!("project \"{p}\" must be <space>/<project>"));
        }
    }
    for o in a.maintains.iter().map(String::as_str).chain(a.observes.iter().map(|o| o.strip_suffix("/*").unwrap_or(o)))
    {
        if !valid_name(o) {
            return Err(format!("\"{o}\" isn't an account name (or, in observes, <namespace>/*)"));
        }
    }
    if let Some(c) = &a.colour
        && !(c.len() == 7 && c.starts_with('#') && c[1..].bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(format!("colour \"{c}\" must be #rrggbb"));
    }
    if a.full_name.chars().any(|c| c == ':' || c == ',' || c.is_control()) {
        return Err("full_name can't hold ':', ',' or control characters (passwd fields)".into());
    }
    check_limits("limits", &a.limits)?;
    for g in &a.grants {
        if !g.path.is_absolute() || g.path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            return Err(format!("grant path {} must be absolute, without ..", g.path.display()));
        }
        // One spelling per path, so `grant … none` finds what `grant … read` wrote.
        if g.path.as_os_str() != g.path.components().collect::<std::path::PathBuf>().as_os_str() {
            return Err(format!("grant path {} isn't in plain form (no ., //, or trailing /)", g.path.display()));
        }
    }
    Ok(())
}

/// The whole desired state: the machine and every account file.
#[derive(Debug, Clone)]
pub struct Desired {
    pub machine: Machine,
    pub accounts: BTreeMap<String, Account>,
    pub spaces: BTreeMap<String, Space>,
}

/// The `.toml` files of a folder under `etc`, sorted, as (stem, path); none if it's missing.
fn toml_files(dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    let mut entries: Vec<_> = match std::fs::read_dir(dir) {
        Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    entries.sort();
    Ok(entries
        .into_iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("toml"))
        .map(|p| (p.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string(), p))
        .collect())
}

impl Desired {
    /// Read `<etc>/machine.toml`, `<etc>/agents.d/*.toml` and `<etc>/spaces.d/*.toml`, and check
    /// the file set as a whole.
    pub fn load(etc: &Path) -> Result<Desired, String> {
        let read = |p: &Path| std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()));
        let machine = parse_machine(&read(&etc.join("machine.toml"))?)?;
        let mut accounts = BTreeMap::new();
        for (stem, p) in toml_files(&etc.join("agents.d"))? {
            let a = parse_account(&stem, &read(&p)?)?;
            accounts.insert(stem, a);
        }
        let mut spaces = BTreeMap::new();
        for (stem, p) in toml_files(&etc.join("spaces.d"))? {
            let s = parse_space(&stem, &read(&p)?)?;
            spaces.insert(stem, s);
        }
        let d = Desired { machine, accounts, spaces };
        d.check()?;
        Ok(d)
    }

    /// Only the file for `name` (and the machine file): what `launch`, `exec` and `ls` need.
    pub fn load_one(etc: &Path, name: &str) -> Result<(Machine, Account), String> {
        if !valid_name(name) {
            return Err(format!("\"{name}\" isn't an account name"));
        }
        let read = |p: &Path| std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()));
        let machine = parse_machine(&read(&etc.join("machine.toml"))?)?;
        let a = parse_account(name, &read(&etc.join("agents.d").join(format!("{name}.toml")))?)?;
        Ok((machine, a))
    }

    /// The rules the file set must meet as a whole (SPEC: "Rules `apply` enforces").
    pub fn check(&self) -> Result<(), String> {
        let [lo, hi] = self.machine.uid_range;
        let mut uids = BTreeMap::new();
        let mut namespaces: BTreeMap<&str, &str> = BTreeMap::new();
        for a in self.accounts.values() {
            if let Some(other) = uids.insert(a.uid, &a.name) {
                return Err(format!("{} and {other} both have uid {}", a.name, a.uid));
            }
            // People who had accounts before CTXOS keep their uid.
            if a.kind != Kind::Human && !(lo..=hi).contains(&a.uid) {
                return Err(format!("{}: uid {} is outside uid_range [{lo}, {hi}]", a.name, a.uid));
            }
            if a.state == State::Fired {
                continue;
            }
            for m in &a.maintains {
                if !self.accounts.get(m).is_some_and(|s| s.kind == Kind::Service && s.state == State::Active) {
                    return Err(format!("{}: maintains {m}, which isn't an active service account", a.name));
                }
            }
            for ns in a.manages.iter().filter(|n| *n != ALL) {
                if let Some(other) = namespaces.insert(ns, &a.name) {
                    return Err(format!("{} and {other} both manage the namespace \"{ns}\"", a.name));
                }
            }
        }
        // Namespaces may not nest either: "nng" and "nng-x" would both own "nng-x-1".
        let ns: Vec<&str> = namespaces.keys().copied().collect();
        for a in &ns {
            for b in &ns {
                if a != b && b.starts_with(&format!("{a}-")) {
                    return Err(format!("the namespaces \"{a}\" and \"{b}\" overlap"));
                }
            }
        }
        self.check_spaces()?;
        if let Some(total) = self.machine.budget.memory_total.as_deref().and_then(bytes)
            && !self.machine.budget.overcommit
        {
            let sum: u64 = self
                .accounts
                .values()
                .filter(|a| a.is_active_agent())
                .filter_map(|a| a.limits.or(&self.machine.defaults.limits).memory.as_deref().and_then(bytes))
                .sum();
            if sum > total {
                return Err(format!(
                    "active agents' memory limits add up to more than budget.memory_total ({sum} > {total} bytes); raise it or set overcommit = true"
                ));
            }
        }
        Ok(())
    }
}

impl Desired {
    /// Spaces and projects: every one named exists, and no two give the same group name.
    fn check_spaces(&self) -> Result<(), String> {
        let mut groups: BTreeMap<String, String> = BTreeMap::new();
        for s in self.spaces.values() {
            let mut add = |g: String, what: String| match groups.insert(g.clone(), what.clone()) {
                Some(other) => Err(format!("{what} and {other} would both have the group {g}; rename one")),
                None => Ok(()),
            };
            add(space_group(&s.name), format!("space {}", s.name))?;
            add(space_write_group(&s.name), format!("space {}", s.name))?;
            for p in s.projects.keys() {
                add(project_group(&s.name, p), format!("project {}/{p}", s.name))?;
                add(project_write_group(&s.name, p), format!("project {}/{p}", s.name))?;
            }
        }
        for a in self.accounts.values().filter(|a| a.state == State::Active) {
            if let Some(what) = groups.get(&a.name) {
                return Err(format!("{} has the name of {what}'s group", a.name));
            }
            for s in a.spaces.keys() {
                if !self.spaces.contains_key(s) {
                    return Err(format!("{}: there's no space {s} (spaces.d/{s}.toml)", a.name));
                }
            }
            for p in a.projects.keys() {
                let (s, pr) = split_project(p).unwrap_or_default();
                if !self.spaces.get(s).is_some_and(|sp| sp.projects.contains_key(pr)) {
                    return Err(format!("{}: there's no project {p} (spaces.d/{s}.toml)", a.name));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MACHINE: &str = r#"
owner = "chuck"
uid_range = [20000, 59999]
scratch_root = "/mnt/fast/agents"
delegable_groups = ["gpu"]

[defaults.limits]
memory = "8G"
memory_high = "7G"
tasks = 1024

[budget]
memory_total = "56G"
overcommit = true
"#;

    const ALPHA: &str = r##"
name = "nng-alpha"
kind = "agent"
uid = 20017
full_name = "neural-net-gen worker"
colour = "#3366ff"
groups = ["gpu"]
spaces = { nng = "write" }

[limits]
memory = "16G"
memory_high = "14G"

[[grant]]
path = "/mnt/fast/datasets/mnist"
access = "read"
"##;

    #[test]
    fn the_specs_example_parses() {
        let m = parse_machine(MACHINE).unwrap();
        assert_eq!(m.home_root, PathBuf::from("/home"));
        assert_eq!(m.repo_owner, "merger");
        let a = parse_account("nng-alpha", ALPHA).unwrap();
        assert!(a.is_active_agent());
        assert_eq!(a.grants[0].access, GrantAccess::Read);
        assert_eq!(a.limits.or(&m.defaults.limits).tasks, Some(1024));
        let back = parse_account("nng-alpha", &toml::to_string(&a).unwrap()).unwrap();
        assert_eq!(back, a);
    }

    #[test]
    fn typos_and_bad_values_are_errors() {
        let bad = |from: &str, to: &str| parse_account("nng-alpha", &ALPHA.replacen(from, to, 1)).unwrap_err();
        assert!(bad("memory = \"16G\"", "memroy = \"16G\"").contains("memroy"));
        assert!(bad("name = \"nng-alpha\"", "name = \"nng-beta\"").contains("must match"));
        assert!(bad("memory = \"16G\"", "memory = \"lots\"").contains("isn't a size"));
        assert!(bad("memory_high = \"14G\"", "memory_high = \"20G\"").contains("above memory"));
        assert!(bad("path = \"/mnt/fast/datasets/mnist\"", "path = \"mnt/x\"").contains("absolute"));
        assert!(bad("path = \"/mnt/fast/datasets/mnist\"", "path = \"/mnt/../etc\"").contains("absolute"));
        assert!(bad("uid = 20017", "uid = 0").contains("root"));
        assert!(bad("path = \"/mnt/fast/datasets/mnist\"", "path = \"/mnt/fast/./x\"").contains("plain form"));
        assert!(bad("full_name = \"neural-net-gen worker\"", "full_name = \"a:b\"").contains("full_name"));
        assert!(bad("colour = \"#3366ff\"", "colour = \"blue\"").contains("#rrggbb"));
        assert!(bad("groups = [\"gpu\"]", "groups = [\"gpu\"]\nobserves = [\"Bad\"]").contains("account name"));
        // CTXOS's fields belong in CTXOS's files.
        assert!(bad("groups = [\"gpu\"]", "groups = [\"gpu\"]\nlogin = \"key\"").contains("login"));
        assert!(bad("groups = [\"gpu\"]", "groups = [\"gpu\"]\nmerge = []").contains("merge"));
        assert!(parse_machine(&MACHINE.replace("owner = \"chuck\"\n", "")).unwrap_err().contains("owner"));
    }

    #[test]
    fn names_and_sizes() {
        assert!(valid_name("nng-alpha") && valid_name("a") && !valid_name("Nng") && !valid_name("-a"));
        assert!(!valid_name("a b") && !valid_name("t-e -G sudo") && !valid_name(&"a".repeat(32)));
        assert_eq!(bytes("8G"), Some(8 << 30));
        assert_eq!(bytes("512M"), Some(512 << 20));
        assert_eq!(bytes("100"), Some(100));
        assert_eq!(bytes("G"), None);
        assert_eq!(bytes("8X"), None);
    }

    fn desired(accounts: &[(&str, &str)]) -> Desired {
        Desired {
            machine: parse_machine(MACHINE).unwrap(),
            accounts: accounts.iter().map(|(n, t)| (n.to_string(), parse_account(n, t).unwrap())).collect(),
            spaces: [("nng".to_string(), parse_space("nng", "name = \"nng\"\n[projects.model]\n").unwrap())].into(),
        }
    }

    #[test]
    fn rules_across_files() {
        let beta = ALPHA.replace("nng-alpha", "nng-beta");
        let d = desired(&[("nng-alpha", ALPHA), ("nng-beta", &beta)]);
        assert!(d.check().unwrap_err().contains("uid"));
        let beta = beta.replace("uid = 20017", "uid = 20018");
        desired(&[("nng-alpha", ALPHA), ("nng-beta", &beta)]).check().unwrap();
        let out = ALPHA.replace("uid = 20017", "uid = 70000");
        assert!(desired(&[("nng-alpha", &out)]).check().unwrap_err().contains("uid_range"));
        let pm1 = ALPHA.replace("spaces = { nng = \"write\" }", "spaces = { nng = \"write\" }\nmanages = [\"nng\"]");
        let pm2 = beta.replace("spaces = { nng = \"write\" }", "spaces = { nng = \"write\" }\nmanages = [\"nng-x\"]");
        assert!(desired(&[("nng-alpha", &pm1), ("nng-beta", &pm2)]).check().unwrap_err().contains("overlap"));
        let pm2 = pm2.replace("nng-x", "nng");
        assert!(desired(&[("nng-alpha", &pm1), ("nng-beta", &pm2)]).check().unwrap_err().contains("both manage"));
        let fired = pm2.replace("groups = [\"gpu\"]", "groups = [\"gpu\"]\nstate = \"fired\"");
        desired(&[("nng-alpha", &pm1), ("nng-beta", &fired)]).check().unwrap();
    }

    #[test]
    fn maintainers_and_observers() {
        let bridge = "name = \"nng-bridge\"\nkind = \"service\"\nuid = 20030\n";
        let keeper = ALPHA.replace("groups = [\"gpu\"]", "groups = [\"gpu\"]\nmaintains = [\"nng-bridge\"]");
        desired(&[("nng-alpha", &keeper), ("nng-bridge", bridge)]).check().unwrap();
        // Only a service is maintained.
        let other = ALPHA.replace("nng-alpha", "nng-beta").replace("uid = 20017", "uid = 20018");
        let wrong = keeper.replace("maintains = [\"nng-bridge\"]", "maintains = [\"nng-beta\"]");
        assert!(desired(&[("nng-alpha", &wrong), ("nng-beta", &other)]).check().unwrap_err().contains("service"));
        let a = parse_account("nng-alpha", &keeper).unwrap();
        assert!(a.observes_name("nng-bridge") && !a.observes_name("nng-beta"));
        let pm = parse_account(
            "nng-alpha",
            &ALPHA.replace("groups = [\"gpu\"]", "groups = [\"gpu\"]\nobserves = [\"nng/*\", \"mail\"]"),
        )
        .unwrap();
        assert!(pm.observes_name("nng-beta") && pm.observes_name("mail") && !pm.observes_name("nngx-a"));
    }

    #[test]
    fn memory_budget_without_overcommit() {
        let mut d = desired(&[("nng-alpha", ALPHA)]);
        d.machine.budget.overcommit = false;
        d.machine.budget.memory_total = Some("8G".into());
        assert!(d.check().unwrap_err().contains("memory_total"));
        d.machine.budget.memory_total = Some("16G".into());
        d.check().unwrap();
    }

    #[test]
    fn spaces_and_projects() {
        let sp = |t: &str| parse_space("nng", t);
        assert!(sp("name = \"nng\"\n[projects.shared]\n").unwrap_err().contains("folder name"));
        assert!(sp("name = \"nng\"\n[projects.model]\nrepo = \"x\"\n").unwrap_err().contains("owner/name"));
        assert!(sp("name = \"nng\"\n[projects.model]\nscope = true\n").unwrap_err().contains("scope"));
        let long = format!("name = \"nng\"\n[projects.{}]\n", "a".repeat(25));
        assert!(sp(&long).unwrap_err().contains("at most 27"));
        assert!(parse_space("x", "name = \"nng\"\n").unwrap_err().contains("must match"));

        let bad = |from: &str, to: &str| parse_account("nng-alpha", &ALPHA.replacen(from, to, 1)).unwrap_err();
        assert!(bad("spaces = { nng = \"write\" }", "spaces = { nng = \"all\" }").contains("all"));
        assert!(
            bad("groups = [\"gpu\"]", "groups = [\"gpu\"]\nprojects = { nng = \"read\" }")
                .contains("<space>/<project>")
        );
        assert!(parse_account("s-x", &ALPHA.replace("nng-alpha", "s-x")).unwrap_err().contains("s- or p-"));

        let a = ALPHA.replace("groups = [\"gpu\"]", "groups = [\"gpu\"]\nprojects = { \"nng/nope\" = \"read\" }");
        assert!(desired(&[("nng-alpha", &a)]).check().unwrap_err().contains("no project nng/nope"));
        let a = ALPHA.replace("spaces = { nng = \"write\" }", "spaces = { other = \"read\" }");
        assert!(desired(&[("nng-alpha", &a)]).check().unwrap_err().contains("no space other"));
        let mut d = desired(&[]);
        d.spaces.insert("a-b".into(), parse_space("a-b", "name = \"a-b\"\n[projects.c]\n").unwrap());
        d.spaces.insert("a".into(), parse_space("a", "name = \"a\"\n[projects.b-c]\n").unwrap());
        assert!(d.check().unwrap_err().contains("p-a-b-c"));

        let mut d = desired(&[]);
        d.spaces.insert(
            "t".into(),
            parse_space("t", "name = \"t\"\n[projects.open]\n[projects.closed]\nscoped = true\n").unwrap(),
        );
        let acct = |extra: &str| {
            parse_account("t-a", &format!("name = \"t-a\"\nkind = \"agent\"\nuid = 20001\n{extra}")).unwrap()
        };
        let reader = acct("spaces = { t = \"read\" }");
        assert_eq!(reader.project_access(&d.spaces, "t", "open"), Some(GrantAccess::Read));
        assert_eq!(reader.project_access(&d.spaces, "t", "closed"), None);
        let one = acct("projects = { \"t/closed\" = \"write\" }");
        assert_eq!(one.project_access(&d.spaces, "t", "closed"), Some(GrantAccess::Write));
        assert_eq!(one.space_access("t"), None);
        let pm = acct("manages = [\"t\"]");
        assert_eq!(pm.project_access(&d.spaces, "t", "closed"), Some(GrantAccess::Write));
        let exec = acct("manages = [\"*\"]");
        assert!(exec.is_executive() && exec.manages_name("anything"));
        let mut d =
            desired(&[("nng-alpha", &ALPHA.replace("groups = [\"gpu\"]", "groups = [\"gpu\"]\nmanages = [\"nng\"]"))]);
        d.accounts.insert("t-a".into(), exec);
        d.check().unwrap();
    }
}
