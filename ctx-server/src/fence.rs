//! ctx-fence, the accounts tool, where a machine has it: then it, not ctx's own helper, starts
//! tabs as other accounts (see SPEC "Terminal, accounts, machine: three tools").

/// Whether this machine's accounts are kept by ctx-fence (its record names the machine's owner).
pub fn present() -> bool {
    ctx_fence::config::etc().join("machine.toml").is_file()
}

/// Whether this server's account is a fenced agent or service, not a person: its tabs are
/// agents' tabs whoever opened them. Read once.
pub fn not_a_person() -> bool {
    static IT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *IT.get_or_init(|| {
        present()
            && ctx_fence::config::Desired::load(&ctx_fence::config::etc()).is_ok_and(|d| {
                d.accounts
                    .get(&ctx_fence::caller::login_name())
                    .is_some_and(|a| a.kind != ctx_fence::config::Kind::Human)
            })
    })
}

/// On Linux, a server whose account is a fenced agent or service puts itself inside that
/// account's fences before it runs anything, as the door would (SPEC, "The ctx server on
/// Linux"). Started through the door it is fenced already and this adds the same rules again;
/// started any other way (`su` to the account, say) it would otherwise run the account's
/// programs unfenced. A locked or inactive agent gets no server.
#[cfg(target_os = "linux")]
pub fn confine_server() -> Result<(), String> {
    if !present() {
        return Ok(());
    }
    let name = ctx_fence::caller::login_name();
    let d = ctx_fence::config::Desired::load(&ctx_fence::config::etc())
        .map_err(|e| format!("the record doesn't load: {e}"))?;
    match d.accounts.get(&name) {
        None => Ok(()),
        Some(a) if a.kind == ctx_fence::config::Kind::Human => Ok(()),
        Some(_) => {
            let (d, a) = ctx_fence::door::may_start(&name).map_err(|e| e.msg)?;
            ctx_fence::door::confine(&d, &a).map_err(|e| e.msg)
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn confine_server() -> Result<(), String> {
    Ok(())
}
