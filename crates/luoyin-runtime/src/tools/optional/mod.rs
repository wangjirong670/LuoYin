//! Optional userspace-assembled tools stripped out of the mandatory kernel toolset.
//!
//! Downstream distributions may opt in by explicitly calling `ToolRegistry::register(...)`.

pub mod plugin_author;

pub use plugin_author::PluginAuthorTool;
