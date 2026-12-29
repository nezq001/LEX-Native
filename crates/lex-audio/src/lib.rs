#![cfg(windows)]
#![deny(unsafe_op_in_unsafe_fn)]

pub mod asr;
pub mod device;
pub mod parakeet;
pub mod speech;
pub mod tts;
mod vosk;

pub use vosk::{run_worker as run_vosk_worker, Vosk, WordTiming};
pub type AudioResult<T> = Result<T, Box<dyn std::error::Error>>;
