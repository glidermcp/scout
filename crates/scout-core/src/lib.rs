//! Scout workspace core.
//!
//! Everything scout knows about a workspace that is not search itself:
//! where the root is, which files belong to the workspace (ignore rules),
//! how scout keeps its own state out of `git status` (self-exclusion),
//! where scout state lives on disk, and how disk changes reach the index
//! (watcher + freshness gate).
//!
//! Contracts: `docs/specs/design/scout-architecture.md` (invariants 1, 6).

pub mod config;
pub mod gate;
pub mod git_config;
pub mod git_exclude;
pub mod ignore_rules;
pub mod model;
pub mod paths;
pub mod pool;
pub mod root;
pub mod scan;
pub mod storage;
pub mod watcher;
