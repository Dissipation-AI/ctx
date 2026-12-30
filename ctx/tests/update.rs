//! `ctx update`'s installer against a pretend root (`CTX_UPDATE_ROOT`): all the pieces change, or
//! none does. What needs a real administrator (the helper, launchd, CTX.app) is in
//! scripts/update-e2e.sh, which CI runs.

mod common;
use common::{Server, ctx_bin};
use ctx_protocol::{PROTOCOL_VERSION, VERSION};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const MAC: bool = cfg!(target_os = "macos");

fn script(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\n{text}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The installed pieces, from an older version, under a pretend root; and a built set.
struct Computer {
    root: PathBuf,
    set: PathBuf,
}

/// fence's files on a Mac. (On Linux it's a package, which updates it.)
const HELPER: &str = "Library/PrivilegedHelperTools/ctx-fence";
const SERVICE: &str = "Library/LaunchDaemons/com.ctx-fence.helper.plist";

/// A stand-in for the program fence, in a set.
const FENCE: &str = r#"echo '{"version":"0.2.0+eeeeeeeeeeee","helper":6,"running":6}'"#;

/// ctx-chat-sessions, and a stand-in for the new one in a set.
const CHATS: &str = "usr/local/bin/ctx-chat-sessions";
const NEW_CHATS: &str = "echo 'ctx-chat-sessions 0.1.0+dddddddddddd'";

impl Computer {
    fn new(s: &Server, old_protocol: u32) -> Computer {
        let (root, set) = (s.dir.join("root"), s.dir.join("set"));
        let old = format!("(ctx aaaaaaaaaaaa, protocol {old_protocol}, helper 4)");
        script(&root.join("usr/local/bin/ctx"), &format!("echo 'ctx 0.1.0+aaaaaaaaaaaa {old}'"));
        script(&root.join("usr/local/bin/ctx-launch"), "# old");
        if MAC {
            script(&root.join(HELPER), "# old");
            script(&root.join("usr/local/bin/ctx-fence"), "# old");
        }
        std::fs::create_dir_all(set.join("bin")).unwrap();
        std::fs::copy(ctx_bin(), set.join("bin/ctx")).unwrap();
        script(&set.join("bin/ctx-launch"), "# new");
        if MAC {
            script(&set.join("fence/fence"), FENCE);
            script(&set.join("fence/prepare.sh"), "cd \"$1\"; echo new helper >helper; echo new >service.plist");
        }
        let me = String::from_utf8(Command::new(ctx_bin()).arg("--version").output().unwrap().stdout).unwrap();
        script(&set.join("bin/ctx-tui"), &format!("echo 'ctx-tui{}'", me.trim().trim_start_matches("ctx")));
        script(&root.join(CHATS), "echo 'ctx-chat-sessions 0.1.0+cccccccccccc'");
        script(&set.join("bin/ctx-chat-sessions"), NEW_CHATS);
        for skill in ["using-ctx", "interactive-programs"] {
            script(&set.join("skills").join(skill).join("SKILL.md"), "new");
        }
        if MAC {
            let app = "Contents/MacOS/CTX";
            script(&root.join("Applications/CTX.app").join(app), &format!("echo 'CTX 0.1.0+bbbbbbb {old}'"));
            script(&set.join("CTX.app").join(app), &format!("echo 'CTX{}'", me.trim().trim_start_matches("ctx")));
        }
        Computer { root, set }
    }

    fn ctx(&self, s: &Server, args: &[&str], env: &[(&str, &str)]) -> (String, i32) {
        let mut c = Command::new(ctx_bin());
        s.envs(&mut c);
        c.env("CTX_UPDATE_ROOT", &self.root).envs(env.iter().copied()).args(args);
        let o = c.stdin(std::process::Stdio::null()).output().unwrap();
        let text = String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr);
        (text, o.status.code().unwrap())
    }

    fn install(&self, s: &Server, more: &[&str], env: &[(&str, &str)]) -> (String, i32) {
        let set = self.set.display().to_string();
        self.ctx(s, &[&["update-install", &set], more].concat(), env)
    }

    /// Every file under the pretend root and what's in it, but for the updater's own log and lock.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(d: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if !p.ends_with("update.log") && !p.ends_with("update.lock") {
                    out.insert(p.clone(), std::fs::read(&p).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.root, &mut out);
        out
    }
}

#[test]
fn every_piece_changes_and_open_tabs_stay() {
    let s = Server::start("update-all");
    let c = Computer::new(&s, PROTOCOL_VERSION);
    s.ctx(&["open", "tab", "named", "Kept", "at", "/tmp"]).ok();
    let shell = || s.ctx(&["run", "in", "Kept", "echo $$"]).ok().stdout.clone();
    let before = shell();
    let (said, code) = c.install(&s, &[], &[]);
    assert_eq!(code, 0, "{said}");
    assert!(said.contains(&format!("Installed ctx {VERSION}")), "{said}");
    let files = c.files();
    let new = |p: &str| String::from_utf8_lossy(&files[&c.root.join(p)]).contains("new");
    assert!(new("usr/local/bin/ctx-launch"));
    // It wasn't installed before: an update adds it.
    assert!(files.contains_key(&c.root.join("usr/local/bin/ctx-tui")));
    if MAC {
        assert!(new(HELPER) && new(SERVICE) && files.contains_key(&c.root.join("usr/local/bin/fence")));
        assert!(!files.contains_key(&c.root.join("usr/local/bin/ctx-fence")), "fence's old name is still there");
        assert!(!files.keys().any(|p| p.to_string_lossy().contains("fence.new")), "{:?}", files.keys());
    }
    assert_eq!(files[&c.root.join("usr/local/bin/ctx")], std::fs::read(ctx_bin()).unwrap());
    assert!(
        !files.keys().any(|p| [".ctx-old", ".ctx-new"].iter().any(|e| p.to_string_lossy().contains(e))),
        "leftovers: {:?}",
        files.keys()
    );
    assert_eq!(shell(), before, "the tab's shell is another one");
    let (said, code) = c.ctx(&s, &["status"], &[]);
    assert!(code == 0 && said.contains("ctx-tui: ") && said.contains("They match."), "{said}");
    assert!(!MAC || said.contains("fence: 0.2.0+eeeeeeeeeeee"), "{said}");
    assert!(said.contains("ctx-chat-sessions: 0.1.0+dddddddddddd"), "{said}");
}

/// A set without ctx-chat-sessions (its repository can't be read from here) leaves it as it is, and
/// one whose ctx-chat-sessions doesn't run installs nothing.
#[test]
fn ctx_chat_sessions_stays_when_there_is_no_new_one_or_a_broken_one() {
    let s = Server::start("update-chats");
    let c = Computer::new(&s, PROTOCOL_VERSION);
    let before = c.files();
    script(&c.set.join("bin/ctx-chat-sessions"), "exit 1");
    let (said, code) = c.install(&s, &[], &[]);
    assert!(code == 1 && said.contains("the installed ctx-chat-sessions answers as None"), "{said}");
    assert!(c.files() == before);
    std::fs::remove_file(c.set.join("bin/ctx-chat-sessions")).unwrap();
    let (said, code) = c.install(&s, &[], &[]);
    assert_eq!(code, 0, "{said}");
    assert_eq!(c.files()[&c.root.join(CHATS)], before[&c.root.join(CHATS)]);
}

/// A set without fence (its repository can't be read from here): the rest moves, fence stays, and
/// `ctx status` says so while it's the one from before ctx-fence had its own repository.
#[test]
fn without_a_new_fence_the_old_one_stays() {
    let s = Server::start("update-no-fence");
    let c = Computer::new(&s, PROTOCOL_VERSION);
    let _ = std::fs::remove_dir_all(c.set.join("fence"));
    let (said, code) = c.install(&s, &[], &[]);
    assert_eq!(code, 0, "{said}");
    let (said, code) = c.ctx(&s, &["status"], &[]);
    assert_eq!(code, 0, "{said}");
    if MAC {
        assert_eq!(std::fs::read_to_string(c.root.join(HELPER)).unwrap(), "#!/bin/sh\n# old\n");
        assert!(said.contains("older ctx-fence") && said.contains("sudo ctx update"), "{said}");
    }
}

#[test]
fn a_failure_at_any_step_leaves_the_old_set() {
    let s = Server::start("update-fail");
    let c = Computer::new(&s, PROTOCOL_VERSION);
    let before = c.files();
    for at in ["copy", "swap", "check"] {
        let (said, code) = c.install(&s, &[], &[("CTX_UPDATE_FAIL", at)]);
        assert_eq!(code, 1, "{at}: {said}");
        assert!(said.contains("the versions from before it are in place"), "{at}: {said}");
        assert_eq!(c.files().keys().collect::<Vec<_>>(), before.keys().collect::<Vec<_>>(), "{at}");
        assert!(c.files() == before, "{at}: a file changed");
    }
}

#[test]
fn a_swap_the_computer_died_in_is_undone_by_the_next_run() {
    let s = Server::start("update-died");
    let c = Computer::new(&s, PROTOCOL_VERSION);
    let (bin, state) = (
        c.root.join("usr/local/bin"),
        c.root.join(if MAC { "Library/Application Support/ctx" } else { "var/lib/ctx" }),
    );
    std::fs::create_dir_all(&state).unwrap();
    // ctx had been swapped and ctx-launch hadn't.
    std::fs::rename(bin.join("ctx"), bin.join(".ctx.ctx-old")).unwrap();
    std::fs::copy(ctx_bin(), bin.join("ctx")).unwrap();
    let swaps = serde_json::json!([
        {"dest": bin.join("ctx"), "had_old": true}, {"dest": bin.join("ctx-launch"), "had_old": true}]);
    std::fs::write(state.join("update-journal.json"), swaps.to_string()).unwrap();
    let (said, _) = c.ctx(&s, &["status"], &[]);
    assert!(said.contains("cut off part way") && said.contains("sudo ctx update"), "{said}");
    let (said, code) = c.install(&s, &[], &[("CTX_UPDATE_FAIL", "copy")]);
    assert!(code == 1 && said.contains("putting the old pieces back first"), "{said}");
    assert!(std::fs::read_to_string(bin.join("ctx")).unwrap().contains("aaaaaaaaaaaa"));
    assert!(!state.join("update-journal.json").exists());
}

#[test]
fn status_says_when_the_pieces_dont_match() {
    let s = Server::start("update-status");
    let c = Computer::new(&s, PROTOCOL_VERSION - 1);
    let (said, code) = c.ctx(&s, &["status"], &[]);
    assert!(code == 0 && said.contains("THEY DON'T MATCH") && said.contains("sudo ctx update"), "{said}");
    let (said, _) = c.ctx(&s, &["status", "as", "json"], &[]);
    let v: serde_json::Value = serde_json::from_str(&said).unwrap();
    assert_eq!(v["installed"]["match_each_other"], false);
    assert_eq!(v["installed"]["pieces"][0]["protocol"], PROTOCOL_VERSION - 1);
}

/// A server of another version (a stand-in that answers as one): the update asks before it
/// restarts it, and with nobody to ask it changes nothing.
#[test]
fn a_server_restart_is_never_silent() {
    use ctx_protocol::*;
    let mut s = Server::start("update-ask");
    s.stop();
    let c = Computer::new(&s, PROTOCOL_VERSION - 1);
    let socket = s.dir.join("run/server.sock");
    let _ = std::fs::remove_file(&socket);
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let _: Option<Hello> = read_message(&mut stream).unwrap_or(None);
            let old = Welcome::VersionMismatch {
                server_version: "0.1.0+aaaaaaaaaaaa".into(),
                server_protocol: PROTOCOL_VERSION - 1,
                message: String::new(),
                busy_tabs: vec![3, 5],
            };
            let _ = write_message(&mut stream, &old);
        }
    });
    let before = c.files();
    let (said, code) = c.install(&s, &[], &[]);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("has to restart the ctx server") && said.contains("tabs 3 and 5 stops"), "{said}");
    assert!(said.contains("sudo ctx update without asking"), "{said}");
    assert!(c.files() == before);
}

#[test]
fn no_network_and_a_failed_build_change_nothing() {
    let s = Server::start("update-prepare");
    let c = Computer::new(&s, PROTOCOL_VERSION);
    let before = c.files();
    // No network: what curl says when it can't find the host.
    let fake = s.dir.join("fake-bin");
    script(&fake.join("curl"), "echo 'curl: (6) Could not resolve host: api.github.com' >&2; exit 6");
    let path = format!("{}:{}", fake.display(), std::env::var("PATH").unwrap());
    let (said, code) = c.ctx(&s, &["update"], &[("PATH", &path)]);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("Nothing was changed") && said.contains("Could not resolve host"), "{said}");
    // A commit that doesn't build.
    let from = s.dir.join("checkouts");
    for repo in ["ctx", "ctx-app"] {
        let r = from.join(repo);
        std::fs::create_dir_all(&r).unwrap();
        std::fs::write(r.join("Cargo.toml"), "not a manifest").unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git").arg("-C").arg(&r).args(args).output().unwrap();
            assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["-c", "user.name=t", "-c", "user.email=t@localhost", "commit", "-q", "-m", "broken"]);
    }
    let (said, code) = c.ctx(&s, &["update"], &[("CTX_UPDATE_FROM", from.to_str().unwrap())]);
    assert_eq!(code, 1, "{said}");
    assert!(said.contains("Nothing was changed: the build failed"), "{said}");
    assert!(c.files() == before);
}
