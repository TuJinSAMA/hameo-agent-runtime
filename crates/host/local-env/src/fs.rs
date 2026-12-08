use std::collections::BTreeSet;
use std::fs;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use globset::GlobBuilder;
use globset::GlobMatcher;
use hameo_protocol::SessionId;
use hameo_tools::CapabilityError;
use ignore::WalkBuilder;
use regex::Regex;
use regex::RegexBuilder;

/// Default build, dependency, and VCS directory names skipped during workspace discovery
/// when `.gitignore`-aware filtering is enabled.
pub const DEFAULT_IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    "dist",
    "build",
    ".next",
    ".nuxt",
    ".turbo",
    ".cache",
];

const REGEX_SIZE_LIMIT_BYTES: usize = 2 * 1024 * 1024;

/// Metadata for one workspace directory entry returned by [`LocalFileSystem::list_dir`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size_bytes: u64,
}

/// Single line match returned by [`LocalFileSystem::search_text`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchMatch {
    pub path: String,
    pub line_number: usize,
    pub line: String,
}

/// Options governing `.gitignore`-aware file globbing via [`LocalFileSystem::glob_files`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlobOptions {
    pub path: Option<String>,
    pub include_hidden: bool,
    pub respect_gitignore: bool,
    pub max_results: usize,
}

impl Default for GlobOptions {
    fn default() -> Self {
        Self {
            path: None,
            include_hidden: false,
            respect_gitignore: true,
            max_results: 200,
        }
    }
}

/// Options governing advanced workspace text search via [`LocalFileSystem::search_with_options`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchOptions {
    pub path: Option<String>,
    pub is_regex: bool,
    pub case_insensitive: bool,
    pub include_glob: Option<String>,
    pub exclude_glob: Option<String>,
    pub context_lines: usize,
    pub respect_gitignore: bool,
    pub include_hidden: bool,
    pub files_only: bool,
    pub max_matches: usize,
    pub max_file_bytes: usize,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            path: None,
            is_regex: false,
            case_insensitive: false,
            include_glob: None,
            exclude_glob: None,
            context_lines: 0,
            respect_gitignore: true,
            include_hidden: false,
            files_only: false,
            max_matches: 100,
            max_file_bytes: 256 * 1024,
        }
    }
}

/// One line inside a contextual search match block returned by [`LocalFileSystem::search_with_options`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchContextLine {
    pub line_number: usize,
    pub line: String,
    pub is_match: bool,
}

/// Per-file grouped match result returned by [`LocalFileSystem::search_with_options`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchFileResult {
    pub path: String,
    pub match_count: usize,
    pub blocks: Vec<Vec<SearchContextLine>>,
}

/// Local filesystem capability provider strictly confined within a canonical workspace root.
#[derive(Clone, Debug)]
pub struct LocalFileSystem {
    root: PathBuf,
}

impl LocalFileSystem {
    /// Creates a root-confined filesystem provider.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] if `root` does not exist or cannot be canonicalized.
    pub fn new(root: impl Into<PathBuf>) -> Result<Self, CapabilityError> {
        let raw_root = root.into();
        let canonical = fs::canonicalize(&raw_root).map_err(|err| {
            CapabilityError::InvalidPath(format!(
                "cannot canonicalize workspace root `{}`: {err}",
                raw_root.display()
            ))
        })?;
        if !canonical.is_dir() {
            return Err(CapabilityError::InvalidPath(format!(
                "workspace root `{}` is not a directory",
                canonical.display()
            )));
        }
        Ok(Self { root: canonical })
    }

    /// Returns the canonical workspace root path.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolves a confined directory path, treating `None`, `""`, or `"."` as workspace root.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] if the path escapes workspace root or resolves to a non-directory.
    pub fn resolve_confined_dir(&self, raw_path: Option<&str>) -> Result<PathBuf, CapabilityError> {
        match raw_path.map(str::trim) {
            None | Some("" | ".") => Ok(self.root.clone()),
            Some(other) => {
                let resolved = self.resolve_confined(other)?;
                if !resolved.exists() {
                    return Err(CapabilityError::NotFound(other.to_owned()));
                }
                if !resolved.is_dir() {
                    return Err(CapabilityError::InvalidPath(format!(
                        "`{other}` is not a directory"
                    )));
                }
                Ok(resolved)
            }
        }
    }

    fn resolve_confined(&self, raw_path: &str) -> Result<PathBuf, CapabilityError> {
        if raw_path.trim().is_empty() {
            return Err(CapabilityError::InvalidPath(
                "path must not be empty".to_owned(),
            ));
        }
        let rel = Path::new(raw_path);
        for component in rel.components() {
            match component {
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(CapabilityError::PermissionDenied(format!(
                        "path `{raw_path}` escapes workspace root"
                    )));
                }
                Component::CurDir | Component::Normal(_) => {}
            }
        }

        let candidate = self.root.join(rel);
        if candidate.exists() {
            let canonical = fs::canonicalize(&candidate)
                .map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))?;
            if !canonical.starts_with(&self.root) {
                return Err(CapabilityError::PermissionDenied(format!(
                    "resolved path `{}` escapes workspace root",
                    canonical.display()
                )));
            }
            return Ok(canonical);
        }

        // Walk upward to the deepest existing ancestor so nested new files inside
        // symlinked subdirectories cannot escape `self.root`.
        for ancestor in candidate.ancestors() {
            if ancestor.exists() {
                let canonical_ancestor = fs::canonicalize(ancestor)
                    .map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))?;
                if !canonical_ancestor.starts_with(&self.root) {
                    return Err(CapabilityError::PermissionDenied(format!(
                        "ancestor path `{}` escapes workspace root",
                        canonical_ancestor.display()
                    )));
                }
                let suffix = candidate
                    .strip_prefix(ancestor)
                    .map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))?;
                return Ok(canonical_ancestor.join(suffix));
            }
        }

        Err(CapabilityError::PermissionDenied(format!(
            "cannot resolve confined path `{raw_path}`"
        )))
    }

    /// Resolves `raw_path` inside the workspace while also rejecting protected `.git/hooks`
    /// and `.git/config` paths.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] on confinement failure or protected path violation.
    pub fn resolve_confined_for_patch(&self, raw_path: &str) -> Result<PathBuf, CapabilityError> {
        if path_is_protected_relative(raw_path) {
            return Err(CapabilityError::PermissionDenied(format!(
                "path `{raw_path}` is protected from modification"
            )));
        }
        let resolved = self.resolve_confined(raw_path)?;
        if is_protected_resolved_path(&self.root, &resolved) {
            return Err(CapabilityError::PermissionDenied(format!(
                "resolved path `{raw_path}` targets a protected repository subpath"
            )));
        }
        Ok(resolved)
    }

    /// Returns `true` when `raw_path` targets protected repository metadata (`.git/hooks` or `.git/config`).
    ///
    /// # Errors
    /// Returns [`CapabilityError`] if path confinement fails.
    pub fn is_protected_subpath(&self, raw_path: &str) -> Result<bool, CapabilityError> {
        if path_is_protected_relative(raw_path) {
            return Ok(true);
        }
        let resolved = self.resolve_confined(raw_path)?;
        Ok(is_protected_resolved_path(&self.root, &resolved))
    }

    /// Reads raw bytes from a confined file inside the workspace while enforcing `max_bytes`.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] on confinement failure, missing file, directory target,
    /// oversized file, or filesystem IO failure.
    pub fn read_bytes_bounded(
        &self,
        path: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, CapabilityError> {
        let resolved = self.resolve_confined(path)?;
        if !resolved.exists() {
            return Err(CapabilityError::NotFound(path.to_owned()));
        }
        let meta = fs::metadata(&resolved)
            .map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))?;
        if meta.is_dir() {
            return Err(CapabilityError::InvalidPath(format!(
                "`{path}` is a directory, not a file"
            )));
        }
        let max_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        if meta.len() > max_u64 {
            return Err(CapabilityError::ExecutionFailed(format!(
                "file `{path}` is {} bytes, exceeding read limit of {max_bytes} bytes",
                meta.len()
            )));
        }
        fs::read(&resolved).map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))
    }

    /// Reads a UTF-8 file inside the workspace while enforcing `max_bytes`.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] on confinement failure, missing file, directory target,
    /// oversized file, or non-UTF-8 content.
    pub fn read_utf8_bounded(
        &self,
        path: &str,
        max_bytes: usize,
    ) -> Result<String, CapabilityError> {
        let bytes = self.read_bytes_bounded(path, max_bytes)?;
        String::from_utf8(bytes).map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))
    }

    /// Atomically writes raw bytes to `path` via a temporary file + rename in the same parent.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] on confinement violation, protected path, or filesystem IO failure.
    pub fn write_bytes_atomic(&self, path: &str, content: &[u8]) -> Result<(), CapabilityError> {
        let resolved = self.resolve_confined_for_patch(path)?;
        self.write_bytes_atomic_resolved(&resolved, content)
    }

    pub(crate) fn write_bytes_atomic_resolved(
        &self,
        resolved: &Path,
        content: &[u8],
    ) -> Result<(), CapabilityError> {
        if is_protected_resolved_path(&self.root, resolved) {
            return Err(CapabilityError::PermissionDenied(format!(
                "resolved path `{}` targets a protected repository subpath",
                resolved.display()
            )));
        }
        let Some(parent) = resolved.parent() else {
            return Err(CapabilityError::InvalidPath(format!(
                "target `{}` has no parent directory",
                resolved.display()
            )));
        };
        let Some(file_name) = resolved.file_name().and_then(|n| n.to_str()) else {
            return Err(CapabilityError::InvalidPath(format!(
                "target `{}` has an invalid file name",
                resolved.display()
            )));
        };

        fs::create_dir_all(parent)
            .map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))?;
        let canonical_parent = fs::canonicalize(parent)
            .map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))?;
        if !canonical_parent.starts_with(&self.root) {
            return Err(CapabilityError::PermissionDenied(format!(
                "parent directory `{}` escapes workspace root",
                canonical_parent.display()
            )));
        }

        let target = canonical_parent.join(file_name);
        if is_protected_resolved_path(&self.root, &target) {
            return Err(CapabilityError::PermissionDenied(format!(
                "resolved path `{}` targets a protected repository subpath",
                target.display()
            )));
        }
        let temp_path =
            canonical_parent.join(format!(".hameo-tmp-{file_name}-{}", SessionId::generate()));

        if let Err(err) = fs::write(&temp_path, content) {
            let _ = fs::remove_file(&temp_path);
            return Err(CapabilityError::ExecutionFailed(err.to_string()));
        }
        if let Err(err) = fs::rename(&temp_path, &target) {
            let _ = fs::remove_file(&temp_path);
            return Err(CapabilityError::ExecutionFailed(err.to_string()));
        }
        Ok(())
    }

    /// Atomically writes UTF-8 content to `path` via a temporary file + rename in the same parent.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] on confinement violation or filesystem IO failure.
    pub fn write_utf8_atomic(&self, path: &str, content: &str) -> Result<(), CapabilityError> {
        self.write_bytes_atomic(path, content.as_bytes())
    }

    /// Removes a regular file (or intra-workspace symlink) confined inside the workspace.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] on confinement violation, missing file, directory target,
    /// protected subpath, or filesystem IO failure.
    pub fn remove_file_confined(&self, path: &str) -> Result<(), CapabilityError> {
        let resolved = self.resolve_confined_for_patch(path)?;
        self.remove_resolved_file(&resolved, path)
    }

    pub(crate) fn remove_resolved_file(
        &self,
        resolved: &Path,
        label: &str,
    ) -> Result<(), CapabilityError> {
        if is_protected_resolved_path(&self.root, resolved) {
            return Err(CapabilityError::PermissionDenied(format!(
                "path `{label}` targets a protected repository subpath"
            )));
        }
        let meta = match fs::symlink_metadata(resolved) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(CapabilityError::NotFound(label.to_owned()));
            }
            Err(err) => return Err(CapabilityError::ExecutionFailed(err.to_string())),
        };
        if meta.is_dir() {
            return Err(CapabilityError::InvalidPath(format!(
                "`{label}` is a directory, not a file"
            )));
        }
        fs::remove_file(resolved).map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))
    }

    /// Atomically renames/moves a file inside the confined workspace.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] on confinement violation, missing source, directory source/target,
    /// protected subpath, or filesystem IO failure.
    pub fn rename_file_confined(&self, from: &str, to: &str) -> Result<(), CapabilityError> {
        let src = self.resolve_confined_for_patch(from)?;
        let dst = self.resolve_confined_for_patch(to)?;
        let src_meta = match fs::symlink_metadata(&src) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(CapabilityError::NotFound(from.to_owned()));
            }
            Err(err) => return Err(CapabilityError::ExecutionFailed(err.to_string())),
        };
        if src_meta.is_dir() {
            return Err(CapabilityError::InvalidPath(format!(
                "`{from}` is a directory, not a file"
            )));
        }
        let Some(dst_parent) = dst.parent() else {
            return Err(CapabilityError::InvalidPath(format!(
                "destination `{to}` has no parent directory"
            )));
        };
        let Some(dst_name) = dst.file_name() else {
            return Err(CapabilityError::InvalidPath(format!(
                "destination `{to}` has an invalid file name"
            )));
        };
        fs::create_dir_all(dst_parent)
            .map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))?;
        let canonical_parent = fs::canonicalize(dst_parent)
            .map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))?;
        if !canonical_parent.starts_with(&self.root) {
            return Err(CapabilityError::PermissionDenied(format!(
                "destination parent `{}` escapes workspace root",
                canonical_parent.display()
            )));
        }
        let target = canonical_parent.join(dst_name);
        if is_protected_resolved_path(&self.root, &target) {
            return Err(CapabilityError::PermissionDenied(format!(
                "destination `{to}` targets a protected repository subpath"
            )));
        }
        if let Ok(dst_meta) = fs::metadata(&target)
            && dst_meta.is_dir()
        {
            return Err(CapabilityError::InvalidPath(format!(
                "destination `{to}` is an existing directory"
            )));
        }
        fs::rename(&src, &target).map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))
    }

    /// Deterministically lists entries in a confined directory up to `max_entries`.
    ///
    /// Returns `(entries, truncated)`.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] on confinement violation or directory read failure.
    pub fn list_dir(
        &self,
        path: Option<&str>,
        max_entries: usize,
    ) -> Result<(Vec<DirEntryInfo>, bool), CapabilityError> {
        let dir = self.resolve_confined_dir(path)?;
        let mut entries = Vec::new();
        for item in
            fs::read_dir(&dir).map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))?
        {
            let entry = item.map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))?;
            let entry_path = entry.path();
            let symlink_meta = fs::symlink_metadata(&entry_path)
                .map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))?;
            let is_symlink = symlink_meta.file_type().is_symlink();
            if is_symlink {
                match fs::canonicalize(&entry_path) {
                    Ok(canonical) if canonical.starts_with(&self.root) => {}
                    _ => continue,
                }
            }
            let meta = fs::metadata(&entry_path).unwrap_or(symlink_meta);
            let name = entry.file_name().to_string_lossy().into_owned();
            entries.push(DirEntryInfo {
                name,
                is_dir: meta.is_dir(),
                is_symlink,
                size_bytes: if meta.is_file() { meta.len() } else { 0 },
            });
        }

        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let truncated = entries.len() > max_entries;
        if truncated {
            entries.truncate(max_entries);
        }
        Ok((entries, truncated))
    }

    /// Recursively searches UTF-8 files under `path` for substring `query` deterministically.
    ///
    /// Skips `.git` and `target` directories, symlinks escaping root, binary/non-UTF-8 files,
    /// and files larger than `max_file_bytes`. Returns `(matches, truncated)`.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] if `query` is empty or the root path fails confinement checks.
    pub fn search_text(
        &self,
        path: Option<&str>,
        query: &str,
        max_matches: usize,
        max_file_bytes: usize,
    ) -> Result<(Vec<SearchMatch>, bool), CapabilityError> {
        if query.is_empty() {
            return Err(CapabilityError::InvalidPath(
                "search query must not be empty".to_owned(),
            ));
        }
        let start_dir = self.resolve_confined_dir(path)?;
        let mut matches = Vec::new();
        let mut truncated = false;
        let max_u64 = u64::try_from(max_file_bytes).unwrap_or(u64::MAX);
        self.walk_and_search(
            &start_dir,
            query,
            max_matches,
            max_u64,
            &mut matches,
            &mut truncated,
        )?;
        Ok((matches, truncated))
    }

    fn walk_and_search(
        &self,
        dir: &Path,
        query: &str,
        max_matches: usize,
        max_file_bytes: u64,
        matches: &mut Vec<SearchMatch>,
        truncated: &mut bool,
    ) -> Result<(), CapabilityError> {
        let mut children: Vec<PathBuf> = fs::read_dir(dir)
            .map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))?
            .filter_map(|res| res.ok().map(|e| e.path()))
            .collect();
        children.sort();

        for child in children {
            if matches.len() >= max_matches {
                *truncated = true;
                return Ok(());
            }

            let Some(name) = child.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name == ".git" || name == "target" {
                continue;
            }

            let Ok(sym_meta) = fs::symlink_metadata(&child) else {
                continue;
            };
            if sym_meta.file_type().is_symlink() {
                match fs::canonicalize(&child) {
                    Ok(canonical) if canonical.starts_with(&self.root) => {}
                    _ => continue,
                }
            }

            let Ok(meta) = fs::metadata(&child) else {
                continue;
            };
            if meta.is_dir() {
                self.walk_and_search(
                    &child,
                    query,
                    max_matches,
                    max_file_bytes,
                    matches,
                    truncated,
                )?;
                if *truncated {
                    return Ok(());
                }
                continue;
            }
            if !meta.is_file() || meta.len() > max_file_bytes {
                continue;
            }

            let Ok(bytes) = fs::read(&child) else {
                continue;
            };
            if bytes.contains(&0) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };

            let rel_path = child
                .strip_prefix(&self.root)
                .unwrap_or(&child)
                .to_string_lossy()
                .replace('\\', "/");

            for (idx, line) in text.lines().enumerate() {
                if line.contains(query) {
                    if matches.len() >= max_matches {
                        *truncated = true;
                        return Ok(());
                    }
                    matches.push(SearchMatch {
                        path: rel_path.clone(),
                        line_number: idx + 1,
                        line: line.to_owned(),
                    });
                }
            }
        }

        Ok(())
    }

    /// Checks whether `path` exists inside the confined workspace view.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] on confinement or path resolution failures.
    pub fn exists(&self, path: &str) -> Result<bool, CapabilityError> {
        let resolved = self.resolve_confined(path)?;
        Ok(resolved.exists())
    }

    /// Recursively finds workspace files matching glob `pattern` with `.gitignore` awareness.
    ///
    /// Returns `(workspace_relative_paths, truncated)`.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] if `pattern` is invalid/escaping or `max_results == 0`.
    pub fn glob_files(
        &self,
        pattern: &str,
        options: &GlobOptions,
    ) -> Result<(Vec<String>, bool), CapabilityError> {
        if options.max_results == 0 {
            return Err(CapabilityError::InvalidPath(
                "max_results must be >= 1".to_owned(),
            ));
        }
        let compiled = compile_filter_glob(pattern)?;
        let (start_dir, files) = self.walk_confined_files(
            options.path.as_deref(),
            options.include_hidden,
            options.respect_gitignore,
        )?;

        let mut matched = Vec::new();
        let mut truncated = false;
        for abs_path in files {
            let rel_from_start = to_posix_rel(&abs_path, &start_dir);
            if !compiled.matches_path(&abs_path, &rel_from_start) {
                continue;
            }
            if matched.len() >= options.max_results {
                truncated = true;
                break;
            }
            matched.push(to_posix_rel(&abs_path, &self.root));
        }

        Ok((matched, truncated))
    }

    /// Recursively searches UTF-8 workspace files with regex/case/glob/context/gitignore options.
    ///
    /// Returns `(per_file_results, total_match_count, truncated)`.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] when `query`, regex/glob filters, bounds, or `path` are invalid.
    pub fn search_with_options(
        &self,
        query: &str,
        options: &SearchOptions,
    ) -> Result<(Vec<SearchFileResult>, usize, bool), CapabilityError> {
        if query.is_empty() {
            return Err(CapabilityError::InvalidPath(
                "search query must not be empty".to_owned(),
            ));
        }
        if options.max_matches == 0 {
            return Err(CapabilityError::InvalidPath(
                "max_matches must be >= 1".to_owned(),
            ));
        }

        let matcher = if options.is_regex {
            TextMatcher::Regex(compile_search_regex(query, options.case_insensitive)?)
        } else if options.case_insensitive {
            TextMatcher::LiteralCaseInsensitive {
                needle_lower: query.to_lowercase(),
            }
        } else {
            TextMatcher::Literal {
                needle: query.to_owned(),
            }
        };

        let include_glob = options
            .include_glob
            .as_deref()
            .map(compile_filter_glob)
            .transpose()?;
        let exclude_glob = options
            .exclude_glob
            .as_deref()
            .map(compile_filter_glob)
            .transpose()?;

        let (start_dir, files) = self.walk_confined_files(
            options.path.as_deref(),
            options.include_hidden,
            options.respect_gitignore,
        )?;

        let max_u64 = u64::try_from(options.max_file_bytes).unwrap_or(u64::MAX);
        let mut results = Vec::new();
        let mut total_matches = 0usize;
        let mut truncated = false;

        for abs_path in files {
            let rel_from_start = to_posix_rel(&abs_path, &start_dir);
            if let Some(inc) = &include_glob
                && !inc.matches_path(&abs_path, &rel_from_start)
            {
                continue;
            }
            if let Some(exc) = &exclude_glob
                && exc.matches_path(&abs_path, &rel_from_start)
            {
                continue;
            }

            let Ok(meta) = fs::metadata(&abs_path) else {
                continue;
            };
            if !meta.is_file() || meta.len() > max_u64 {
                continue;
            }
            let Ok(bytes) = fs::read(&abs_path) else {
                continue;
            };
            if bytes.contains(&0) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };

            let remaining = options.max_matches.saturating_sub(total_matches);
            let mut matched_indices = Vec::new();
            let mut file_hit_limit = false;

            for (idx, line) in text.lines().enumerate() {
                if matcher.is_match(line) {
                    if matched_indices.len() >= remaining {
                        file_hit_limit = true;
                        break;
                    }
                    matched_indices.push(idx);
                }
            }

            if matched_indices.is_empty() {
                if file_hit_limit {
                    truncated = true;
                    break;
                }
                continue;
            }

            let rel_root = to_posix_rel(&abs_path, &self.root);
            total_matches += matched_indices.len();

            if options.files_only {
                results.push(SearchFileResult {
                    path: rel_root,
                    match_count: matched_indices.len(),
                    blocks: Vec::new(),
                });
            } else {
                let all_lines: Vec<&str> = text.lines().collect();
                let blocks =
                    build_context_blocks(&all_lines, &matched_indices, options.context_lines);
                results.push(SearchFileResult {
                    path: rel_root,
                    match_count: matched_indices.len(),
                    blocks,
                });
            }

            if file_hit_limit {
                truncated = true;
                break;
            }
        }

        Ok((results, total_matches, truncated))
    }

    fn walk_confined_files(
        &self,
        base_dir: Option<&str>,
        include_hidden: bool,
        respect_gitignore: bool,
    ) -> Result<(PathBuf, Vec<PathBuf>), CapabilityError> {
        let start_dir = self.resolve_confined_dir(base_dir)?;
        let mut builder = WalkBuilder::new(&start_dir);
        builder
            .parents(false)
            .git_global(false)
            .git_exclude(false)
            .require_git(false)
            .follow_links(false)
            .hidden(!include_hidden)
            .git_ignore(respect_gitignore)
            .ignore(respect_gitignore)
            .sort_by_file_path(|a, b| a.cmp(b));

        // Propagate ancestor ignore rules strictly within workspace_root when walking a subpath,
        // without ever reading ignore files outside workspace_root.
        if respect_gitignore && let Ok(rel) = start_dir.strip_prefix(&self.root) {
            let components: Vec<_> = rel.components().collect();
            if !components.is_empty() {
                let mut cur = self.root.clone();
                for ignore_name in [".gitignore", ".ignore"] {
                    self.add_confined_ignore_file(&mut builder, &cur.join(ignore_name));
                }
                for comp in &components[..components.len().saturating_sub(1)] {
                    cur.push(comp);
                    for ignore_name in [".gitignore", ".ignore"] {
                        self.add_confined_ignore_file(&mut builder, &cur.join(ignore_name));
                    }
                }
            }
        }

        builder.filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            let Some(name) = entry.file_name().to_str() else {
                return true;
            };
            if name == ".git" {
                return false;
            }
            if respect_gitignore
                && entry.file_type().is_some_and(|ft| ft.is_dir())
                && DEFAULT_IGNORED_DIRS.contains(&name)
            {
                return false;
            }
            true
        });

        let mut files = Vec::new();
        for item in builder.build() {
            let Ok(entry) = item else {
                continue;
            };
            if entry.depth() == 0 {
                continue;
            }
            let Some(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                continue;
            }
            if ft.is_symlink() {
                match fs::canonicalize(entry.path()) {
                    Ok(canonical) if canonical.starts_with(&self.root) && canonical.is_file() => {}
                    _ => continue,
                }
            } else if !ft.is_file() {
                continue;
            }
            files.push(entry.into_path());
        }

        Ok((start_dir, files))
    }

    fn add_confined_ignore_file(&self, builder: &mut WalkBuilder, candidate: &Path) {
        let Ok(sym) = fs::symlink_metadata(candidate) else {
            return;
        };
        if sym.file_type().is_dir() {
            return;
        }
        if let Ok(canonical) = fs::canonicalize(candidate)
            && canonical.starts_with(&self.root)
            && canonical.is_file()
        {
            builder.add_ignore(&canonical);
        }
    }
}

pub(crate) struct CompiledFilterGlob {
    matcher: GlobMatcher,
    has_slash: bool,
}

impl CompiledFilterGlob {
    fn matches_path(&self, abs_path: &Path, rel_from_start: &str) -> bool {
        if self.has_slash {
            self.matcher.is_match(rel_from_start)
        } else {
            let file_name_matches = abs_path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| self.matcher.is_match(name));
            file_name_matches || self.matcher.is_match(rel_from_start)
        }
    }
}

pub(crate) fn compile_filter_glob(
    raw_pattern: &str,
) -> Result<CompiledFilterGlob, CapabilityError> {
    if raw_pattern.contains('\0') {
        return Err(CapabilityError::InvalidPath(
            "glob pattern must not contain NUL bytes".to_owned(),
        ));
    }
    let trimmed = raw_pattern.trim();
    if trimmed.is_empty() {
        return Err(CapabilityError::InvalidPath(
            "glob pattern must not be empty".to_owned(),
        ));
    }
    if trimmed.starts_with('~') {
        return Err(CapabilityError::PermissionDenied(format!(
            "glob pattern `{raw_pattern}` escapes workspace root"
        )));
    }
    let normalized_slashes = trimmed.replace('\\', "/");
    if normalized_slashes.starts_with('/') {
        return Err(CapabilityError::PermissionDenied(format!(
            "glob pattern `{raw_pattern}` must be workspace-relative"
        )));
    }
    for component in Path::new(&normalized_slashes).components() {
        if matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(CapabilityError::PermissionDenied(format!(
                "glob pattern `{raw_pattern}` escapes workspace root"
            )));
        }
    }

    let cleaned = normalized_slashes.trim_start_matches("./").to_owned();
    if cleaned.is_empty() {
        return Err(CapabilityError::InvalidPath(
            "glob pattern must not be empty".to_owned(),
        ));
    }
    let has_slash = cleaned.contains('/');
    let glob = GlobBuilder::new(&cleaned)
        .literal_separator(true)
        .build()
        .map_err(|err| {
            CapabilityError::InvalidPath(format!("invalid glob `{raw_pattern}`: {err}"))
        })?;
    Ok(CompiledFilterGlob {
        matcher: glob.compile_matcher(),
        has_slash,
    })
}

pub(crate) fn compile_search_regex(
    pattern: &str,
    case_insensitive: bool,
) -> Result<Regex, CapabilityError> {
    RegexBuilder::new(pattern)
        .case_insensitive(case_insensitive)
        .size_limit(REGEX_SIZE_LIMIT_BYTES)
        .dfa_size_limit(REGEX_SIZE_LIMIT_BYTES)
        .build()
        .map_err(|err| CapabilityError::InvalidPath(format!("invalid search regex: {err}")))
}

enum TextMatcher {
    Literal { needle: String },
    LiteralCaseInsensitive { needle_lower: String },
    Regex(Regex),
}

impl TextMatcher {
    fn is_match(&self, line: &str) -> bool {
        match self {
            Self::Literal { needle } => line.contains(needle.as_str()),
            Self::LiteralCaseInsensitive { needle_lower } => {
                line.to_lowercase().contains(needle_lower.as_str())
            }
            Self::Regex(re) => re.is_match(line),
        }
    }
}

fn build_context_blocks(
    all_lines: &[&str],
    matched_indices: &[usize],
    context_lines: usize,
) -> Vec<Vec<SearchContextLine>> {
    if matched_indices.is_empty() || all_lines.is_empty() {
        return Vec::new();
    }

    let max_idx = all_lines.len() - 1;
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &idx in matched_indices {
        let start = idx.saturating_sub(context_lines);
        let end = idx.saturating_add(context_lines).min(max_idx);
        if let Some((_, prev_end)) = ranges.last_mut()
            && start <= prev_end.saturating_add(1)
        {
            *prev_end = (*prev_end).max(end);
            continue;
        }
        ranges.push((start, end));
    }

    let matched_set: BTreeSet<usize> = matched_indices.iter().copied().collect();
    ranges
        .into_iter()
        .map(|(start, end)| {
            (start..=end)
                .map(|idx| SearchContextLine {
                    line_number: idx + 1,
                    line: all_lines[idx].to_owned(),
                    is_match: matched_set.contains(&idx),
                })
                .collect()
        })
        .collect()
}

fn to_posix_rel(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Returns `true` if a relative path string targets protected `.git/hooks` or `.git/config`.
pub(crate) fn path_is_protected_relative(raw_path: &str) -> bool {
    let normalized = raw_path.replace('\\', "/");
    let mut parts = Path::new(&normalized).components().filter_map(|c| match c {
        Component::Normal(seg) => Some(seg.to_string_lossy().into_owned()),
        Component::CurDir | Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
            None
        }
    });
    let Some(first) = parts.next() else {
        return false;
    };
    let Some(second) = parts.next() else {
        return false;
    };
    first.eq_ignore_ascii_case(".git")
        && (second.eq_ignore_ascii_case("hooks") || second.eq_ignore_ascii_case("config"))
}

fn is_protected_resolved_path(root: &Path, resolved: &Path) -> bool {
    let Ok(rel) = resolved.strip_prefix(root) else {
        return false;
    };
    let mut parts = rel.components().filter_map(|c| match c {
        Component::Normal(seg) => Some(seg.to_string_lossy().into_owned()),
        _ => None,
    });
    let Some(first) = parts.next() else {
        return false;
    };
    let Some(second) = parts.next() else {
        return false;
    };
    first.eq_ignore_ascii_case(".git")
        && (second.eq_ignore_ascii_case("hooks") || second.eq_ignore_ascii_case("config"))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use hameo_protocol::SessionId;
    use hameo_tools::CapabilityError;

    use super::GlobOptions;
    use super::LocalFileSystem;
    use super::SearchOptions;

    #[test]
    fn confines_reads_and_writes_inside_root() {
        let root = std::env::temp_dir().join(format!("hameo-local-fs-{}", SessionId::generate()));
        fs::create_dir_all(&root).expect("create temp root");

        let local_fs = LocalFileSystem::new(&root).expect("init local fs");
        local_fs
            .write_utf8_atomic("nested/note.txt", "verified")
            .expect("write inside root");
        assert!(local_fs.exists("nested/note.txt").expect("exists"));
        assert_eq!(
            local_fs
                .read_utf8_bounded("nested/note.txt", 4096)
                .expect("read back"),
            "verified"
        );

        assert!(matches!(
            local_fs.read_utf8_bounded("../outside.txt", 4096),
            Err(CapabilityError::PermissionDenied(_))
        ));
        assert!(matches!(
            local_fs.write_utf8_atomic("/etc/passwd", "nope"),
            Err(CapabilityError::PermissionDenied(_))
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn blocks_nested_nonexistent_path_through_escaping_symlink() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("hameo-symlink-fs-{}", SessionId::generate()));
        let workspace = base.join("ws");
        let outside = base.join("outside");
        fs::create_dir_all(&workspace).expect("create workspace");
        fs::create_dir_all(&outside).expect("create outside");
        symlink(&outside, workspace.join("escape_link")).expect("create symlink");

        let local_fs = LocalFileSystem::new(&workspace).expect("init local fs");
        let err = local_fs
            .write_utf8_atomic("escape_link/nonexistent_subdir/pwn.txt", "bad")
            .expect_err("must reject nested symlink escape");
        assert!(matches!(err, CapabilityError::PermissionDenied(_)));
        assert!(!outside.join("nonexistent_subdir").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn lists_and_searches_workspace_deterministically() {
        let root = std::env::temp_dir().join(format!("hameo-search-fs-{}", SessionId::generate()));
        fs::create_dir_all(&root).expect("create root");
        let local_fs = LocalFileSystem::new(&root).expect("init fs");
        local_fs
            .write_utf8_atomic("b.txt", "alpha\nbeta needle\n")
            .expect("write b");
        local_fs
            .write_utf8_atomic("a/c.txt", "needle top\n")
            .expect("write c");

        let (entries, truncated) = local_fs.list_dir(None, 10).expect("list root");
        assert!(!truncated);
        assert_eq!(
            entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            vec!["a", "b.txt"]
        );

        let (matches, truncated) = local_fs
            .search_text(None, "needle", 10, 64 * 1024)
            .expect("search");
        assert!(!truncated);
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].path, "a/c.txt");
        assert_eq!(matches[0].line_number, 1);
        assert_eq!(matches[1].path, "b.txt");
        assert_eq!(matches[1].line_number, 2);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn glob_respects_gitignore_default_ignores_and_excludes_parent_host_gitignore() {
        let outer =
            std::env::temp_dir().join(format!("hameo-glob-outer-{}", SessionId::generate()));
        let ws = outer.join("ws");
        fs::create_dir_all(&ws).expect("create ws");
        // Host parent .gitignore MUST NOT leak into workspace discovery.
        fs::write(outer.join(".gitignore"), "*.rs\n").expect("write outer gitignore");

        let local_fs = LocalFileSystem::new(&ws).expect("init fs");
        local_fs
            .write_utf8_atomic(".gitignore", "*.ignored\n!keep.ignored\n")
            .expect("write ws gitignore");
        local_fs
            .write_utf8_atomic("src/lib.rs", "pub fn ok() {}")
            .expect("write src/lib.rs");
        local_fs
            .write_utf8_atomic("src/sub/mod.rs", "pub fn sub() {}")
            .expect("write src/sub/mod.rs");
        local_fs
            .write_utf8_atomic("root.rs", "fn main() {}")
            .expect("write root.rs");
        local_fs
            .write_utf8_atomic("drop.ignored", "ignored")
            .expect("write drop.ignored");
        local_fs
            .write_utf8_atomic("keep.ignored", "kept")
            .expect("write keep.ignored");
        local_fs
            .write_utf8_atomic("node_modules/pkg/index.rs", "noise")
            .expect("write node_modules");
        local_fs
            .write_utf8_atomic(".venv/lib/site.rs", "noise")
            .expect("write .venv");
        local_fs
            .write_utf8_atomic(".hidden.rs", "hidden")
            .expect("write .hidden.rs");
        local_fs
            .write_utf8_atomic(".git/HEAD", "ref: refs/heads/main")
            .expect("write .git/HEAD");

        // `*.rs` matches across nested dirs while skipping node_modules, .venv, .git, hidden, and honoring ws .gitignore.
        let (rs_files, truncated) = local_fs
            .glob_files("*.rs", &GlobOptions::default())
            .expect("glob *.rs");
        assert!(!truncated);
        assert_eq!(rs_files, vec!["root.rs", "src/lib.rs", "src/sub/mod.rs"]);

        // `src/*.rs` respects slash separator and matches only direct children of src/.
        let (direct_src, _) = local_fs
            .glob_files("src/*.rs", &GlobOptions::default())
            .expect("glob src/*.rs");
        assert_eq!(direct_src, vec!["src/lib.rs"]);

        // Workspace-internal negation `!keep.ignored` works; `drop.ignored` excluded.
        let (ignored_kept, _) = local_fs
            .glob_files("*.ignored", &GlobOptions::default())
            .expect("glob *.ignored");
        assert_eq!(ignored_kept, vec!["keep.ignored"]);

        // Subpath walk still honors workspace root .gitignore without reading parent outside workspace!
        local_fs
            .write_utf8_atomic("src/skip.ignored", "skip")
            .expect("write src/skip.ignored");
        let (sub_ignored, _) = local_fs
            .glob_files(
                "*.ignored",
                &GlobOptions {
                    path: Some("src".to_owned()),
                    ..GlobOptions::default()
                },
            )
            .expect("glob in src");
        assert!(sub_ignored.is_empty());

        // `include_hidden: true` surfaces `.hidden.rs`, while `respect_gitignore: false` includes node_modules and drop.ignored, still skipping `.git`.
        let (all_rs, _) = local_fs
            .glob_files(
                "*",
                &GlobOptions {
                    include_hidden: true,
                    respect_gitignore: false,
                    ..GlobOptions::default()
                },
            )
            .expect("glob all");
        assert!(all_rs.contains(&".hidden.rs".to_owned()));
        assert!(all_rs.contains(&"node_modules/pkg/index.rs".to_owned()));
        assert!(all_rs.contains(&"drop.ignored".to_owned()));
        assert!(!all_rs.iter().any(|p| p.starts_with(".git/")));

        // Escaping globs fail closed.
        assert!(matches!(
            local_fs.glob_files("../**/*.rs", &GlobOptions::default()),
            Err(CapabilityError::PermissionDenied(_))
        ));
        assert!(matches!(
            local_fs.glob_files("/etc/*", &GlobOptions::default()),
            Err(CapabilityError::PermissionDenied(_))
        ));

        let _ = fs::remove_dir_all(&outer);
    }

    #[test]
    fn advanced_search_supports_regex_globs_context_merging_and_files_only() {
        let root = std::env::temp_dir().join(format!("hameo-adv-search-{}", SessionId::generate()));
        fs::create_dir_all(&root).expect("create root");
        let local_fs = LocalFileSystem::new(&root).expect("init fs");

        local_fs
            .write_utf8_atomic(
                "src/handler.rs",
                "line1\nfn Handle_One() {}\nline3\nfn handle_two() {}\nline5\nline6\nline7\nfn handle_three() {}\nline9",
            )
            .expect("write handler.rs");
        local_fs
            .write_utf8_atomic("src/handler_test.rs", "fn handle_test() {}")
            .expect("write handler_test.rs");
        local_fs
            .write_utf8_atomic("docs/notes.md", "fn handle_doc() {}")
            .expect("write notes.md");

        let (results, total, truncated) = local_fs
            .search_with_options(
                r"fn\s+handle_[a-z]+",
                &SearchOptions {
                    is_regex: true,
                    case_insensitive: true,
                    include_glob: Some("*.rs".to_owned()),
                    exclude_glob: Some("*_test.rs".to_owned()),
                    context_lines: 1,
                    ..SearchOptions::default()
                },
            )
            .expect("advanced search");
        assert!(!truncated);
        assert_eq!(total, 3);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].path, "src/handler.rs");
        assert_eq!(results[0].match_count, 3);
        // Line 2 + ctx 1 => 1..=3; Line 4 + ctx 1 => 3..=5 -> merged into block 1..=5!
        // Line 8 + ctx 1 => 7..=9 -> separate block!
        assert_eq!(results[0].blocks.len(), 2);
        assert_eq!(results[0].blocks[0].len(), 5);
        assert!(results[0].blocks[0][1].is_match);
        assert!(results[0].blocks[0][3].is_match);
        assert_eq!(results[0].blocks[1].len(), 3);
        assert!(results[0].blocks[1][1].is_match);

        let (files_only, files_total, _) = local_fs
            .search_with_options(
                "handle_",
                &SearchOptions {
                    files_only: true,
                    case_insensitive: true,
                    ..SearchOptions::default()
                },
            )
            .expect("files_only search");
        assert_eq!(files_total, 5);
        assert_eq!(
            files_only
                .iter()
                .map(|r| (r.path.as_str(), r.match_count))
                .collect::<Vec<_>>(),
            vec![
                ("docs/notes.md", 1),
                ("src/handler.rs", 3),
                ("src/handler_test.rs", 1),
            ]
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn protects_git_hooks_and_config_from_mutation() {
        let root = std::env::temp_dir().join(format!("hameo-git-prot-{}", SessionId::generate()));
        fs::create_dir_all(root.join(".git/hooks")).expect("create .git/hooks");
        fs::write(root.join(".git/config"), "[core]\n").expect("write git config");
        let local_fs = LocalFileSystem::new(&root).expect("init fs");

        assert!(matches!(
            local_fs.write_utf8_atomic(".git/hooks/pre-commit", "#!/bin/sh\n"),
            Err(CapabilityError::PermissionDenied(_))
        ));
        assert!(matches!(
            local_fs.write_utf8_atomic(".git/config", "evil"),
            Err(CapabilityError::PermissionDenied(_))
        ));
        assert!(matches!(
            local_fs.remove_file_confined(".git/config"),
            Err(CapabilityError::PermissionDenied(_))
        ));
        local_fs
            .write_utf8_atomic("src.txt", "hello")
            .expect("write src");
        assert!(matches!(
            local_fs.rename_file_confined("src.txt", ".git/hooks/post-checkout"),
            Err(CapabilityError::PermissionDenied(_))
        ));

        let _ = fs::remove_dir_all(&root);
    }
}
