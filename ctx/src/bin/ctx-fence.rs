//! Not installed anywhere, and to be deleted once every Mac has updated past 2026-12-30: until
//! then, `ctx update` from an older ctx gathers a program of this name from ctx's build and stops
//! without one. The new ctx it hands over to fetches the real thing (`update/install.rs`, `start`).

fn main() {
    eprintln!("ctx-fence is now the program fence, in a repository of its own.");
    std::process::exit(1);
}
