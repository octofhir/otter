//! What `process` reports about the running process and its host, read from
//! the operating system directly.
//!
//! # Contents
//! - [`parent_pid`] — the parent process id.
//! - [`resident_bytes`] — the process's resident set size now.
//! - [`available_memory`] — memory the host could hand out now.
//!
//! # Invariants
//! - Unix queries are lazy and never enumerate processes. Windows RSS uses
//!   the current process directly. Host metrics do not depend on a GC heap.
//! - A fact the platform cannot report is `None`; callers keep Node's
//!   documented fallbacks.
//!
//! # See also
//! - `super::process` — the `process` object these facts fill.
#![forbid(unsafe_code)]

/// The parent process id.
#[cfg(unix)]
#[must_use]
pub(crate) fn parent_pid() -> Option<u32> {
    rustix::process::getppid().map(|pid| pid.as_raw_nonzero().get() as u32)
}

#[cfg(not(unix))]
#[must_use]
pub(crate) fn parent_pid() -> Option<u32> {
    let mut system = sysinfo::System::new();
    let pid = sysinfo::get_current_pid().ok()?;
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
    system.process(pid)?.parent().map(|pid| pid.as_u32())
}

/// Current resident bytes, including memory outside the managed heap.
#[cfg(any(target_os = "macos", windows))]
pub(crate) fn resident_bytes() -> Option<u64> {
    Some(memory_stats::memory_stats()?.physical_mem as u64)
}

/// Read the resident column only. Missing procfs leaves this metric unavailable.
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) fn resident_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    pages.checked_mul(rustix::param::page_size() as u64)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn resident_bytes() -> Option<u64> {
    None
}

/// Cache the query description only. The free-page count changes on every read.
#[cfg(target_os = "macos")]
pub(crate) fn available_memory() -> Option<u64> {
    use std::sync::LazyLock;
    use sysctl::{Ctl, CtlType, CtlValue, Sysctl};
    static FREE_PAGES: LazyLock<Ctl> =
        LazyLock::new(|| Ctl::Name("vm.page_free_count".into(), CtlType::Uint, String::new()));
    let CtlValue::Uint(pages) = FREE_PAGES.value().ok()? else {
        return None;
    };
    u64::from(pages).checked_mul(rustix::param::page_size() as u64)
}

/// Memory the host could hand out now, in bytes: `MemAvailable`.
#[cfg(all(unix, not(target_os = "macos")))]
#[must_use]
pub(crate) fn available_memory() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = meminfo
        .lines()
        .find(|line| line.starts_with("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    kib.checked_mul(1024)
}

#[cfg(not(unix))]
#[must_use]
pub(crate) fn available_memory() -> Option<u64> {
    let mut system = sysinfo::System::new();
    system.refresh_memory();
    Some(system.available_memory())
}
