//! Templates: the folder a new agent's home starts as (ctx-os SPEC, "Templates: an agent starts
//! with its keys and programs"). Whoever asks for the agent reads the folder with its own rights
//! and sends it as a tar; the helper unpacks it as the new account, inside its fences, into its
//! home. Root neither reads the folder nor writes from it, so nothing in it (a link, a name with
//! `..`, a file the asker can't read) reaches further than the asker or the new account could.
//!
//! On the wire the tar comes in chunks (a decimal length and `\n`, then that many bytes), ended by
//! an empty one: a folder that couldn't be read to its end is told apart from a short one.

use crate::config::{Account, Desired};
use crate::sys::{self, Observe};
use std::io::{BufRead, BufReader, BufWriter, Error, Read, Write};
use std::path::Path;

/// In a sentence sent to the helper, the folder's place: its content follows the sentence.
pub const STREAMED: &str = "-";

const CHUNK: usize = 64 * 1024;

/// Send `folder` to `to`, as whoever runs this.
pub fn send(folder: &Path, to: impl Write) -> std::io::Result<()> {
    if !std::fs::symlink_metadata(folder)?.is_dir() {
        return Err(Error::other(format!("{} isn't a folder", folder.display())));
    }
    let mut tar = tar::Builder::new(BufWriter::with_capacity(CHUNK, Chunks(to)));
    tar.follow_symlinks(false);
    add(&mut tar, folder, Path::new(""))?;
    let mut to = tar.into_inner()?.into_inner().map_err(|e| e.into_error())?.0;
    to.write_all(b"0\n")?;
    to.flush()
}

fn add<W: Write>(tar: &mut tar::Builder<W>, folder: &Path, at: &Path) -> std::io::Result<()> {
    let named = |p: &Path, e: Error| Error::new(e.kind(), format!("{}: {e}", p.display()));
    let inside = folder.join(at);
    let mut names: Vec<_> = std::fs::read_dir(&inside)
        .and_then(|d| d.map(|e| e.map(|e| e.file_name())).collect::<std::io::Result<_>>())
        .map_err(|e| named(&inside, e))?;
    names.sort();
    for name in names {
        let (path, at) = (inside.join(&name), at.join(&name));
        let kind = std::fs::symlink_metadata(&path).map_err(|e| named(&path, e))?.file_type();
        if !(kind.is_file() || kind.is_dir() || kind.is_symlink()) {
            continue; // a device, socket or pipe
        }
        tar.append_path_with_name(&path, &at).map_err(|e| named(&path, e))?;
        if kind.is_dir() {
            add(tar, folder, &at)?;
        }
    }
    Ok(())
}

struct Chunks<W>(W);

impl<W: Write> Write for Chunks<W> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        // An empty chunk is the end.
        if !b.is_empty() {
            writeln!(self.0, "{}", b.len())?;
            self.0.write_all(b)?;
        }
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// Reads what [`Chunks`] wrote; an end without the empty chunk is an error.
struct Dechunk<R> {
    from: R,
    left: usize,
    ended: bool,
}

impl<R: BufRead> Read for Dechunk<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.ended || buf.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            let mut head = Vec::new();
            (&mut self.from).take(20).read_until(b'\n', &mut head)?;
            self.left = std::str::from_utf8(&head)
                .ok()
                .and_then(|h| h.strip_suffix('\n')?.parse().ok())
                .ok_or_else(|| Error::other("the template stopped before its end"))?;
            if self.left == 0 {
                self.ended = true;
                return Ok(0);
            }
        }
        let most = buf.len().min(self.left);
        let n = self.from.read(&mut buf[..most])?;
        if n == 0 {
            return Err(Error::other("the template stopped before its end"));
        }
        self.left -= n;
        Ok(n)
    }
}

/// Unpack what [`send`] sent into `home`: folders, files and links, without setuid, setgid or
/// sticky bits; devices, sockets and pipes are left out. Runs as the home's owner.
fn unpack(from: impl Read, home: &Path) -> std::io::Result<()> {
    let mut stream = Dechunk { from: BufReader::with_capacity(CHUNK, from), left: 0, ended: false };
    let mut tar = tar::Archive::new(&mut stream);
    // A folder's own mode comes last: it may keep its owner from writing in it.
    let mut folders = Vec::new();
    for entry in tar.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        if !path.components().any(|c| matches!(c, std::path::Component::Normal(_))) {
            continue; // the home itself
        }
        let at = |e: Error| Error::new(e.kind(), format!("{}: {e}", path.display()));
        entry.set_preserve_mtime(true);
        entry.set_unpack_xattrs(false);
        match entry.header().entry_type() {
            tar::EntryType::Directory => folders.push(entry),
            tar::EntryType::Regular
            | tar::EntryType::Continuous
            | tar::EntryType::GNUSparse
            | tar::EntryType::Symlink
            | tar::EntryType::Link
                if !entry.unpack_in(home).map_err(at)? =>
            {
                return Err(Error::other(format!("{} isn't a path in a home", path.display())));
            }
            _ => {}
        }
    }
    for mut f in folders.into_iter().rev() {
        f.unpack_in(home)?;
    }
    // To the end mark: the archive says where it ends itself, and the sender may have stopped there.
    std::io::copy(&mut stream, &mut std::io::sink())?;
    if stream.ended { Ok(()) } else { Err(Error::other("the template stopped before its end")) }
}

/// Fill `a`'s new home from the template on `from`, in a child that has become `a`, fenced as at a
/// login. Its disk quota holds, since every byte is written as `a`.
pub fn fill(d: &Desired, a: &Account, from: std::fs::File) -> Result<(), String> {
    let user = sys::Machine.user(&a.name).ok_or_else(|| format!("{} has no account", a.name))?;
    let (mut why, mut say) = std::io::pipe().map_err(|e| e.to_string())?;
    // SAFETY: fork in a single-threaded process; the child leaves with _exit.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(Error::last_os_error().to_string());
    }
    if pid == 0 {
        drop(why);
        let done = crate::start::become_account(d, a, &user)
            .and_then(|()| crate::door::confine(d, a).map_err(|f| f.msg))
            .and_then(|()| unpack(from, &user.home).map_err(|e| e.to_string()));
        let code = match done {
            Ok(()) => 0,
            Err(m) => {
                let _ = say.write_all(m.as_bytes());
                1
            }
        };
        // SAFETY: leave without running the parent's destructors.
        unsafe { libc::_exit(code) };
    }
    drop(say);
    drop(from);
    let mut message = String::new();
    let _ = why.read_to_string(&mut message);
    match crate::start::wait_for(pid) {
        0 => Ok(()),
        _ if message.is_empty() => Err("unpacking was stopped".into()),
        _ => Err(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("ctx-template-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn mode(p: &Path, m: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    }

    #[test]
    fn a_folder_arrives_as_it_is() {
        let (from, to) = (dir("from"), dir("to"));
        std::fs::create_dir_all(from.join(".local/bin")).unwrap();
        std::fs::write(from.join(".env"), "KEY=1\n").unwrap();
        std::fs::write(from.join(".local/bin/tool"), vec![7u8; 200_000]).unwrap();
        mode(&from.join(".env"), 0o600);
        mode(&from.join(".local/bin/tool"), 0o4755);
        symlink("/etc/shadow", from.join("link")).unwrap();
        std::fs::create_dir(from.join("closed")).unwrap();
        std::fs::write(from.join("closed/f"), "x").unwrap();
        mode(&from.join("closed"), 0o500);
        // Nothing of this kind arrives, and it stops nothing.
        std::os::unix::net::UnixListener::bind(from.join("socket")).unwrap();
        // What's there already (from /etc/skel) is replaced.
        std::fs::write(to.join(".env"), "old").unwrap();
        let mut wire = Vec::new();
        send(&from, &mut wire).unwrap();
        unpack(&wire[..], &to).unwrap();
        let m = |p: &str| std::fs::symlink_metadata(to.join(p)).unwrap();
        assert_eq!(std::fs::read_to_string(to.join(".env")).unwrap(), "KEY=1\n");
        assert_eq!((m(".env").mode() & 0o7777, m(".local/bin/tool").mode() & 0o7777), (0o600, 0o755), "no setuid");
        assert_eq!((m(".local/bin/tool").len(), m("closed").mode() & 0o7777), (200_000, 0o500));
        assert!(!to.join("socket").exists());
        // A link stays a link: nothing was read through it.
        assert_eq!(std::fs::read_link(to.join("link")).unwrap(), Path::new("/etc/shadow"));
        // Cut anywhere, even where the tar would seem whole: refused.
        for cut in [wire.len() - 2, wire.len() - 1, wire.len() / 2, 0] {
            assert!(unpack(&wire[..cut], &dir("cut")).is_err(), "{cut}");
        }
        mode(&from.join("closed"), 0o700);
        mode(&to.join("closed"), 0o700);
    }

    #[test]
    fn a_file_that_cant_be_read_stops_the_sending() {
        // SAFETY: geteuid. Root reads everything.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let from = dir("unread");
        std::fs::write(from.join("secret"), "x").unwrap();
        mode(&from.join("secret"), 0);
        let mut wire = Vec::new();
        assert!(send(&from, &mut wire).unwrap_err().to_string().contains("secret"));
        assert!(unpack(&wire[..], &dir("unread-to")).is_err());
    }

    /// A tar made by hand, as someone talking to the helper without ctx-fence could send.
    fn by_hand(add: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        add(&mut b);
        let body = b.into_inner().unwrap();
        let mut wire = format!("{}\n", body.len()).into_bytes();
        wire.extend(body);
        wire.extend(b"0\n");
        wire
    }

    #[test]
    fn nothing_lands_outside_the_home() {
        let (to, outside) = (dir("in"), dir("outside"));
        let entry = |kind: tar::EntryType, name: &str, link: Option<&Path>, body: &[u8]| {
            let mut h = tar::Header::new_gnu();
            // Written raw: the builder refuses `..` itself.
            h.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            h.set_entry_type(kind);
            h.set_mode(0o644);
            h.set_size(body.len() as u64);
            if let Some(l) = link {
                h.set_link_name(l).unwrap();
            }
            h.set_cksum();
            (h, body.to_vec())
        };
        use tar::EntryType as T;
        let through = |entries: Vec<(tar::Header, Vec<u8>)>| {
            unpack(&by_hand(|b| entries.iter().for_each(|(h, body)| b.append(h, &body[..]).unwrap()))[..], &to)
        };
        // Through a link planted first, by `..`, and by a hard link to something outside.
        let _ =
            through(vec![entry(T::Symlink, "out", Some(&outside), b""), entry(T::Regular, "out/planted", None, b"x")]);
        let _ = through(vec![entry(T::Regular, "../planted", None, b"x")]);
        std::fs::write(outside.join("theirs"), "secret").unwrap();
        let _ = through(vec![entry(T::Link, "hard", Some(&outside.join("theirs")), b"")]);
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1, "something was planted");
        assert!(!to.parent().unwrap().join("planted").exists());
        assert!(std::fs::read_to_string(to.join("hard")).is_err());
        // A device and a pipe are left out, and what comes after them arrives.
        through(vec![
            entry(T::Char, "device", None, b""),
            entry(T::Fifo, "pipe", None, b""),
            entry(T::Regular, "after", None, b"x"),
        ])
        .unwrap();
        assert!(!to.join("device").exists() && !to.join("pipe").exists() && to.join("after").exists());
    }
}
