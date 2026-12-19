//! ctx-fence, the accounts tool, where a machine has it: then it, not ctx's own helper, starts
//! tabs as other accounts (see SPEC "Terminal, accounts, machine: three tools").

/// Whether this machine's accounts are kept by ctx-fence (its record names the machine's owner).
pub fn present() -> bool {
    ctx_fence::config::etc().join("machine.toml").is_file()
}
