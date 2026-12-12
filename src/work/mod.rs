// Running many: background tasks, the worktrees they work in, the budget a
// group of them shares, and the log each one keeps of what it did. And a
// swarm: workers on many machines sharing tasks through a bucket.

pub mod bucket;
pub mod budget;
pub mod log;
pub mod swarm;
pub mod swarm_run;
pub mod task;
pub mod worktree;
