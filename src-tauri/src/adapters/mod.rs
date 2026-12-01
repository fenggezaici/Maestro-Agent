//! Adapter layer: everything that touches the outside world (SQLite, the
//! filesystem, MCP child processes, LLM HTTP transports).
pub mod agents;
pub mod commands;
pub mod credentials;
pub mod db;
pub mod exec;
pub mod fs;
pub mod git;
pub mod jira;
pub mod llm;
pub mod mcp;
pub mod outline;
pub mod media;
pub mod memory;
pub mod plugins;
pub mod repo_map;
pub mod search;
pub mod skills;
pub mod trello;
pub mod web;
