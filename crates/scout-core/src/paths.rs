//! Path normalization and `pathStyle` formatting.
//!
//! Contract (scout-architecture.md, `find` schema path rule): output paths
//! always use forward slashes, on every platform, in both styles. Inputs
//! accept `/` or `\`; prefix matching is case-insensitive on Windows.

use std::path::Path;

/// Output path style. Scout defaults to `Relative` (the product FR requires
/// workspace-relative results) — a documented deviation from glider's
/// absolute default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PathStyle {
    #[default]
    Relative,
    Absolute,
}

impl PathStyle {
    /// Parse a `pathStyle` input value. Unknown or absent values fall back
    /// to the default (`relative`).
    pub fn parse(value: Option<&str>) -> Self {
        match value {
            Some(v) if v.eq_ignore_ascii_case("absolute") => PathStyle::Absolute,
            _ => PathStyle::Relative,
        }
    }
}

/// Normalize any path string to forward slashes.
pub fn normalize_slashes(path: &str) -> String {
    path.replace('\\', "/")
}

/// Convert an absolute path under `root` to a workspace-relative,
/// forward-slash string. Returns `None` when `path` is not under `root`.
pub fn to_workspace_relative(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let s = rel.to_string_lossy();
    Some(normalize_slashes(&s))
}

/// Format a workspace-relative path for output in the requested style.
/// The relative form is returned as-is (already forward-slash); the absolute
/// form joins it onto the root and normalizes separators.
pub fn format_path(root: &Path, workspace_relative: &str, style: PathStyle) -> String {
    match style {
        PathStyle::Relative => workspace_relative.to_string(),
        PathStyle::Absolute => {
            let root = normalize_slashes(&root.to_string_lossy());
            let root = root.trim_end_matches('/');
            format!("{root}/{workspace_relative}")
        }
    }
}

/// Whether `candidate` (workspace-relative, any separator) falls under the
/// input `prefix` (any separator). Case-insensitive on Windows, matching the
/// filesystem; segment-aware so `src/api` does not match `src/apiv2`.
pub fn matches_path_prefix(candidate: &str, prefix: &str) -> bool {
    let candidate = normalize_slashes(candidate);
    let prefix = normalize_slashes(prefix);
    let prefix = prefix.trim_matches('/');
    if prefix.is_empty() {
        return true;
    }
    let (candidate, prefix) = if cfg!(windows) {
        (candidate.to_lowercase(), prefix.to_lowercase())
    } else {
        (candidate, prefix.to_string())
    };
    match candidate.strip_prefix(&prefix) {
        Some(rest) => rest.is_empty() || rest.starts_with('/'),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn normalizes_backslashes_to_forward() {
        assert_eq!(
            normalize_slashes(r"src\api\handler.rs"),
            "src/api/handler.rs"
        );
    }

    #[test]
    fn workspace_relative_is_forward_slash() {
        let root = PathBuf::from(r"C:\repo");
        let file = PathBuf::from(r"C:\repo\src\main.rs");
        if cfg!(windows) {
            assert_eq!(
                to_workspace_relative(&root, &file).as_deref(),
                Some("src/main.rs")
            );
        } else {
            let root = PathBuf::from("/repo");
            let file = PathBuf::from("/repo/src/main.rs");
            assert_eq!(
                to_workspace_relative(&root, &file).as_deref(),
                Some("src/main.rs")
            );
        }
    }

    #[test]
    fn absolute_style_uses_forward_slashes() {
        let root = if cfg!(windows) {
            PathBuf::from(r"C:\repo")
        } else {
            PathBuf::from("/repo")
        };
        let formatted = format_path(&root, "src/main.rs", PathStyle::Absolute);
        let expected = if cfg!(windows) {
            "C:/repo/src/main.rs"
        } else {
            "/repo/src/main.rs"
        };
        assert_eq!(formatted, expected);
        assert!(!formatted.contains('\\'));
    }

    #[test]
    fn prefix_matching_is_segment_aware() {
        assert!(matches_path_prefix("src/api/handler.rs", "src/api"));
        assert!(matches_path_prefix("src/api/handler.rs", r"src\api"));
        assert!(!matches_path_prefix("src/apiv2/handler.rs", "src/api"));
        assert!(matches_path_prefix("anything/at/all", ""));
    }

    #[cfg(windows)]
    #[test]
    fn prefix_matching_case_insensitive_on_windows() {
        assert!(matches_path_prefix("Src/Api/Handler.rs", "src/api"));
    }

    #[test]
    fn path_style_parse_defaults_to_relative() {
        assert_eq!(PathStyle::parse(None), PathStyle::Relative);
        assert_eq!(PathStyle::parse(Some("bogus")), PathStyle::Relative);
        assert_eq!(PathStyle::parse(Some("ABSOLUTE")), PathStyle::Absolute);
    }
}
