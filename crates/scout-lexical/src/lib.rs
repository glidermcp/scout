//! Scout lexical tier (B1): strict (exhaustive, disk-ground-truth) and fuzzy
//! (ranked, frecency-boosted via the embedded fff library) search.
//!
//! Contracts: docs/specs/design/scout-architecture.md — the completeness
//! contract, the disabled literal→fuzzy fallback, deterministic strict
//! ordering, and the fff dependency decision all live here.

pub mod engine;
pub mod initialism;
pub mod language;
pub mod strict;

pub use engine::{FuzzyContentHit, FuzzyFileHit, FuzzyPage, LexicalEngine};
pub use initialism::is_acronym_shaped;
pub use strict::{StrictCaps, StrictMatch, StrictMode, StrictOutcome, StrictQuery};
