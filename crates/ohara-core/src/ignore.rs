//! Path-aware indexing filter (plan-26).
//!
//! Three layers, lower number wins (i.e., `!negate` in `.oharaignore`
//! overrides a `BUILT_IN_DEFAULTS` match):
//!   1. Built-in defaults (compiled in, see [`BUILT_IN_DEFAULTS`]).
//!   2. `.gitattributes` `linguist-generated=true` / `linguist-vendored=true`.
//!   3. User `.oharaignore` at repo root.

/// Patterns ohara always wants ignored unless the user negates with `!`.
/// Updated by spec A; further additions go through code review like
/// any other heuristic.
pub const BUILT_IN_DEFAULTS: &[&str] = &[
    // Lockfiles.
    "*.lock",
    "Cargo.lock",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "Pipfile.lock",
    "poetry.lock",
    "go.sum",
    // Vendored / generated dirs.
    "node_modules/",
    "vendor/",
    "target/",
    "dist/",
    "build/",
    ".next/",
    "__pycache__/",
    ".venv/",
    "venv/",
    // Misc generated artifacts.
    "*.min.js",
    "*.min.css",
    // Files that hold secrets. Templates of env files stay searchable.
    ".env",
    ".env.*",
    "*.env",
    "!.env.example",
    "!.env.sample",
    "!.env.template",
    "!.env.*.example",
    "!.env.*.sample",
    "!.env.*.template",
    "!example.env",
    "!sample.env",
    "!template.env",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "*.ppk",
    "*.jks",
    "*.keystore",
    "*.kdbx",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    ".netrc",
    "_netrc",
    ".pgpass",
    ".htpasswd",
    ".git-credentials",
    "**/.aws/credentials",
];

/// Matcher contract used by the indexer, queries and `ohara plan`.
pub trait IgnoreFilter: Send + Sync {
    /// Returns `true` when `path` (repo-relative) is excluded from indexing.
    fn is_ignored(&self, path: &str) -> bool;

    /// Like [`Self::is_ignored`], but also excludes a rename or copy whose
    /// source is ignored: its diff carries that file's content.
    fn is_hunk_ignored(&self, path: &str, diff_text: &str) -> bool {
        let source_ignored = diff_text
            .lines()
            .take_while(|line| !line.starts_with("@@"))
            .filter_map(|line| {
                line.strip_prefix("rename from ")
                    .or_else(|| line.strip_prefix("copy from "))
            })
            .any(|source| self.is_ignored(&unquote(source)));
        source_ignored || self.is_ignored(path)
    }
}

/// The path behind git's C-style quoting, which it uses for names that are
/// not plain ASCII: `"\303\251.txt"` is `é.txt`.
fn unquote(path: &str) -> Cow<'_, str> {
    let quoted = path.strip_prefix('"').and_then(|p| p.strip_suffix('"'));
    let Some(quoted) = quoted else {
        return Cow::Borrowed(path);
    };
    let mut bytes = Vec::with_capacity(quoted.len());
    let mut rest = quoted.as_bytes();
    while let [first, tail @ ..] = rest {
        rest = tail;
        if *first != b'\\' {
            bytes.push(*first);
            continue;
        }
        match rest {
            [a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', tail @ ..] => {
                bytes.push((a - b'0') * 64 + (b - b'0') * 8 + (c - b'0'));
                rest = tail;
            }
            [escape, tail @ ..] => {
                bytes.push(match escape {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b't' => b'\t',
                    b'n' => b'\n',
                    b'v' => 0x0b,
                    b'f' => 0x0c,
                    b'r' => b'\r',
                    other => *other,
                });
                rest = tail;
            }
            [] => {}
        }
    }
    Cow::Owned(String::from_utf8_lossy(&bytes).into_owned())
}

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::borrow::Cow;
use std::path::Path;

/// Layered filter: built-ins, `.gitattributes`, user `.oharaignore`.
///
/// Matchers are constructed once at index start; `is_ignored` is a
/// pure lookup on the resulting `Gitignore` matchers.
pub struct LayeredIgnore {
    builtins: Gitignore,
    gitattributes: Gitignore,
    user: Gitignore,
}

impl LayeredIgnore {
    /// Builder used by tests; no `.gitattributes`, no user file.
    pub fn builtins_only() -> Self {
        let builtins = build_gitignore_from_patterns(Path::new("/"), BUILT_IN_DEFAULTS)
            .expect("invariant: built-in defaults are valid gitignore patterns");
        Self {
            builtins,
            gitattributes: Gitignore::empty(),
            user: Gitignore::empty(),
        }
    }

    /// Load the three-layer filter from a repo root directory.
    ///
    /// Reads `<root>/.gitattributes` and `<root>/.oharaignore` if they
    /// exist; missing files are treated as empty (no error). The
    /// built-in defaults are always applied.
    pub fn load(repo_root: &Path) -> std::io::Result<Self> {
        let gitattributes = read_to_string_or_empty(&repo_root.join(".gitattributes"))?;
        let user = read_to_string_or_empty(&repo_root.join(".oharaignore"))?;
        Ok(Self::from_strings(BUILT_IN_DEFAULTS, &gitattributes, &user))
    }

    /// Test/programmatic constructor: pass the three layers as in-memory
    /// strings. Used by unit tests and by `LayeredIgnore::load`.
    pub fn from_strings(builtins: &[&str], gitattributes: &str, user_oharaignore: &str) -> Self {
        let root = Path::new("/");
        let builtins = build_gitignore_from_patterns(root, builtins)
            .expect("invariant: built-in defaults are valid gitignore patterns");
        let gitattributes = build_gitignore_from_gitattributes(root, gitattributes);
        let user = build_gitignore_from_lines(root, user_oharaignore);
        Self {
            builtins,
            gitattributes,
            user,
        }
    }
}

impl IgnoreFilter for LayeredIgnore {
    fn is_ignored(&self, path: &str) -> bool {
        // User `.oharaignore` wins over earlier layers (so `!negate` works).
        // Any matcher's `Whitelist` (i.e., `!pattern`) short-circuits to
        // "not ignored"; any `Ignore` to "ignored". `None` falls through.
        // The matcher panics on rooted paths, and `explain_change` takes
        // its path from the caller.
        let p = Path::new(path.trim_start_matches('/'));
        for layer in [&self.user, &self.gitattributes, &self.builtins] {
            let m = layer.matched_path_or_any_parents(p, false);
            if m.is_whitelist() {
                return false;
            }
            if m.is_ignore() {
                return true;
            }
        }
        false
    }
}

/// Build a `Gitignore` matcher from in-memory patterns rooted at `root`.
fn build_gitignore_from_patterns(
    root: &Path,
    patterns: &[&str],
) -> Result<Gitignore, ignore::Error> {
    let mut b = GitignoreBuilder::new(root);
    for p in patterns {
        b.add_line(None, p)?;
    }
    b.build()
}

/// Parse a `.gitattributes` string and emit a `Gitignore` matcher
/// covering paths flagged `linguist-generated=true` or
/// `linguist-vendored=true`. Lines without those attributes are
/// ignored. Patterns are reused verbatim — gitattributes path patterns
/// are gitignore-compatible.
///
/// Malformed individual patterns are logged at warn level and skipped
/// (the rest of the layer still works); a `build()` failure (rare —
/// affects the whole layer) falls back to an empty matcher with a
/// warning so the user notices their `.gitattributes` was ignored.
fn build_gitignore_from_gitattributes(root: &Path, contents: &str) -> Gitignore {
    let mut b = GitignoreBuilder::new(root);
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut tokens = line.split_whitespace();
        let pattern = match tokens.next() {
            Some(p) => p,
            None => continue,
        };
        let flags_active = tokens.any(|t| {
            t == "linguist-generated=true"
                || t == "linguist-generated"
                || t == "linguist-vendored=true"
                || t == "linguist-vendored"
        });
        if !flags_active {
            continue;
        }
        // gitattributes wildcards are gitignore-compatible.
        if let Err(e) = b.add_line(None, pattern) {
            tracing::warn!(
                pattern,
                error = %e,
                "skipped malformed .gitattributes linguist-* pattern"
            );
        }
    }
    b.build().unwrap_or_else(|e| {
        tracing::warn!(error = %e, ".gitattributes ignore layer failed to build; treating as empty");
        Gitignore::empty()
    })
}

/// Parse a `.oharaignore` (gitignore-syntax) string into a matcher.
///
/// Malformed individual patterns are logged at warn level and skipped
/// (the rest of the file still works); a `build()` failure (rare)
/// falls back to an empty matcher with a warning so a typo in the
/// user's file doesn't silently disable the entire layer.
fn build_gitignore_from_lines(root: &Path, contents: &str) -> Gitignore {
    let mut b = GitignoreBuilder::new(root);
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Err(e) = b.add_line(None, line) {
            tracing::warn!(
                pattern = line,
                error = %e,
                "skipped malformed .oharaignore line"
            );
        }
    }
    b.build().unwrap_or_else(|e| {
        tracing::warn!(error = %e, ".oharaignore ignore layer failed to build; treating as empty");
        Gitignore::empty()
    })
}

fn read_to_string_or_empty(path: &Path) -> std::io::Result<String> {
    match std::fs::read_to_string(path) {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_defaults_includes_lockfiles_and_vendor_dirs() {
        let s: std::collections::HashSet<&&str> = BUILT_IN_DEFAULTS.iter().collect();
        assert!(s.contains(&"Cargo.lock"));
        assert!(s.contains(&"node_modules/"));
        assert!(s.contains(&"target/"));
        assert!(s.contains(&"vendor/"));
    }

    #[test]
    fn builtins_only_matches_lockfile_at_root() {
        // Plan 26 Task A.3: a LayeredIgnore with only the built-in layer
        // must match `Cargo.lock` at the repo root.
        let f = LayeredIgnore::builtins_only();
        assert!(f.is_ignored("Cargo.lock"));
    }

    #[test]
    fn builtins_only_matches_node_modules_subpath() {
        // Plan 26 Task A.3: directory pattern `node_modules/` must match
        // any path beneath it.
        let f = LayeredIgnore::builtins_only();
        assert!(f.is_ignored("packages/foo/node_modules/lodash/index.js"));
    }

    #[test]
    fn builtins_only_does_not_match_real_source() {
        let f = LayeredIgnore::builtins_only();
        assert!(!f.is_ignored("src/main.rs"));
        assert!(!f.is_ignored("crates/ohara-core/src/lib.rs"));
    }

    #[test]
    fn builtins_ignore_secret_files_but_not_env_templates() {
        let f = LayeredIgnore::builtins_only();
        for path in [
            ".env",
            "app/.env.production",
            "prod.env",
            "certs/server.pem",
            "tls.key",
            "a.p12",
            "a.pfx",
            ".ssh/id_rsa",
            "id_ed25519",
            ".netrc",
            ".pgpass",
            "home/.aws/credentials",
            "/.env",
        ] {
            assert!(f.is_ignored(path), "{path}");
        }
        for path in [
            ".env.example",
            ".env.sample",
            ".env.template",
            "src/env.rs",
            "id_rsa.pub",
            "src/key.rs",
        ] {
            assert!(!f.is_ignored(path), "{path}");
        }
    }

    #[test]
    fn hunks_renamed_from_a_secret_file_are_ignored() {
        let f = LayeredIgnore::builtins_only();
        let diff = "diff --git a/.env b/notes.txt\nrename from .env\nrename to notes.txt\n";
        assert!(f.is_hunk_ignored("notes.txt", diff));
        assert!(!f.is_hunk_ignored("notes.txt", "@@ -1 +1 @@\n+rename from .env\n"));
        // Git quotes and escapes names that are not plain ASCII.
        let by_name = LayeredIgnore::from_strings(&[], "", "秘密/\n");
        let quoted = r#"rename from "\347\247\230\345\257\206/data.txt""#;
        assert!(by_name.is_hunk_ignored("notes.txt", quoted));
        let allowed = LayeredIgnore::from_strings(BUILT_IN_DEFAULTS, "", "!.env\n");
        assert!(!allowed.is_hunk_ignored("notes.txt", diff));
    }

    #[test]
    fn gitattributes_linguist_generated_is_ignored() {
        // Plan 26 Task A.4: a path flagged `linguist-generated=true` in
        // .gitattributes must be ignored even if the user has no
        // .oharaignore.
        let attrs = "src/generated.rs linguist-generated=true\n";
        let f = LayeredIgnore::from_strings(BUILT_IN_DEFAULTS, attrs, "");
        assert!(f.is_ignored("src/generated.rs"));
    }

    #[test]
    fn gitattributes_linguist_vendored_is_ignored() {
        let attrs = "third_party/** linguist-vendored=true\n";
        let f = LayeredIgnore::from_strings(BUILT_IN_DEFAULTS, attrs, "");
        assert!(f.is_ignored("third_party/foo/bar.c"));
    }

    #[test]
    fn gitattributes_unrelated_attribute_is_not_a_signal() {
        // Plan 26 Task A.4: only linguist-generated and linguist-vendored
        // affect the ignore-set. `text=auto` etc. must NOT mark a path
        // as ignored.
        let attrs = "src/foo.rs text=auto\n";
        let f = LayeredIgnore::from_strings(BUILT_IN_DEFAULTS, attrs, "");
        assert!(!f.is_ignored("src/foo.rs"));
    }

    #[test]
    fn user_pattern_ignores_path() {
        // Plan 26 Task A.5: a pattern in the user `.oharaignore` must
        // ignore matching paths.
        let user = "drivers/\n";
        let f = LayeredIgnore::from_strings(BUILT_IN_DEFAULTS, "", user);
        assert!(f.is_ignored("drivers/staging/foo.c"));
    }

    #[test]
    fn user_negate_overrides_builtin() {
        // Plan 26 Task A.5: user `!Cargo.lock` must un-ignore a path
        // that the BUILT_IN_DEFAULTS would ignore. The `!` negation has
        // to win over the builtin layer.
        let user = "!Cargo.lock\n";
        let f = LayeredIgnore::from_strings(BUILT_IN_DEFAULTS, "", user);
        assert!(!f.is_ignored("Cargo.lock"));
    }

    #[test]
    fn user_negate_overrides_gitattributes() {
        // Plan 26 Task A.5: same precedence story for the gitattributes
        // layer — user `!` wins.
        let attrs = "generated.rs linguist-generated=true\n";
        let user = "!generated.rs\n";
        let f = LayeredIgnore::from_strings(BUILT_IN_DEFAULTS, attrs, user);
        assert!(!f.is_ignored("generated.rs"));
    }

    #[test]
    fn comments_and_blank_lines_in_user_file_are_skipped() {
        let user = "# comment\n\n   \nlibs/\n";
        let f = LayeredIgnore::from_strings(BUILT_IN_DEFAULTS, "", user);
        assert!(f.is_ignored("libs/foo.rs"));
        // The blank/comment lines must not have produced any matchers
        // that affect unrelated paths.
        assert!(!f.is_ignored("src/main.rs"));
    }

    #[test]
    fn load_with_no_files_yields_builtins_only() {
        // Plan 26 Task A.6: load() on an empty dir must succeed and
        // behave like builtins_only.
        let dir = tempfile::tempdir().expect("tempdir");
        let f = LayeredIgnore::load(dir.path()).expect("load empty repo");
        assert!(f.is_ignored("node_modules/foo.js"));
        assert!(!f.is_ignored("src/main.rs"));
    }

    #[test]
    fn load_reads_oharaignore_at_repo_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(".oharaignore"), "drivers/\n").expect("write .oharaignore");
        let f = LayeredIgnore::load(dir.path()).expect("load");
        assert!(f.is_ignored("drivers/foo.c"));
    }

    #[test]
    fn load_reads_gitattributes() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            dir.path().join(".gitattributes"),
            "generated.rs linguist-generated=true\n",
        )
        .expect("write .gitattributes");
        let f = LayeredIgnore::load(dir.path()).expect("load");
        assert!(f.is_ignored("generated.rs"));
    }

    mod proptests {
        use super::*;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn user_negation_always_overrides_gitattributes_and_builtins(
                dir_segment in "[a-z]{2,10}",
                file_stem in "[a-z]{2,10}",
                ext in prop_oneof![Just("rs"), Just("py"), Just("js"), Just("lock")],
                attr_flag in prop_oneof![
                    Just("linguist-generated=true"),
                    Just("linguist-vendored=true"),
                ],
                negate_in_user in any::<bool>(),
            ) {
                let rel_path = format!("{dir_segment}/{file_stem}.{ext}");
                let gitattrs = format!("{rel_path} {attr_flag}\n");
                let user = if negate_in_user {
                    format!("!{rel_path}\n")
                } else {
                    String::new()
                };
                let filter = LayeredIgnore::from_strings(BUILT_IN_DEFAULTS, &gitattrs, &user);
                prop_assert_eq!(filter.is_ignored(&rel_path), !negate_in_user);
            }
        }
    }
}
