//! Shared project tools for trusted local API clients, MCP and interactive chat.
//! Provider credentials are borrowed only when making a request.

mod chat;
mod provider;
mod tools;

pub use chat::{Assistant, PendingApproval, Turn};
pub use provider::{Protocol, Provider};
pub use tools::{Permission, Policy, Tools, definitions};

/// Create an API credential file with the same restrictive permissions as a
/// project, including its Windows owner-only ACL. Never replace an existing file.
pub fn create_token_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    crate::project::create_private_new(path)
}
