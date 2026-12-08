//! Built-in Avocet Model Context Protocol (MCP) server, `salsa`-backed virtual buffer
//! validator, guardrails (`W9001`, repeat escalation), and stdio / Streamable HTTP transports.

pub mod db;
pub mod guardrails;
mod hal_profile;
pub mod http;
pub mod patch;
pub mod server;

pub use http::HttpServerHandle;
pub use server::{
    COMPACT_SPEC_URI, LIVE_DIAGNOSTICS_URI, MCP_PROTOCOL_VERSION, McpServer, PROJECT_API_INDEX_URI,
};

/// Embedded single source of truth compact specification (`avocet://spec/compact`).
pub const COMPACT_SPEC: &str = include_str!("../../../docs/spec/avocet-spec.md");
