//! Process adapters: run pipeline steps as host processes (spec 08, #98).

pub mod host_runner;

pub use host_runner::HostProcessRunner;
