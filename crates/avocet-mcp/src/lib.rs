//! Built-in Avocet Model Context Protocol (MCP) server.
//!
//! Planned for Week 4: stdio transport, virtual buffer validation, and embedded spec resource.

/// Embedded single source of truth compact specification (`avocet://spec/compact`).
pub const COMPACT_SPEC: &str = include_str!("../../../docs/spec/avocet-spec.md");
