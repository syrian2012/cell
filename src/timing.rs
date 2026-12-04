/// Monotonic clock in microseconds. CLOCK_MONOTONIC is system-wide, so values
/// taken in different processes (P, A, B) are directly comparable.
pub fn now_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid pointer to a timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1_000
}

/// Phase names, in the order they occur during startup.
pub const PHASES: [&str; 13] = [
    "t_parse",
    "t_cgroup",
    "t_fork_A",
    "t_unshare",
    "t_link_create",
    "t_net_config",
    "t_nft",
    "t_rootfs",
    "t_fork_B",
    "t_pivot",
    "t_userns",
    "t_exec_init",
    "t_total_runtime",
];

pub fn print(name: &str, values: &[(String, u64)]) {
    let line: Vec<String> = values.iter().map(|(k, v)| format!("{k}={v}")).collect();
    println!("{name} timing(us): {}", line.join(" "));
}
