//! Built-in Avocet Model Context Protocol (MCP) server and `salsa`-backed virtual buffer validator.

pub mod db;
pub mod patch;
pub mod server;

pub use server::{COMPACT_SPEC_URI, MCP_PROTOCOL_VERSION, McpServer};

/// Embedded single source of truth compact specification (`avocet://spec/compact`).
pub const COMPACT_SPEC: &str = include_str!("../../../docs/spec/avocet-spec.md");
