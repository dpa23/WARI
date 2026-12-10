//! Fontanería MCP de WARI: servidor JSON-RPC 2.0 sobre TCP local (`server`) y
//! puente stdio↔TCP que se pasa a los agentes hijos (`bridge`, `wari mcp`).

pub mod bridge;
pub mod server;

pub use server::{Progress, Server, ToolDef, ToolOutput, Tools};

/// Variable de entorno con la dirección `127.0.0.1:puerto` del servidor MCP.
pub const ADDR_ENV: &str = "WARI_MCP_ADDR";

/// Variable de entorno con el token que identifica al agente hijo.
pub const TOKEN_ENV: &str = "WARI_MCP_TOKEN";
