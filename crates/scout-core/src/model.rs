//! Locating and validating the on-disk embedding model for the semantic tier.
//!
//! These are the model-*location* primitives — where a config's model lives, and
//! whether its files are present — deliberately kept apart from the embedder that
//! loads the model (`scout-retrieval`) and the provisioner that downloads it
//! (`scout-provision`). Both of those need to answer "where is it / is it there?"
//! without depending on each other: the semantic tier must stay network-free, and
//! the download crate must stay embedder-free (no candle). Owning these three here,
//! in the base crate next to `SemanticConfig`, is what lets both hold that line.

use crate::config::SemanticConfig;
use std::path::{Path, PathBuf};

/// The three files the semantic embedder loads. Public because provisioning (which
/// lives in the server layer, where the HTTP client is) must land exactly these.
pub const MODEL_FILES: [&str; 3] = ["config.json", "tokenizer.json", "model.safetensors"];

/// Where this config's model lives: an explicit `semantic.model-path`, else the
/// shared per-user `~/.glidermcp/models/<model>` cache. `None` only when there is
/// no home directory and no explicit path.
///
/// Public so the provisioner can compute the destination without loading the
/// model (which would mmap ~90 MB just to answer "is it there?").
pub fn resolve_model_dir(cfg: &SemanticConfig) -> Option<PathBuf> {
    if let Some(p) = &cfg.model_path {
        return Some(p.clone());
    }
    dirs::home_dir().map(|h| h.join(".glidermcp").join("models").join(&cfg.model))
}

/// Whether `dir` holds a complete model. This is the gate provisioning must
/// satisfy, and the reason a download stages every file elsewhere and only moves
/// them in once all have verified: a half-populated dir must never look ready.
pub fn model_files_present(dir: &Path) -> bool {
    MODEL_FILES.iter().all(|f| dir.join(f).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_explicit_model_path_wins_over_the_shared_cache() {
        let explicit = PathBuf::from("/models/here");
        let cfg = SemanticConfig {
            model_path: Some(explicit.clone()),
            ..Default::default()
        };
        assert_eq!(resolve_model_dir(&cfg), Some(explicit));
    }

    #[test]
    fn no_explicit_path_falls_back_to_the_per_user_model_cache() {
        let cfg = SemanticConfig {
            model_path: None,
            model: "arctic".to_string(),
            ..Default::default()
        };
        // `None` only when there is no home directory; where one resolves, the
        // path is the shared `~/.glidermcp/models/<model>` cache for this name.
        if let Some(dir) = resolve_model_dir(&cfg) {
            assert!(
                dir.ends_with(Path::new(".glidermcp").join("models").join("arctic")),
                "resolved to the shared cache for the model name: {}",
                dir.display()
            );
        }
    }

    #[test]
    fn model_files_present_requires_all_three_files() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(
            !model_files_present(tmp.path()),
            "an empty dir is not present"
        );
        for f in MODEL_FILES {
            std::fs::write(tmp.path().join(f), b"x").unwrap();
        }
        assert!(model_files_present(tmp.path()), "all three files present");
    }
}
