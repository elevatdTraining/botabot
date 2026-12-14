//! ms-broker: links each person's Microsoft mailbox once, and answers the `mail` gateway's
//! ext_authz with that person's token for the mail app. See `README.md`.

pub mod entra;
pub mod identity;
pub mod store;

#[cfg(test)]
pub(crate) mod testutil;
