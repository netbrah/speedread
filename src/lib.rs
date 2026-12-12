//! speedread: token-efficient code search and navigation for AI coding
//! agents — an MCP server and CLI, tuned for macOS on Apple Silicon.

pub mod block;
pub mod context;
pub mod descriptions;
pub mod diff;
pub mod engine;
pub mod flow;
pub mod imports;
pub mod json;
pub mod lang;
pub mod macos;
pub mod map;
pub mod outline;
pub mod read;
pub mod render;
pub mod resolve_local;
pub mod search;
pub mod server;
pub mod source;
pub mod structural;
pub mod structured;
pub mod tokens;
pub mod trace;
pub mod transport;
pub mod util;
pub mod walk;
pub mod workspace;
