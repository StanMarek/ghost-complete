//! PTY proxy event loop.
//!
//! Spawns the user's shell via `portable-pty`, multiplexes stdin/stdout with
//! `tokio::select!`, handles `SIGWINCH` resize, and intercepts keystrokes
//! for popup navigation.

mod background;
mod commands;
mod config_watch;
pub mod crash;
mod cwd_sync;
pub mod dynamic_result;
pub mod feedback;
mod ghost;
pub mod handler;
pub mod input;
mod passthrough;
mod preview;
mod proxy;
mod resize;
mod spawn;

pub use commands::parse_ignore_pattern;
pub use config_watch::icon_set;
pub use gc_overlay::parse_style;
pub use handler::parse_key_name;
pub use input::KeyEvent;
pub use proxy::run_proxy;
pub use spawn::exec_plain_shell;
