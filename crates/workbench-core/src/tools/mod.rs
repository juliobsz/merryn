//! Offline and active testing tools. Each module is owned by one workstream
//! in `docs/roadmap.md`; tools that send traffic depend only on
//! [`crate::net::RequestSender`].

pub mod active;
pub mod apidoc;
pub mod authz;
pub mod codec;
pub mod convert;
pub mod cookies;
pub mod curl;
pub mod diff;
pub mod discovery;
pub mod env;
pub mod files;
pub mod findings;
pub mod fuzz;
pub mod graphql;
pub mod inspector;
pub mod jwt;
pub mod minimizer;
pub mod passive;
pub mod poc;
pub mod query;
pub mod sequencer;
