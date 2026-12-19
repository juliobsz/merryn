//! The headless workbench's REST API and MCP transports as a library, so the
//! desktop app can serve its open project in-process. The `workbench-server`
//! binary is a thin command line around [`api::serve`] and [`mcp::stdio`].

pub mod api;
pub mod mcp;

use std::net::SocketAddr;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Largest accepted request body (REST and MCP).
pub const MAX_REQUEST: usize = 1024 * 1024;

/// Refuses a non-loopback bind unless remote access was allowed explicitly.
pub fn check_bind(addr: SocketAddr, remote: bool) -> Result<()> {
    if !addr.ip().is_loopback() && !remote {
        return Err(format!("refusing {addr} without --allow-remote").into());
    }
    Ok(())
}

/// A fresh random 256-bit bearer token, hex encoded.
pub fn new_token() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}
