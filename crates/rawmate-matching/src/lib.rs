//! Compatibility facade for `rawmate-matching`.
//!
//! The matching implementation lives in [`rawmate_directory::matching`] so the
//! directory crate can expose ranking on [`rawmate_directory::DirectoryIndex`]
//! without creating a dependency cycle (`rawmate-matching` already depends on
//! `rawmate-directory`, so the reverse dependency is impossible in Cargo).
//!
//! Every public item is re-exported unchanged — [`MatchCriteria`],
//! [`MatchResult`], [`ScoreWeights`], [`CriterionResult`], [`rank`],
//! [`rank_all`], [`rank_index`], [`rank_semantic`], [`parse_criteria_json`]
//! and the rest — so existing imports and call sites keep compiling against
//! this crate. The unit tests moved with the implementation and now run under
//! `rawmate-directory`.

pub use rawmate_directory::matching::*;
