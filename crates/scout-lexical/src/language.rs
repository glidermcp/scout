//! Extension → language mapping: per-match `language` fields, the workspace
//! census (`server_status`, future LSP lazy-spawn), and `scope.languages`
//! filtering. Tokens are lowercase, stable, LSP-ish names.

use std::collections::BTreeMap;

pub fn language_of(workspace_relative: &str) -> Option<&'static str> {
    let name = workspace_relative
        .rsplit('/')
        .next()
        .unwrap_or(workspace_relative);
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("rs") => Some("rust"),
        Some("ts" | "mts" | "cts") => Some("typescript"),
        Some("tsx") => Some("typescriptreact"),
        Some("js" | "mjs" | "cjs") => Some("javascript"),
        Some("jsx") => Some("javascriptreact"),
        Some("cs") => Some("csharp"),
        Some("py" | "pyi") => Some("python"),
        Some("go") => Some("go"),
        Some("java") => Some("java"),
        Some("kt" | "kts") => Some("kotlin"),
        Some("c" | "h") => Some("c"),
        Some("cc" | "cpp" | "cxx" | "hpp" | "hh") => Some("cpp"),
        Some("rb") => Some("ruby"),
        Some("php") => Some("php"),
        Some("swift") => Some("swift"),
        Some("scala") => Some("scala"),
        Some("zig") => Some("zig"),
        Some("lua") => Some("lua"),
        Some("sh" | "bash") => Some("shellscript"),
        Some("ps1" | "psm1") => Some("powershell"),
        Some("sql") => Some("sql"),
        Some("html" | "htm") => Some("html"),
        Some("css") => Some("css"),
        Some("scss" | "sass") => Some("scss"),
        Some("json" | "jsonc") => Some("json"),
        Some("yaml" | "yml") => Some("yaml"),
        Some("toml") => Some("toml"),
        Some("xml" | "csproj" | "props" | "targets" | "sln") => Some("xml"),
        Some("md" | "markdown") => Some("markdown"),
        Some("proto") => Some("proto"),
        Some("tf") => Some("terraform"),
        Some("dockerfile") => Some("dockerfile"),
        _ if name.eq_ignore_ascii_case("dockerfile") => Some("dockerfile"),
        _ if name.eq_ignore_ascii_case("makefile") => Some("makefile"),
        _ => None,
    }
}

/// File counts per language token (sorted map for stable output).
pub fn census(files: &[String]) -> BTreeMap<&'static str, usize> {
    let mut counts = BTreeMap::new();
    for f in files {
        if let Some(lang) = language_of(f) {
            *counts.entry(lang).or_insert(0) += 1;
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_common_extensions() {
        assert_eq!(language_of("src/main.rs"), Some("rust"));
        assert_eq!(language_of("a/b/App.tsx"), Some("typescriptreact"));
        assert_eq!(language_of("Program.cs"), Some("csharp"));
        assert_eq!(language_of("Dockerfile"), Some("dockerfile"));
        assert_eq!(language_of("Makefile"), Some("makefile"));
        assert_eq!(language_of("noext"), None);
        assert_eq!(language_of("weird.zzz"), None);
    }

    #[test]
    fn census_counts() {
        let files = vec![
            "a.rs".to_string(),
            "b.rs".to_string(),
            "c.ts".to_string(),
            "README.md".to_string(),
            "x".to_string(),
        ];
        let c = census(&files);
        assert_eq!(c.get("rust"), Some(&2));
        assert_eq!(c.get("typescript"), Some(&1));
        assert_eq!(c.get("markdown"), Some(&1));
    }
}
