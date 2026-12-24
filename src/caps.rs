//! Capabilities by name, and setting them.

use std::io;

const NAMES: [&str; 41] = [
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_DAC_READ_SEARCH",
    "CAP_FOWNER",
    "CAP_FSETID",
    "CAP_KILL",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETPCAP",
    "CAP_LINUX_IMMUTABLE",
    "CAP_NET_BIND_SERVICE",
    "CAP_NET_BROADCAST",
    "CAP_NET_ADMIN",
    "CAP_NET_RAW",
    "CAP_IPC_LOCK",
    "CAP_IPC_OWNER",
    "CAP_SYS_MODULE",
    "CAP_SYS_RAWIO",
    "CAP_SYS_CHROOT",
    "CAP_SYS_PTRACE",
    "CAP_SYS_PACCT",
    "CAP_SYS_ADMIN",
    "CAP_SYS_BOOT",
    "CAP_SYS_NICE",
    "CAP_SYS_RESOURCE",
    "CAP_SYS_TIME",
    "CAP_SYS_TTY_CONFIG",
    "CAP_MKNOD",
    "CAP_LEASE",
    "CAP_AUDIT_WRITE",
    "CAP_AUDIT_CONTROL",
    "CAP_SETFCAP",
    "CAP_MAC_OVERRIDE",
    "CAP_MAC_ADMIN",
    "CAP_SYSLOG",
    "CAP_WAKE_ALARM",
    "CAP_BLOCK_SUSPEND",
    "CAP_AUDIT_READ",
    "CAP_PERFMON",
    "CAP_BPF",
    "CAP_CHECKPOINT_RESTORE",
];

/// The bit of a capability.
pub fn bit(name: &str) -> Option<u64> {
    NAMES
        .iter()
        .position(|known| known.eq_ignore_ascii_case(name))
        .map(|index| 1 << index)
}

#[repr(C)]
struct Header {
    version: u32,
    pid: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Data {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

const VERSION_3: u32 = 0x2008_0522;

fn get() -> io::Result<[Data; 2]> {
    let mut header = Header {
        version: VERSION_3,
        pid: 0,
    };
    let mut data = [Data::default(); 2];
    let done = unsafe { libc::syscall(libc::SYS_capget, &mut header, data.as_mut_ptr()) };
    if done == 0 {
        Ok(data)
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether this process has the capability in effect.
pub fn have(bit: u64) -> bool {
    get().is_ok_and(|[low, high]| {
        (u64::from(low.effective) | u64::from(high.effective) << 32) & bit != 0
    })
}

/// Take what is not in `keep` from what this process and its children can get.
pub fn limit(keep: u64) -> io::Result<()> {
    for number in 0..64 {
        if keep & (1 << number) == 0 {
            // EINVAL: the kernel has no capability of this number.
            match crate::sys::prctl(libc::PR_CAPBSET_DROP, number, 0) {
                Err(error) if error.raw_os_error() != Some(libc::EINVAL) => return Err(error),
                _ => {}
            }
        }
    }
    Ok(())
}

/// Keep the permitted capabilities over a change of the user.
pub fn keep_over_setuid() -> io::Result<()> {
    crate::sys::prctl(libc::PR_SET_KEEPCAPS, 1, 0)
}

/// Give the program that is started now these capabilities, whoever runs it.
pub fn set_ambient(wanted: u64) -> io::Result<()> {
    let header = Header {
        version: VERSION_3,
        pid: 0,
    };
    let mut data = get()?;
    let halves = [wanted as u32, (wanted >> 32) as u32];
    for (each, bits) in data.iter_mut().zip(halves) {
        each.inheritable |= bits;
        each.permitted |= bits;
        each.effective |= bits;
    }
    if unsafe { libc::syscall(libc::SYS_capset, &header, data.as_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for number in (0..64).filter(|number| wanted & (1 << number) != 0) {
        crate::sys::prctl(
            libc::PR_CAP_AMBIENT,
            libc::PR_CAP_AMBIENT_RAISE as u64,
            number,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_have_the_kernels_numbers() {
        assert_eq!(bit("CAP_CHOWN"), Some(1));
        assert_eq!(bit("cap_net_bind_service"), Some(1 << 10));
        assert_eq!(bit("CAP_SYS_ADMIN"), Some(1 << 21));
        assert_eq!(bit("CAP_CHECKPOINT_RESTORE"), Some(1 << 40));
        assert_eq!(bit("CAP_NOPE"), None);
    }
}
