//! The way to something shared: the folders above it are opened for passing through, toward it
//! only.

use crate::acl::{self, Entry, Node, Who};
use std::path::Path;

/// The folders above `path` (resolved as the caller sees it), nearest first, while they are
/// the caller's own folders, each opened without following links.
fn own_folders_above(path: &Path, f: &mut dyn FnMut(&Node, &std::ffi::OsStr)) {
    // SAFETY: getuid.
    let mine = unsafe { libc::getuid() };
    let Some(path) = resolve(path) else { return };
    let mut child = path.as_path();
    while let Some(p) = child.parent() {
        let (Ok(folder), Some(name)) = (Node::open(p), child.file_name()) else { break };
        if folder.uid() != mine || !folder.is_dir() {
            break;
        }
        f(&folder, name);
        child = p;
    }
}

/// `path` with links resolved; a path that's gone is resolved as far as it still exists (the way
/// to a deleted file still has entries to take back).
fn resolve(path: &Path) -> Option<std::path::PathBuf> {
    match std::fs::canonicalize(path) {
        Ok(p) => Some(p),
        Err(_) => Some(resolve(path.parent()?)?.join(path.file_name()?)),
    }
}

/// Let `who` pass through the folders above `path` that the caller owns, toward `path` only:
/// everything else in those folders is closed to it (see [`acl::pass_only`]). Entries that name an
/// agent or the agents' group already are someone's grant and are left as they are. Goes on past
/// a folder it couldn't change; the first error comes back at the end.
pub fn pass_through(path: &Path, who: Who) -> std::io::Result<()> {
    let agents_gid = crate::accounts::group(crate::accounts::AGENTS_GROUP).map(|(g, _)| g);
    let spare = |w: Who| match w {
        Who::Group(g) => Some(g) == agents_gid,
        Who::User(u) => crate::accounts::by_uid(u).is_some_and(|a| crate::accounts::is_agent(&a)),
    };
    let mut first_err = None;
    own_folders_above(path, &mut |folder, name| {
        if let Err(e) = acl::pass_only_node(folder, name, who, &spare) {
            first_err.get_or_insert(std::io::Error::new(e.kind(), format!("{}: {e}", folder.path().display())));
        }
    });
    first_err.map_or(Ok(()), Err)
}

/// Take `who` off the way to `path`: every entry for it on the folders of the caller's above
/// `path` and on their other entries (for an account that's going away).
pub fn forget_passing(path: &Path, who: Who) {
    // SAFETY: getuid.
    let mine = unsafe { libc::getuid() };
    own_folders_above(path, &mut |folder, toward| {
        let _ = folder.set(who, None, false);
        let _ = folder.each_child(&mut |e| {
            if let Entry::Node(n) = e
                && n.path().file_name() != Some(toward)
                && n.uid() == mine
            {
                let _ = n.set(who, None, false);
            }
        });
    });
}
