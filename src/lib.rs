//! A service manager that reads systemd unit files, with its `systemctl`,
//! `journalctl`, `systemd-tmpfiles` and `systemd-analyze`. See docs/design.md.

// A service manager that panics takes the system with it.
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::indexing_slicing,
        clippy::string_slice
    )
)]
// The types of libc differ between glibc, where the tests run, and musl.
#![allow(clippy::unnecessary_cast)]

pub mod analyze;
pub mod boot_status;
pub mod builtin;
pub mod calendar;
pub mod caps;
pub mod cgroup;
pub mod client;
pub mod clock;
pub mod conditions;
pub mod config;
pub mod control;
pub mod exec;
pub mod forward;
pub mod ini;
pub mod install;
pub mod journal;
pub mod journalctl;
pub mod kmsg;
pub mod manager;
pub mod names;
pub mod power;
pub mod server;
pub mod service;
pub mod sockets;
pub mod specifiers;
pub mod sys;
pub mod syslog;
pub mod systemctl;
pub mod timers;
pub mod timespan;
pub mod tmpfiles;
pub mod unitfile;
pub mod users;
pub mod words;
