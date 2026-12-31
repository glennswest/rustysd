//! The targets that every system has, and the units that apply tmpfiles.d. Files of the same name come before these,
//! so a system without any unit file still boots to its console.

macro_rules! units {
    ($($name:literal),* $(,)?) => {
        &[$(($name, include_str!(concat!("../units/", $name)))),*]
    };
}

const UNITS: &[(&str, &str)] = units![
    "basic.target",
    "cloud-config.target",
    "cloud-init.target",
    "emergency.target",
    "getty-pre.target",
    "getty.target",
    "graphical.target",
    "local-fs-pre.target",
    "local-fs.target",
    "multi-user.target",
    "network-online.target",
    "network-pre.target",
    "network.target",
    "nss-lookup.target",
    "nss-user-lookup.target",
    "paths.target",
    "remote-fs-pre.target",
    "remote-fs.target",
    "rescue.target",
    "shutdown.target",
    "slices.target",
    "sockets.target",
    "swap.target",
    "sysinit.target",
    "systemd-tmpfiles-clean.service",
    "systemd-tmpfiles-clean.timer",
    "systemd-tmpfiles-setup.service",
    "time-set.target",
    "time-sync.target",
    "timers.target",
];

pub const DEFAULT_TARGET: &str = "multi-user.target";

/// Where a built-in unit says that it comes from.
pub const PATH: &str = "(built in)";

pub fn text(name: &str) -> Option<&'static str> {
    UNITS
        .iter()
        .find(|(known, _)| *known == name)
        .map(|(_, text)| *text)
}

pub fn alias(name: &str) -> Option<&'static str> {
    Some(match name {
        "default.target" | "runlevel2.target" | "runlevel3.target" | "runlevel4.target" => {
            DEFAULT_TARGET
        }
        "runlevel1.target" => "rescue.target",
        "runlevel5.target" => "graphical.target",
        _ => return None,
    })
}

pub fn names() -> impl Iterator<Item = &'static str> {
    UNITS.iter().map(|(name, _)| *name)
}
