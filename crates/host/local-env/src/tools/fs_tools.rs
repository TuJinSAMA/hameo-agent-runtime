use std::sync::Arc;

use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_tools::CapabilityError;
use hameo_tools::EffectClass;
use hameo_tools::EffectDeclaration;
use hameo_tools::SandboxPolicy;
use hameo_tools::ToolCallContext;
use hameo_tools::ToolError;
use hameo_tools::ToolExecutionOutput;
use hameo_tools::ToolExecutionRequest;
use hameo_tools::ToolHandler;
use hameo_tools::ToolSpec;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use crate::fs::GlobOptions;
use crate::fs::LocalFileSystem;
use crate::fs::SearchOptions;
use crate::fs::compile_filter_glob;
use crate::fs::compile_search_regex;
use crate::sandbox::LocalSandboxPolicy;

pub(super) fn parse_args_value<T: for<'de> Deserialize<'de>>(
    tool_name: &str,
    arguments: &Value,
) -> Result<T, ToolError> {
    serde_json::from_value(arguments.clone()).map_err(|err| {
        ToolError::InvalidArguments(format!("invalid `{tool_name}` arguments: {err}"))
    })
}

pub(super) fn check_non_empty<'a>(val: &'a str, field: &str) -> Result<&'a str, ToolError> {
    if val.trim().is_empty() {
        return Err(ToolError::InvalidArguments(format!(
            "field `{field}` must not be empty"
        )));
    }
    Ok(val)
}

#[derive(Deserialize)]
struct ReadFileArgs {
    path: String,
    offset_line: Option<usize>,
    limit_lines: Option<usize>,
}

/// Reads UTF-8 file content within the confined workspace, with optional line windowing.
#[derive(Debug)]
pub struct ReadFileTool {
    spec: ToolSpec,
    fs: Arc<LocalFileSystem>,
    policy: Arc<LocalSandboxPolicy>,
    max_read_bytes: usize,
}

impl ReadFileTool {
    /// Creates a new `read_file` tool instance.
    #[must_use]
    pub fn new(
        fs: Arc<LocalFileSystem>,
        policy: Arc<LocalSandboxPolicy>,
        max_read_bytes: usize,
    ) -> Self {
        Self {
            spec: ToolSpec {
                name: "read_file".to_owned(),
                description: "Reads a UTF-8 file inside the workspace, optionally sliced by 1-based line offset and line limit.".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Workspace-relative file path" },
                        "offset_line": { "type": "integer", "minimum": 1 },
                        "limit_lines": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:fs:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
            fs,
            policy,
            max_read_bytes,
        }
    }

    fn parse_and_validate(arguments: &Value) -> Result<ReadFileArgs, ToolError> {
        let args: ReadFileArgs = parse_args_value("read_file", arguments)?;
        check_non_empty(&args.path, "path")?;
        if let Some(offset) = args.offset_line
            && offset == 0
        {
            return Err(ToolError::InvalidArguments(
                "offset_line must be >= 1".to_owned(),
            ));
        }
        if let Some(limit) = args.limit_lines
            && limit == 0
        {
            return Err(ToolError::InvalidArguments(
                "limit_lines must be >= 1".to_owned(),
            ));
        }
        Ok(args)
    }
}

impl ToolHandler for ReadFileTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        Self::parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let args = Self::parse_and_validate(&request.arguments)?;
            let path = args.path.as_str();

            self.policy.permits_path(path, false)?;
            let content = self.fs.read_utf8_bounded(path, self.max_read_bytes)?;
            let all_lines: Vec<&str> = content.lines().collect();
            let total_lines = all_lines.len();
            let start_idx = args.offset_line.unwrap_or(1).saturating_sub(1);
            let limit = args.limit_lines.unwrap_or(usize::MAX);

            let rendered = if start_idx >= total_lines {
                String::new()
            } else {
                all_lines
                    .iter()
                    .enumerate()
                    .skip(start_idx)
                    .take(limit)
                    .map(|(idx, line)| format!("{}: {line}", idx + 1))
                    .collect::<Vec<String>>()
                    .join("\n")
            };

            let returned_lines = if start_idx >= total_lines {
                0
            } else {
                (total_lines - start_idx).min(limit)
            };

            Ok(ToolExecutionOutput::text(rendered)
                .with_audit_summary(format!(
                    "read_file path={path} lines={returned_lines}/{total_lines}"
                ))
                .with_metadata(json!({
                    "path": path,
                    "total_lines": total_lines,
                    "returned_lines": returned_lines,
                })))
        })
    }
}

#[derive(Deserialize)]
struct ListDirArgs {
    path: Option<String>,
    max_entries: Option<usize>,
}

/// Lists directory entries inside the confined workspace deterministically.
#[derive(Debug)]
pub struct ListDirTool {
    spec: ToolSpec,
    fs: Arc<LocalFileSystem>,
    policy: Arc<LocalSandboxPolicy>,
}

impl ListDirTool {
    /// Creates a new `list_dir` tool instance.
    #[must_use]
    pub fn new(fs: Arc<LocalFileSystem>, policy: Arc<LocalSandboxPolicy>) -> Self {
        Self {
            spec: ToolSpec {
                name: "list_dir".to_owned(),
                description: "Lists files and subdirectories inside a workspace directory."
                    .to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Optional workspace-relative directory (defaults to root)" },
                        "max_entries": { "type": "integer", "minimum": 1, "maximum": 1000 }
                    },
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:fs:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
            fs,
            policy,
        }
    }

    fn parse_and_validate(arguments: &Value) -> Result<(Option<String>, usize), ToolError> {
        let args: ListDirArgs = parse_args_value("list_dir", arguments)?;
        let max_entries = match args.max_entries {
            Some(0) => {
                return Err(ToolError::InvalidArguments(
                    "max_entries must be >= 1".to_owned(),
                ));
            }
            Some(n) => n.min(1000),
            None => 200,
        };
        Ok((args.path, max_entries))
    }
}

impl ToolHandler for ListDirTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        Self::parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let (path, max_entries) = Self::parse_and_validate(&request.arguments)?;
            if let Some(ref p) = path
                && !p.trim().is_empty()
                && p.trim() != "."
            {
                self.policy.permits_path(p, false)?;
            }

            let (entries, truncated) = self.fs.list_dir(path.as_deref(), max_entries)?;
            let mut lines: Vec<String> = entries
                .iter()
                .map(|entry| {
                    let kind = if entry.is_dir {
                        "dir"
                    } else if entry.is_symlink {
                        "symlink"
                    } else {
                        "file"
                    };
                    format!("[{kind}] {} ({} bytes)", entry.name, entry.size_bytes)
                })
                .collect();
            if truncated {
                lines.push(format!("...[truncated at {max_entries} entries]"));
            }

            let content = if lines.is_empty() {
                "(empty directory)".to_owned()
            } else {
                lines.join("\n")
            };
            Ok(ToolExecutionOutput::text(content)
                .with_audit_summary(format!(
                    "list_dir count={} truncated={truncated}",
                    entries.len()
                ))
                .with_metadata(json!({
                    "count": entries.len(),
                    "truncated": truncated,
                })))
        })
    }
}

#[derive(Deserialize)]
struct GlobFilesArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    include_hidden: Option<bool>,
    #[serde(default)]
    respect_gitignore: Option<bool>,
    #[serde(default)]
    max_results: Option<usize>,
}

/// Recursively finds workspace files matching a glob pattern with `.gitignore` awareness.
#[derive(Debug)]
pub struct GlobFilesTool {
    spec: ToolSpec,
    fs: Arc<LocalFileSystem>,
    policy: Arc<LocalSandboxPolicy>,
}

impl GlobFilesTool {
    /// Creates a new `glob_files` tool instance.
    #[must_use]
    pub fn new(fs: Arc<LocalFileSystem>, policy: Arc<LocalSandboxPolicy>) -> Self {
        Self {
            spec: ToolSpec {
                name: "glob_files".to_owned(),
                description: "Recursively finds workspace files matching a glob pattern while respecting .gitignore and skipping common build directories.".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Workspace-relative glob pattern (e.g. '**/*.rs', 'src/*.ts', or '*.md')" },
                        "path": { "type": "string", "description": "Optional workspace-relative base directory" },
                        "include_hidden": { "type": "boolean", "description": "Include dotfiles (default false)" },
                        "respect_gitignore": { "type": "boolean", "description": "Honor .gitignore and skip build/dependency dirs (default true)" },
                        "max_results": { "type": "integer", "minimum": 1, "maximum": 1000 }
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:fs:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
            fs,
            policy,
        }
    }

    fn parse_and_validate(arguments: &Value) -> Result<(String, GlobOptions), ToolError> {
        let args: GlobFilesArgs = parse_args_value("glob_files", arguments)?;
        check_non_empty(&args.pattern, "pattern")?;
        compile_filter_glob(&args.pattern)
            .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;

        let max_results = match args.max_results {
            Some(0) => {
                return Err(ToolError::InvalidArguments(
                    "max_results must be >= 1".to_owned(),
                ));
            }
            Some(n) => n.min(1000),
            None => 200,
        };

        Ok((
            args.pattern,
            GlobOptions {
                path: args.path,
                include_hidden: args.include_hidden.unwrap_or(false),
                respect_gitignore: args.respect_gitignore.unwrap_or(true),
                max_results,
            },
        ))
    }
}

impl ToolHandler for GlobFilesTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        Self::parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let (pattern, options) = Self::parse_and_validate(&request.arguments)?;
            if let Some(ref p) = options.path
                && !p.trim().is_empty()
                && p.trim() != "."
            {
                self.policy.permits_path(p, false)?;
            }

            let (paths, truncated) = self.fs.glob_files(&pattern, &options)?;
            let count = paths.len();
            let mut lines = paths;
            if truncated {
                lines.push(format!("...[truncated at {} results]", options.max_results));
            }

            let content = if lines.is_empty() {
                "(no matching files)".to_owned()
            } else {
                lines.join("\n")
            };

            Ok(ToolExecutionOutput::text(content)
                .with_audit_summary(format!("glob_files count={count} truncated={truncated}"))
                .with_metadata(json!({
                    "count": count,
                    "truncated": truncated,
                    "base_path": options.path.as_deref().unwrap_or("."),
                })))
        })
    }
}

#[derive(Deserialize)]
struct SearchFilesArgs {
    query: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    max_matches: Option<usize>,
    #[serde(default)]
    is_regex: Option<bool>,
    #[serde(default)]
    case_insensitive: Option<bool>,
    #[serde(default)]
    include_glob: Option<String>,
    #[serde(default)]
    exclude_glob: Option<String>,
    #[serde(default)]
    context_lines: Option<usize>,
    #[serde(default)]
    respect_gitignore: Option<bool>,
    #[serde(default)]
    include_hidden: Option<bool>,
    #[serde(default)]
    files_only: Option<bool>,
}

/// Recursively searches UTF-8 workspace files with literal/regex, glob filters, and context lines.
#[derive(Debug)]
pub struct SearchFilesTool {
    spec: ToolSpec,
    fs: Arc<LocalFileSystem>,
    policy: Arc<LocalSandboxPolicy>,
    max_read_bytes: usize,
}

impl SearchFilesTool {
    /// Creates a new `search_files` tool instance.
    #[must_use]
    pub fn new(
        fs: Arc<LocalFileSystem>,
        policy: Arc<LocalSandboxPolicy>,
        max_read_bytes: usize,
    ) -> Self {
        Self {
            spec: ToolSpec {
                name: "search_files".to_owned(),
                description: "Searches UTF-8 text files inside the workspace for matching lines using literal substring or regex with optional glob filters and context lines.".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "query": { "type": "string", "description": "Non-empty literal substring or regex pattern to search for" },
                        "path": { "type": "string", "description": "Optional workspace-relative subdirectory" },
                        "max_matches": { "type": "integer", "minimum": 1, "maximum": 500 },
                        "is_regex": { "type": "boolean", "description": "Interpret query as regex (default false)" },
                        "case_insensitive": { "type": "boolean", "description": "Case-insensitive matching (default false)" },
                        "include_glob": { "type": "string", "description": "Optional file glob filter to include (e.g. '*.rs')" },
                        "exclude_glob": { "type": "string", "description": "Optional file glob filter to exclude (e.g. '*_test.rs')" },
                        "context_lines": { "type": "integer", "minimum": 0, "maximum": 10 },
                        "respect_gitignore": { "type": "boolean", "description": "Honor .gitignore and skip build/dependency dirs (default true)" },
                        "include_hidden": { "type": "boolean", "description": "Search hidden dotfiles (default false)" },
                        "files_only": { "type": "boolean", "description": "Return only matching file paths and match counts (default false)" }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:fs:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
            fs,
            policy,
            max_read_bytes,
        }
    }

    fn parse_and_validate(&self, arguments: &Value) -> Result<(String, SearchOptions), ToolError> {
        let args: SearchFilesArgs = parse_args_value("search_files", arguments)?;
        if args.query.is_empty() {
            return Err(ToolError::InvalidArguments(
                "field `query` must not be empty".to_owned(),
            ));
        }
        let max_matches = match args.max_matches {
            Some(0) => {
                return Err(ToolError::InvalidArguments(
                    "max_matches must be >= 1".to_owned(),
                ));
            }
            Some(n) => n.min(500),
            None => 100,
        };
        let context_lines = args.context_lines.unwrap_or(0);
        if context_lines > 10 {
            return Err(ToolError::InvalidArguments(format!(
                "context_lines ({context_lines}) must be <= 10"
            )));
        }

        let is_regex = args.is_regex.unwrap_or(false);
        let case_insensitive = args.case_insensitive.unwrap_or(false);
        if is_regex {
            compile_search_regex(&args.query, case_insensitive)
                .map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        }
        if let Some(ref inc) = args.include_glob {
            compile_filter_glob(inc).map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        }
        if let Some(ref exc) = args.exclude_glob {
            compile_filter_glob(exc).map_err(|err| ToolError::InvalidArguments(err.to_string()))?;
        }

        Ok((
            args.query,
            SearchOptions {
                path: args.path,
                is_regex,
                case_insensitive,
                include_glob: args.include_glob,
                exclude_glob: args.exclude_glob,
                context_lines,
                respect_gitignore: args.respect_gitignore.unwrap_or(true),
                include_hidden: args.include_hidden.unwrap_or(false),
                files_only: args.files_only.unwrap_or(false),
                max_matches,
                max_file_bytes: self.max_read_bytes,
            },
        ))
    }
}

impl ToolHandler for SearchFilesTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        self.parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let (query, options) = self.parse_and_validate(&request.arguments)?;
            if let Some(ref p) = options.path
                && !p.trim().is_empty()
                && p.trim() != "."
            {
                self.policy.permits_path(p, false)?;
            }

            let (file_results, total_matches, truncated) =
                self.fs.search_with_options(&query, &options)?;

            let mut lines = Vec::new();
            if options.files_only {
                for file in &file_results {
                    lines.push(format!("{} ({} match(es))", file.path, file.match_count));
                }
            } else if options.context_lines == 0 {
                for file in &file_results {
                    for block in &file.blocks {
                        for entry in block {
                            lines.push(format!(
                                "{}:{}: {}",
                                file.path, entry.line_number, entry.line
                            ));
                        }
                    }
                }
            } else {
                let mut first_block = true;
                for file in &file_results {
                    for block in &file.blocks {
                        if !first_block {
                            lines.push("--".to_owned());
                        }
                        first_block = false;
                        for entry in block {
                            let sep = if entry.is_match { ':' } else { '-' };
                            lines.push(format!(
                                "{}{sep}{}{sep} {}",
                                file.path, entry.line_number, entry.line
                            ));
                        }
                    }
                }
            }

            if truncated {
                lines.push(format!("...[truncated at {} matches]", options.max_matches));
            }

            let content = if lines.is_empty() {
                "(no matches)".to_owned()
            } else {
                lines.join("\n")
            };
            Ok(ToolExecutionOutput::text(content)
                .with_audit_summary(format!(
                    "search_files matches={total_matches} files={} truncated={truncated}",
                    file_results.len()
                ))
                .with_metadata(json!({
                    "count": total_matches,
                    "files": file_results.len(),
                    "truncated": truncated,
                })))
        })
    }
}

#[derive(Deserialize)]
struct WriteFileArgs {
    path: String,
    content: String,
}

/// Atomically creates or overwrites a UTF-8 file inside the workspace.
#[derive(Debug)]
pub struct WriteFileTool {
    spec: ToolSpec,
    fs: Arc<LocalFileSystem>,
    policy: Arc<LocalSandboxPolicy>,
}

impl WriteFileTool {
    /// Creates a new `write_file` tool instance.
    #[must_use]
    pub fn new(fs: Arc<LocalFileSystem>, policy: Arc<LocalSandboxPolicy>) -> Self {
        Self {
            spec: ToolSpec {
                name: "write_file".to_owned(),
                description: "Atomically creates or overwrites a UTF-8 file inside the workspace."
                    .to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    },
                    "required": ["path", "content"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::IdempotentWrite,
                    resource_scope: "workspace:fs:write".to_owned(),
                    requires_idempotency_key: true,
                },
                strict: None,
            },
            fs,
            policy,
        }
    }

    fn parse_and_validate(arguments: &Value) -> Result<WriteFileArgs, ToolError> {
        let args: WriteFileArgs = parse_args_value("write_file", arguments)?;
        check_non_empty(&args.path, "path")?;
        Ok(args)
    }
}

impl ToolHandler for WriteFileTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        Self::parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let args = Self::parse_and_validate(&request.arguments)?;
            let path = args.path.as_str();
            self.policy.permits_path(path, true)?;
            self.fs.write_utf8_atomic(path, &args.content)?;

            let byte_count = args.content.len();
            Ok(
                ToolExecutionOutput::text(format!("wrote {byte_count} bytes to `{path}`"))
                    .with_audit_summary(format!("write_file path={path} bytes={byte_count}"))
                    .with_metadata(json!({
                        "path": path,
                        "bytes_written": byte_count,
                    })),
            )
        })
    }
}

#[derive(Deserialize)]
struct EditFileArgs {
    path: String,
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: Option<bool>,
}

/// Performs deterministic search-and-replace editing on an existing UTF-8 workspace file.
#[derive(Debug)]
pub struct EditFileTool {
    spec: ToolSpec,
    fs: Arc<LocalFileSystem>,
    policy: Arc<LocalSandboxPolicy>,
    max_read_bytes: usize,
}

impl EditFileTool {
    /// Creates a new `edit_file` tool instance.
    #[must_use]
    pub fn new(
        fs: Arc<LocalFileSystem>,
        policy: Arc<LocalSandboxPolicy>,
        max_read_bytes: usize,
    ) -> Self {
        Self {
            spec: ToolSpec {
                name: "edit_file".to_owned(),
                description: "Replaces an exact substring inside an existing UTF-8 workspace file."
                    .to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "old_string": { "type": "string" },
                        "new_string": { "type": "string" },
                        "replace_all": { "type": "boolean" }
                    },
                    "required": ["path", "old_string", "new_string"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::IdempotentWrite,
                    resource_scope: "workspace:fs:write".to_owned(),
                    requires_idempotency_key: true,
                },
                strict: None,
            },
            fs,
            policy,
            max_read_bytes,
        }
    }

    fn parse_and_validate(arguments: &Value) -> Result<EditFileArgs, ToolError> {
        let args: EditFileArgs = parse_args_value("edit_file", arguments)?;
        check_non_empty(&args.path, "path")?;
        if args.old_string.is_empty() {
            return Err(ToolError::InvalidArguments(
                "field `old_string` must not be empty".to_owned(),
            ));
        }
        Ok(args)
    }
}

impl ToolHandler for EditFileTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        Self::parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let args = Self::parse_and_validate(&request.arguments)?;
            let path = args.path.as_str();
            let replace_all = args.replace_all.unwrap_or(false);
            self.policy.permits_path(path, true)?;

            let original = self.fs.read_utf8_bounded(path, self.max_read_bytes)?;
            let match_count = original.matches(&args.old_string).count();
            if match_count == 0 {
                return Err(ToolError::Capability(CapabilityError::ExecutionFailed(
                    format!("`old_string` was not found in `{path}`"),
                )));
            }
            if match_count > 1 && !replace_all {
                return Err(ToolError::InvalidArguments(format!(
                    "`old_string` matched {match_count} times in `{path}`; provide a more specific snippet or set replace_all=true"
                )));
            }

            let updated = if replace_all {
                original.replace(&args.old_string, &args.new_string)
            } else {
                original.replacen(&args.old_string, &args.new_string, 1)
            };
            self.fs.write_utf8_atomic(path, &updated)?;

            let replacements = if replace_all { match_count } else { 1 };
            Ok(ToolExecutionOutput::text(format!(
                "edited `{path}` ({replacements} replacement(s))"
            ))
            .with_audit_summary(format!("edit_file path={path} replacements={replacements}"))
            .with_metadata(json!({
                "path": path,
                "replacements": replacements,
            })))
        })
    }
}
