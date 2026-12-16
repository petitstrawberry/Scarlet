//! Linux cgroup mounts without the scheduler component.
//!
//! cgroups present resource groups, which only exist with more than one task.
//! Without them the file system types are unknown, as on a Linux kernel built
//! without cgroup support.

use super::errno;
use crate::task::Task;

pub(crate) fn mount(_task: &Task, _path: &str, _flags: usize, _options: &str) -> Result<(), usize> {
    Err(errno::ENODEV)
}
