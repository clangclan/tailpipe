//! Tailpipe: fast bulk file transfer between machines on a Tailscale tailnet.
//!
//! The wire protocol is TSFT (Tailscale Fast Transfer). Every machine can serve (Windows
//! service or `tailpipe-cli serve`) and transfer (`tailpipe-cli push` / `pull`, or the GUI).
//! See `docs/design.md` for how this implementation maps to the protocol specification in
//! `tailscale.md`.

pub mod abort;
#[cfg(windows)]
pub mod acl;
pub mod auth;
pub mod bench;
pub mod client;
pub mod compress;
pub mod config;
pub mod conflict;
pub mod conns;
pub mod control;
pub mod devices;
pub mod dirsize;
#[cfg(windows)]
pub mod elevate;
pub mod fsio;
#[cfg(any(windows, target_os = "macos"))]
pub mod gui;
#[cfg(windows)]
pub mod install;
pub mod logger;
pub mod manifest;
pub mod net;
pub mod pathutil;
pub mod pool;
pub mod proto;
pub mod rangeset;
pub mod receiver;
pub mod records;
pub mod sender;
pub mod server;
#[cfg(windows)]
pub mod service;
pub mod session;
pub mod tcpinfo;
pub mod telemetry;
pub mod tune;
pub mod update;
