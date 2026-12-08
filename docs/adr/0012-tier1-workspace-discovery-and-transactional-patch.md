# ADR-0012: Tier 1 Workspace Discovery (`glob_files`, Enhanced `search_files`) and Transactional `apply_patch`

- **Status**: Accepted
- **Date**: 2026-12-04

## Context

`hameo-host-local` established a minimal 6-tool local workspace closed loop (`list_dir`, `search_files`, `read_file`, `write_file`, `edit_file`, `run_command`) in [ADR-0003](./0003-real-llm-providers-and-local-tools.md). While sufficient for small self-contained tasks, practical coding workloads surfaced three concrete gaps:

1. **Shallow File Discovery**: `list_dir` inspects only one directory level at a time, forcing repeated tool turns to locate files across nested repository trees.
2. **Noisy Literal-Only Content Search**: `search_files` supported only case-sensitive literal substrings without regex, glob filtering, or surrounding context lines, and hard-coded skipping only `.git` and `target` — generating noise in repositories containing `node_modules`, `.venv`, `dist`, or `.gitignore` rules.
3. **Single-Snippet File Edits**: `edit_file` modifies one exact snippet in one file per call and provides no structured file deletion or rename/move capability.

All enhancements must preserve `crates/core/*` zero-IO boundaries, strict JSON Schema normalization (`prefer_strict`), pre-WAL argument validation, and non-bypassable monotonic sandbox protections.

## Decisions

### 1. Confined `.gitignore`-Aware Workspace Walker (`hameo-host-local`)

- Implement a shared deterministic workspace walker in `crates/host/local-env/src/fs.rs` backed by `ignore` and `globset`:
  - **Strict Sandbox Hygiene**: Explicitly configure `.parents(false)`, `.git_global(false)`, `.git_exclude(false)`, `.require_git(false)`, and `.follow_links(false)` so host user global ignore files or parent directories outside `workspace_root` never leak into workspace discovery.
  - **Symlink Confinement & Deterministic Order**: Sort entries lexicographically by path (`sort_by_file_path`) and reject any symlink whose canonical target escapes `workspace_root`.
  - **Default Artifact Filtering**: Always skip `.git`. When `respect_gitignore` is `true` (default), skip standard build/dependency directories (`.git`, `target`, `node_modules`, `.venv`, `venv`, `__pycache__`, `.mypy_cache`, `.pytest_cache`, `dist`, `build`, `.next`, `.nuxt`, `.turbo`, `.cache`) unless the requested base `path` already targets inside one of them.

### 2. `glob_files` and Backward-Compatible `search_files` Enhancements

- **`glob_files` (`EffectClass::ReadOnly`)**: Recursively matches workspace files against a glob `pattern` (rejecting absolute paths, `~`, and `..`) with optional `path`, `include_hidden`, `respect_gitignore`, and `max_results` (`1..=1000`, default `200`).
- **`search_files` (`EffectClass::ReadOnly`)**: Retain 100% compatibility with existing `{ query, path, max_matches }` callers and default output format when `context_lines == 0`, while adding optional `is_regex` (compiled with bounded NFA/DFA size limits in `validate_arguments()`), `case_insensitive`, `include_glob`, `exclude_glob`, `context_lines` (`0..=10`, merging overlapping intervals within a file), `respect_gitignore`, `include_hidden`, and `files_only`.

### 3. Transactional `apply_patch` (`EffectClass::IdempotentWrite`) and Monotonic Guard Hardening

- **Strict-Schema Compatible Operations Array**: Define `apply_patch` with a flat `operations` array (max 64 items per invocation; `action` in `["create", "update", "delete", "move"]`) avoiding `oneOf` / `$ref` so `ToolSchemaPolicy::with_prefer_strict(true)` normalizes cleanly to `strict: Some(true)` and `validate_arguments()` enforces per-action field contracts pre-WAL.
- **Two-Phase Commit & Rollback**:
  1. **In-Memory Dry-Run**: Simulate all operations sequentially across an in-memory overlay (`BTreeMap`) so intra-batch dependencies (e.g., `create` then `update` or `move`) validate deterministically. Any validation, missing file, ambiguous snippet, size limit, or conflict failure aborts before touching disk.
  2. **Atomic Disk Commit + Best-Effort Rollback**: Snapshot original bytes for every touched path before applying writes/removals/renames. On mid-commit I/O failure after partial mutation, restore snapshots in reverse order; if rollback succeeds, return `CapabilityError::ExecutionFailed`, and if rollback itself fails, return `ToolError::UnknownOutcome` so `VerificationGate` blocks completion until reconciled.
- **Monotonic Guard Protection for `.git/hooks` and `.git/config`**: Extend `SandboxMonotonicGuard` to validate every `operations[*].path` and `operations[*].new_path`, and block mutating filesystem tools (`write_file`, `edit_file`, `apply_patch`) from modifying `.git/hooks` or `.git/config` — matching OS-level sandbox rules.

## Consequences

- **Positive**: Coding agents gain recursive globbing, regex + context + `.gitignore`-aware search, and atomic multi-file create/update/delete/move patching with zero changes to `crates/core/*`.
- **Positive**: Every new and enhanced tool obeys `prefer_strict`, pre-WAL validation, and non-bypassable sandbox confinement.
- **Negative / Trade-off**: Adding `ignore`, `globset`, and `regex` adds compile-time dependencies inside `hameo-host-local` only (`xtask` forbids these crates from `crates/core/*`).
