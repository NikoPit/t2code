//! Shared ACP process configuration and application harness adapter.

mod backend;
mod models;
mod process;
mod run;
mod transcript;

#[cfg(test)]
mod tests;

pub use process::AcpHarness;
