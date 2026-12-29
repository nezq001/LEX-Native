#![forbid(unsafe_code)]

pub mod config;
pub mod tasks;

pub mod commands;
#[cfg(windows)]
pub mod journal;
