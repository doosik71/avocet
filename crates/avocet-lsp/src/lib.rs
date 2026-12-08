//! Avocet Language Server Protocol (LSP 3.17) server sharing `salsa` incremental queries
//! with `avocet-mcp` and `avocet-cli`.

pub mod features;
pub mod protocol;
pub mod server;

pub use protocol::{LspPosition, LspRange, path_to_uri, read_lsp_message, write_lsp_message};
pub use server::LspServer;
