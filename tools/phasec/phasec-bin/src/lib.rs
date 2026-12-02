//! Phase C corpus runner (Zero-Compromise 120b, 5-chunk merged
//! records — see `~/workspace/your_files/batch-inference-10k-plan.md`).
//!
//! Piece A (this crate's current state): shared contracts, budget
//! guard, shard planner, storage abstraction, shard manifests, and
//! the `plan` / `guard-report` CLI subcommands. Piece B implements
//! `records`, `parse`, `apply`, and `reconcile` against the
//! contracts defined in [`contracts`]; integration wires the
//! remaining CLI subcommands.

pub mod apply;
pub mod contracts;
pub mod dryrun;
pub mod guard;
pub mod manifest;
pub mod parse;
pub mod planner;
pub mod reconcile;
pub mod records;
pub mod store;
