//! Git operations
//!
//! [`workspace::FsWorkspaceInspector`] computes the source identity of a
//! local run (spec 08, #100).

// TODO: Implement Git operations using git2
// Note: git2 0.21 has no default transport features; enable "https" (and "ssh"
// if needed) when clone/fetch is implemented.

pub mod workspace;

pub use workspace::FsWorkspaceInspector;
