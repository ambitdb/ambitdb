//! AmbitDB: a small, fast database that answers "who can reach what" in an access graph,
//! today or on any past date.
//!
//! The pieces:
//! - [`graph`] loads things (nodes) and connections (edges) and packs them for fast walking.
//! - [`rules`] describes which chains of connections count as access.
//! - [`walk`] follows those chains from a starting point.
//! - [`time`] turns dates into day numbers so "was this connection alive?" is one comparison.

pub mod auth;
pub mod batch;
pub mod col;
pub mod diff;
pub mod format;
pub mod generate;
pub mod graph;
pub mod hash;
pub mod log;
pub mod output;
pub mod query;
pub mod rules;
pub mod server;
pub mod time;
pub mod tls;
pub mod walk;
pub mod wire;
