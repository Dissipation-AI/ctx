//! The part of ctx-fence that talks to the OS about accounts: access lists ([`acl`]), and whether an
//! account is locked and what it runs ([`accounts`]).

pub mod accounts;
pub mod acl;
