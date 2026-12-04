use std::path::PathBuf;

pub const IMAGES: &str = "/var/lib/cell/images";
pub const CELLS: &str = "/var/lib/cell/cells";
pub const SKEL_ETC: &str = "/var/lib/cell/base/skel-etc";
pub const RUN: &str = "/run/cell";
pub const CGROUP_PARENT: &str = "/sys/fs/cgroup/cell";

/// First host UID/GID of the cell user range.
pub const ID_BASE: u32 = 1_000_000;
/// Length of the mapped range.
pub const ID_RANGE: u32 = 65_536;

pub fn cell_dir(name: &str) -> PathBuf {
    PathBuf::from(CELLS).join(name)
}

pub fn run_dir(name: &str) -> PathBuf {
    PathBuf::from(RUN).join(name)
}

pub fn cgroup_dir(name: &str) -> PathBuf {
    PathBuf::from(CGROUP_PARENT).join(name)
}
