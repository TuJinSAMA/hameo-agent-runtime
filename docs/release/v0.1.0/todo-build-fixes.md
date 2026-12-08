# v0.1.0 · M0 编译与工程健康修复清单

> 本清单是 [v0.1.0 发布标准](release-standard.md) 中 **门禁 A（工程健康，A1–A7）** 的执行明细，对应里程碑 **M0**。
> 只有本清单 BF-01～BF-17 全部勾选、并且 §5「完成定义」的命令全部通过，门禁 A 才算通过。
>
> 相关决策：[ADR-0015](../../adr/0015-in-repo-reference-cli-over-stdio-json-rpc.md)（参考 CLI 放在本仓库，只走 stdio JSON-RPC）。

## 0. 使用方法

- 每个条目都写明 **位置**、**现象**、**根因**、**修法**、**验收**。验收命令的期望结果写在命令下方。
- 修复时只改「位置」里列出的文件。需要改别处时，先在本清单补充或新增条目，再改代码。
- 勾选复选框表示「已修复，并且验收命令已通过」。同时在 §6 验收记录表填写日期、提交号和输出摘要。
- 行号以 2026-12-08 的基线为准。前面的修复可能让行号移动，届时以「位置」中的符号名为准。
- 条目编号固定，不复用。新发现的问题从 BF-17 开始编号。
- 标注 `TODO: verify` 的内容尚未实测，执行时必须先确认。

## 1. 基线

- 日期：2026-12-08
- 平台：macOS（Darwin arm64）
- 工具链：`rustc 1.100.1 (20ddd0171 2026-11-25)`、`cargo 1.100.1 (3acc79c0c 2026-11-05)`。`rust-toolchain.toml` 指定 `channel = "stable"`，实际使用 `stable-aarch64-apple-darwin`。
- 仓库状态：`main` 分支还没有提交，所有文件都是未跟踪状态。

| # | 命令 | 退出码 | 结果 |
|---|---|---|---|
| 1 | `cargo fmt --all -- --check` | 0 | 通过 |
| 2 | `cargo clippy --workspace --all-targets -- -D warnings -W clippy::redundant_clone` | 0 | 通过；cargo 另外打印依赖警告（BF-09～11） |
| 3 | `cargo test --workspace --no-fail-fast` | 101 | 179 个通过，1 个失败（BF-07） |
| 4 | `cargo run -p xtask -- verify` | 0 | 通过 |
| 5 | `cargo check --workspace --lib --bins --keep-going --message-format short` | 101 | `hameo-llm-providers` 6 个错误，`hameo-host-local` 5 个错误；依赖它们的 `hameo-mcp`、`hameo-host-web`、`hameo-server` 没有被编译（BF-01～05） |
| 6 | `RUSTDOCFLAGS="-D warnings" cargo doc -p hameo-core --no-deps` | 101 | 2 个无法解析的文档链接（BF-08） |
| 7 | `cargo package --workspace --exclude xtask --no-verify --allow-dirty --offline` | 101 | `hameo-llm` 的依赖 `hameo-protocol` 没有 version（BF-12）；另有元数据警告（BF-13）和被撤回依赖的警告（BF-16） |

### 为什么 `just verify` 是绿的，库却编译不过

#2 和 #3 都会构建测试目标，这时 cargo 会启用 dev-dependencies。四个 host crate 的 dev-dependencies 里 tokio 开了 `macros`。cargo 在一次构建中对同一个依赖只编译一份，feature 取并集，所以库代码里的 `tokio::select!` 也"借"到了 `macros`。

只要不构建测试目标，dev-dependencies 就不参与，错误就会暴露。这包括：#5、`cargo install`、下游 crate 依赖本项目、`cargo package` 的校验构建。

结论：现有门禁检查不到"库能否单独编译"，需要 BF-06 补上这道检查。

### 修法预验证（2026-12-08）

在仓库的临时副本（`/tmp` 下，不含 `.git`、`.env*`、`AGENTS*.md`）中按本清单的修法改动后，下列命令已实际通过：

- `cargo check --workspace --lib --bins`：退出码 0。
- 14 个包逐个执行 `cargo check -p <包> --lib --bins`：全部通过，并且在完成 BF-10、BF-11 的全部改动后没有任何警告。
- `cargo test --workspace --no-fail-fast`：182 个通过，0 个失败（179 个原有测试、修好的 1 个，加上 BF-07 新增的 2 个）。
- `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`：退出码 0，整个 workspace 只有 BF-08 这两处断链。
- `cargo clippy --workspace --all-targets -- -D warnings -W clippy::redundant_clone`：退出码 0。
- `cargo check --workspace --all-targets`：没有任何 `warning:` 行。
- `cargo package --workspace --exclude xtask --offline`：14 个包全部打包并通过校验构建；唯一剩下的警告是 BF-16。
- `.crate` 文件中包含 `LICENSE`（符号链接被打包成 11273 字节的普通文件，与根目录 `LICENSE` 一致）和 `README.md`。
- `cargo update -p pin-project-lite --dry-run`（联网）：`pin-project-lite v0.2.18 -> v0.2.19`。
- 构建后执行 `printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"runtime/ping"}' | ./target/debug/hameo-server`，输出 `{"jsonrpc":"2.0","id":1,"result":{"contract_version":"hameo.runtime/v0.1","status":"ok"}}`。
- 在根 `Cargo.toml` 加入 `[workspace.lints.cargo]`，把 `unused_dependencies` 和 `unused_workspace_dependencies` 设为 `"deny"`。之后人为加回一个未使用的依赖，cargo 直接报 `error`（BF-06 采用这一做法）。

## 2. 条目总览

所有条目都阻断发布。

| ID | 标题 | 门禁 |
|---|---|---|
| BF-01 | `hameo-llm-providers`：tokio 缺 `macros` | A1 |
| BF-02 | `hameo-host-local`：tokio 缺 `macros` | A1 |
| BF-03 | `hameo-mcp`：tokio 缺 `macros` | A1 |
| BF-04 | `hameo-host-web`：tokio 缺 `macros` | A1 |
| BF-05 | `hameo-server` 二进制可以编译并响应 | A1 |
| BF-06 | 新增 `xtask check-standalone`，并把未使用依赖设为 deny | A1、A4 |
| BF-07 | `web_fetch` 正文混入 `<title>` 文本 | A2 |
| BF-08 | `hameo-core` 文档链接无法解析 | A3 |
| BF-09 | 删除未使用的 workspace 依赖 `hameo-server` | A4 |
| BF-10 | `hameo-eval`：两个依赖移到 dev-dependencies | A4 |
| BF-11 | `hameo-server`：6 个依赖移到 dev-dependencies，删除 `tracing` | A4 |
| BF-12 | 内部 path 依赖补上 version | A5 |
| BF-13 | 发布元数据、README 和每个包里的 LICENSE | A5 |
| BF-14 | 验证 MSRV 1.85 | A6 |
| BF-15 | GitHub Actions CI（macOS + Linux） | A7 |
| BF-16 | `Cargo.lock` 中被撤回的 `pin-project-lite v0.2.18` | A4 |
| BF-17 | MSRV 升至 1.89 后 Clippy 启用的 `collapsible_if` 与 `as_chunks` 清理 | A1、A4 |

## 3. 条目明细

### BF-01～04：四个 host crate 的 tokio 依赖缺少 `macros` feature

- [x] BF-01 `hameo-llm-providers`
- [x] BF-02 `hameo-host-local`
- [x] BF-03 `hameo-mcp`
- [x] BF-04 `hameo-host-web`

| ID | crate | `[dependencies]` 中的 tokio | `[dev-dependencies]` 中的 tokio | `tokio::select!` 调用点（共 17 处） |
|---|---|---|---|---|
| BF-01 | `hameo-llm-providers` | `crates/host/llm-providers/Cargo.toml:20` | `:23` | `src/transport.rs:146, 189, 226, 300` |
| BF-02 | `hameo-host-local` | `crates/host/local-env/Cargo.toml:23` | `:29` | `src/process.rs:227`；`src/process_session.rs:824, 1002, 1125, 1150` |
| BF-03 | `hameo-mcp` | `crates/host/mcp/Cargo.toml:21` | `:26` | `src/transport/http.rs:80, 111, 192, 245, 252`；`src/transport/stdio.rs:291` |
| BF-04 | `hameo-host-web` | `crates/host/web/Cargo.toml:21` | `:26` | `src/client.rs:122, 146` |

- **现象**：
  - 基线 #5 报 9 条 `error[E0433]: cannot find `select` in `tokio``（llm-providers 4 条、host-local 5 条）。
  - `crates/host/llm-providers/src/transport.rs:317` 的两条 `error[E0277]`（`[u8]` 的大小在编译期未知）是 `select!` 失败引起的连带错误，修复后会消失。
  - `hameo-mcp`（6 处）和 `hameo-host-web`（2 处）有同样的问题。但它们依赖 `hameo-host-local`，基线中还没轮到编译它们，所以没有报错。
- **根因**：这些 crate 的 `[dependencies]` 中 tokio 的 feature 列表缺 `macros`，`macros` 只出现在 `[dev-dependencies]` 中。原理见 §1。
- **修法**：在上表每个 `[dependencies]` 位置的 `features` 中加入 `"macros"`，保持字母序，例如：
  ```toml
  tokio = { workspace = true, features = ["macros", "rt", "sync", "time"] }
  ```
  dev-dependencies 不用改。这四个都是 host crate，不受 xtask 的 tokio feature 限制：`xtask/src/main.rs:25` 的禁用列表只用于 `crates/core/*`，判断在 `:97`。
- **验收**：
  1. 编译检查。每个 crate 单独执行一次 cargo，不要合并成一条 `-p a -p b` 命令，否则多个包的 feature 会合并，掩盖问题：
     ```sh
     cargo check -p hameo-llm-providers --lib
     cargo check -p hameo-host-local --lib
     cargo check -p hameo-mcp --lib
     cargo check -p hameo-host-web --lib
     ```
     期望：4 条命令的退出码都是 0。
  2. manifest 检查。完成 BF-02 后，`hameo-mcp` 和 `hameo-host-web` 会通过依赖 `hameo-host-local` 间接获得 `macros`，即使漏改 BF-03、BF-04 也能编译。所以还要直接检查 manifest：
     ```sh
     rg -n '^tokio = .*"macros"' crates/host/llm-providers/Cargo.toml crates/host/local-env/Cargo.toml crates/host/mcp/Cargo.toml crates/host/web/Cargo.toml
     ```
     期望：每个文件都有 2 行匹配，`[dependencies]` 和 `[dev-dependencies]` 各一行。基线时每个文件只有 1 行。

### BF-05：`hameo-server` 二进制可以编译并响应

- [x] BF-05
- **位置**：`crates/host/server/src/main.rs`（二进制入口）
- **现象**：基线 #5 中 `hameo-server` 因为依赖编译失败而没有被编译。`cargo build -p hameo-server` 和 `cargo install --path crates/host/server` 都会失败。
- **根因**：BF-01～04。
- **修法**：不需要单独改代码。完成 BF-01～04 后执行验收；如果出现新的错误，新增条目记录。
- **验收**：
  ```sh
  cargo build -p hameo-server --bin hameo-server
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"runtime/ping"}' | ./target/debug/hameo-server
  ```
  期望：构建的退出码是 0。第二条命令输出一行 JSON，其中 `result.status` 为 `"ok"`，`result.contract_version` 为 `"hameo.runtime/v0.1"`（对应 `crates/host/server/src/router.rs:42`），进程退出码为 0。

### BF-06：新增 `xtask check-standalone`，并把未使用依赖设为 deny

- [x] BF-06
- **位置**：`xtask/src/main.rs:37-53`（`dispatch` 子命令分发）、`justfile:25`（`verify` recipe）、根 `Cargo.toml`（新增 `[workspace.lints.cargo]`）
- **现象**：
  - 现有门禁都会构建测试目标，检查不到"库能否单独编译"（§1）。
  - 工作区级的 `--all-targets` 检查只报告了 7 条未使用依赖。逐个包只构建 lib 和 bin 时，又多报出 3 条（见 BF-10、BF-11）。原因是某个依赖只要被测试或示例用到，就不会在 `--all-targets` 下被判定为未使用。
- **修法**：
  1. 新增子命令 `check-standalone`：
     - 用 `cargo metadata --format-version 1 --no-deps` 列出所有可发布的包，也就是 `publish` 字段不是空数组的包（`xtask` 的 `publish = false` 在 `xtask/Cargo.toml:7`）。
     - 对每个包**单独**执行一次 `cargo check -p <name>`，每个包一个进程（已实测：不传 `--lib` / `--bins` 等 target 过滤参数时，Cargo 默认检查包的 `lib` 与 `bin` target 且不启用 `dev-dependencies`，同时还能触发 `cargo::unused_dependencies`；若显式传 `--lib`，Cargo 不会触发 `unused_dependencies`）。不传 `--all-targets`，也不启用 dev-dependencies。
     - 任何一个包失败，整个命令就失败，并列出失败的包名。
  2. 在根 `Cargo.toml` 中加入：
     ```toml
     [workspace.lints.cargo]
     unused_dependencies = "deny"
     unused_workspace_dependencies = "deny"
     ```
     各包已经通过 `[lints] workspace = true` 继承 workspace 的 lint 设置。这一设置已在临时副本中实测有效（§1）。注意：它只在被构建的 target 用不到某个依赖时触发，所以必须和第 1 步的逐包检查配合使用。
  3. 在 `justfile` 新增 `check-standalone` recipe，并加入 `verify` 的依赖链（`justfile:25`）。`xtask verify` 保持现状，不在里面嵌套构建。
- **验收**：
  ```sh
  cargo run -p xtask -- check-standalone
  ```
  期望：退出码 0，逐行输出每个可发布包的检查结果。

  反向验证：临时从 `crates/host/llm-providers/Cargo.toml` 的 `[dependencies]` tokio feature 中删掉 `"macros"`，该命令必须失败并指出 `hameo-llm-providers`；再临时给任意一个包加一个不用的依赖，该命令也必须失败。恢复后重新运行，必须通过。

### BF-07：`web_fetch` 提取的正文混入了 `<title>` 文本

- [x] BF-07
- **位置**：
  - 失败的测试：`crates/host/web/src/tool.rs:581`（`live_loopback_http_smoke_when_permitted`），响应体在 `:610`，失败的断言在 `:635`
  - 根因代码：`crates/host/web/src/extract.rs:134-142`（`strip_ignored_blocks`），剥离列表在 `:136`
- **现象**：这是基线 #3 中唯一的失败：
  ```
  assertion `left == right` failed
    left: "Smoke\nOK"
   right: "OK"
  ```
- **根因**：`extract_html_content` 先用 `extract_title` 从原始 HTML 取出标题（`extract.rs:30`），再用 `strip_ignored_blocks` 清理正文（`:31`）。清理时只去掉注释和 `script`、`style`、`noscript`、`svg`（`:135-136`），不包括 `title`。结果是标题文字既出现在 `title` 字段里，又出现在正文里。
- **为什么一直没被发现**：
  - 离线测试 `html_extractor_strips_scripts_styles_and_decodes_entities`（`tool.rs:361`）只用 `contains` 断言（`:368-372`），标题混进正文也能通过。
  - `live_loopback_http_smoke_when_permitted` 在无法绑定或连接本地回环地址时直接 `return`（`:582-598`）。在受限环境中，它什么都没检查就算通过了。
- **修法**：
  1. 在 `extract.rs:136` 的列表中加入 `"title"`。标题仍由 `extract_title` 从原始 HTML 获取，不受影响。
  2. **不要**改成剥离整个 `<head>`。HTML 允许省略 `</head>`，而 `strip_tag_pair` 遇到没有闭合标签的元素时，会丢弃其后的全部内容（`extract.rs:183-187`）。这样一来，省略了 `</head>` 的页面正文会被整个清空。`</title>` 在 HTML 中不能省略，所以按 `title` 剥离是安全的。
  3. 新增离线的精确断言单元测试（不依赖网络），至少覆盖两种输入：
     - `<html><head><title>Smoke</title></head><body><p>OK</p></body></html>`，格式 `Markdown`：`title == Some("Smoke")`，并且 `content == "OK"`
     - 省略 `</head>`：`<html><head><title>T</title><body><p>Body</p></body></html>`，格式 `Text`：`title == Some("T")`，并且 `content == "Body"`
- **验收**：
  ```sh
  cargo test -p hameo-host-web --lib
  ```
  期望：全部通过，输出中有新增的两个测试，并且 `live_loopback_http_smoke_when_permitted` 通过（需要在允许回环网络的机器上运行）。临时副本中的实测结果：`extract::tests::title_text_is_not_duplicated_into_body`、`extract::tests::omitted_head_end_tag_keeps_body` 和该回环测试都是 `ok`。

### BF-08：`hameo-core` 的文档链接无法解析

- [x] BF-08
- **位置**：`crates/core/engine/src/loop_driver.rs:363`（`reconcile_turn` 的文档注释，函数本身在 `:368`）
- **现象**：基线 #6 报两条错误：`unresolved link to `ToolHandler::execute`` 和 `unresolved link to `ToolHandler::reconcile``。
- **根因**：`ToolHandler` 定义在 `hameo-tools` 中（`crates/core/tools/src/pipeline.rs:220`，方法 `execute` 在 `:250`、`reconcile` 在 `:258`），通过 `crates/core/tools/src/lib.rs:56` 导出为 `hameo_tools::ToolHandler`。但 `loop_driver.rs` 没有导入这个名字，rustdoc 无法解析简写形式的链接。
- **修法**：改成带路径的链接，渲染出来的文字不变：
  ```rust
  /// Never re-executes [`ToolHandler::execute`](hameo_tools::ToolHandler::execute); probes
  /// [`ToolHandler::reconcile`](hameo_tools::ToolHandler::reconcile) instead.
  ```
- **验收**：在 BF-01～04 完成、所有 crate 都能编译之后执行：
  ```sh
  RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
  ```
  期望：退出码 0。

### BF-09：删除未使用的 workspace 依赖 `hameo-server`

- [x] BF-09
- **位置**：`Cargo.toml:44`
- **现象**：每次构建都会出现 `warning: unused workspace dependency `hameo-server``（lint `cargo::unused_workspace_dependencies`）。
- **根因**：没有任何成员通过 `workspace = true` 引用 `hameo-server`。按 ADR-0015，参考 CLI 只依赖 `hameo-protocol`，e2e 测试只驱动二进制，所以以后也不需要这一项。
- **修法**：删除这一行。
- **验收**：见 BF-11。

### BF-10：`hameo-eval` 的两个依赖只在集成测试中使用

- [x] BF-10
- **位置**：`crates/core/eval/Cargo.toml:14`（`hameo-core`）、`:19`（`hameo-verify`）
- **现象**：
  - 工作区级检查报告 `warning: unused dependency `hameo-core``（lint `cargo::unused_dependencies`）。
  - 单独执行 `cargo check -p hameo-eval --lib` 时，还会报告 `hameo-verify` 未使用。
- **根因**：库代码不使用这两个 crate，唯一的使用者是集成测试 `crates/core/eval/tests/agent_loop_e2e.rs`。
- **修法**：把两项都从 `[dependencies]` 移到 `[dev-dependencies]`（从 `:23` 开始）。这不会形成依赖循环，因为 `hameo-core` 和 `hameo-verify` 都不依赖 `hameo-eval`。
- **验收**：见 BF-11。

### BF-11：`hameo-server` 的依赖与实际使用不一致

- [x] BF-11
- **位置**：`crates/host/server/Cargo.toml`：`:14`（`hameo-eval`）、`:15`（`hameo-host-local`）、`:16`（`hameo-host-web`）、`:17`（`hameo-llm-providers`）、`:18`（`hameo-mcp`）、`:20`（`hameo-storage`）、`:24`（`tracing`）
- **现象**：
  - 工作区级检查报告其中 5 个未使用：`hameo-eval`、`hameo-host-web`、`hameo-llm-providers`、`hameo-mcp`、`hameo-storage`。
  - 逐包检查时还会报告 `hameo-host-local` 和 `tracing` 未使用。
- **根因**：目前 server 的库和二进制只实现了 `runtime/ping` 和 `runtime/capabilities`（`crates/host/server/src/router.rs:42`、`:49`），用不到这些 crate。前 6 个只被 `examples/acceptance_live.rs`、`examples/live_agent.rs` 和 `tests/real_provider_and_local_tools_e2e.rs` 使用；`tracing` 在任何 target 里都没有被使用。
- **修法**：
  - 把前 6 个移到 `[dev-dependencies]`（从 `:26` 开始），删除 `tracing`。
  - 修改后 server 的 `[dependencies]` 只剩 `hameo-core`、`hameo-protocol`、`serde`、`serde_json`、`thiserror`。
  - 到 M2，server 会真正接入 provider、存储、MCP、web 和本地工具，届时再按实际使用把对应依赖移回 `[dependencies]`。门禁要求的是"发布时 manifest 与实际使用一致"，不是永久移除这些依赖。
- **验收**（BF-09～11 合并验收）：
  ```sh
  cargo run -p xtask -- check-standalone
  cargo check --workspace --all-targets 2>&1 | rg 'unused (workspace )?dependency'
  cargo test --workspace
  ```
  期望：第一条的退出码为 0（BF-06 完成后，未使用的依赖会直接报错）；第二条没有输出；第三条全部通过。

### BF-12：内部 path 依赖缺少 version，无法打包

- [x] BF-12
- **位置**：`Cargo.toml:29-44`（`[workspace.dependencies]` 中的内部 crate 条目；BF-09 删除 `:44` 后剩 13 个）
- **现象**：基线 #7 报错：
  ```
  error: failed to verify manifest at `.../crates/core/llm/Cargo.toml`
  Caused by:
    all dependencies must have a version requirement specified when packaging.
    dependency `hameo-protocol` does not specify a version
  ```
- **根因**：发布到 crates.io 时，cargo 会去掉 `path`，只保留 `version`。没有 version 的依赖无法发布。
- **修法**：给每个内部条目加上与 workspace 版本（`Cargo.toml:22`）一致的 version，例如：
  ```toml
  hameo-protocol = { path = "crates/core/protocol", version = "0.1.0" }
  ```
  以后升级 workspace 版本时，这 13 处要同步修改（见[发布标准](release-standard.md) §7）。
- **验收**：
  ```sh
  cargo package --workspace --exclude xtask
  ```
  期望：退出码 0，每个包都完成打包和校验构建（`Verifying ...`）。
  - 首次提交之前需要加 `--allow-dirty`：基线时仓库没有提交，cargo 会拒绝打包未提交的文件。
  - 这里的校验构建不启用 dev-dependencies，可以作为 BF-01～05 的第二道检查。

### BF-13：发布元数据、README 和每个包里的 LICENSE

- [x] BF-13
- **位置**：`Cargo.toml:21-25`（`[workspace.package]`）、14 个包的 `[package]` 段、根目录 `LICENSE`、`README.md`
- **现象**：
  - `cargo package` 对每个包都警告 `manifest has no documentation, homepage or repository`。
  - 所有包都没有 `readme`、`keywords`、`categories`。
  - 打包结果里没有 LICENSE：`cargo package --list -p hameo-protocol` 只列出 `Cargo.lock`、`Cargo.toml`、`Cargo.toml.orig` 和 7 个 `src/*.rs`。Apache-2.0 第 4(a) 条要求随作品向接收方提供许可证副本。
- **修法**：
  1. 在 `[workspace.package]` 中增加 `repository = "<仓库 URL>"` 和 `readme = "README.md"`，各包写 `repository.workspace = true` 和 `readme.workspace = true`（已实测：README.md 会被打包进每个 crate）。**仓库 URL 需要项目所有者提供，在此之前本条不能勾选。** 根 README 中的相对链接在 crates.io 上会失效，确定仓库 URL 后改为绝对链接。
  2. 每个包单独设置 `keywords`（最多 5 个）和 `categories`。categories 必须使用 crates.io 的分类 slug，例如 `development-tools`、`asynchronous`、`command-line-utilities`。
  3. 在每个可发布包的目录中放一个 `LICENSE`。可以是指向根目录 `LICENSE` 的符号链接（例如 `ln -s ../../../LICENSE crates/core/protocol/LICENSE`，已实测会被打包成普通文件），也可以直接复制。最终以 `.crate` 文件中的实际内容为准。
  4. `xtask` 保持 `publish = false`（`xtask/Cargo.toml:7`）。以后新增的 `crates/apps/e2e` 也必须设置 `publish = false`。
- **验收**：
  ```sh
  cargo package --workspace --exclude xtask 2>&1 | rg 'manifest has no'
  for p in hameo-protocol hameo-llm hameo-session hameo-context hameo-tools hameo-verify hameo-core hameo-eval hameo-storage hameo-llm-providers hameo-host-local hameo-mcp hameo-host-web hameo-server; do
    echo "== $p"; cargo package --list -p "$p" | rg -x 'LICENSE|README.md'
  done
  ```
  期望：第一条没有输出；第二条对每个包都输出 `LICENSE` 和 `README.md` 两行。`hameo-cli` 加入后，也要列入这个循环。

### BF-14：MSRV 1.85 从未验证

- [x] BF-14
- **位置**：`Cargo.toml:24`（`rust-version = "1.85"`）、`rust-toolchain.toml:2-3`（注释写的是 MSRV 1.85+，但 `channel = "stable"`）、`Cargo.toml:2`（`resolver = "2"`）、`README.md`、`README.zh.md`
- **现象**：本机只安装了 stable（1.100.1），从来没有用 1.85 构建过。`Cargo.lock` 由 cargo 1.100.1 生成，选中的依赖版本可能要求更高的 Rust 版本。
- **根因**：声明了 MSRV，但没有对应的检查。
- **修法**：
  1. 安装工具链：`rustup toolchain install 1.85 --profile minimal`。
  2. 运行验收命令。如果失败，二选一：
     - 修改代码或降低依赖版本，使 1.85 能通过；
     - 把 `rust-version` 提高到实测能通过的最低版本，并同步更新 `rust-toolchain.toml` 的注释和 README。
  3. 可选：把 `resolver` 改为 `"3"`，让 cargo 在解析依赖时优先选择兼容 `rust-version` 的版本（`TODO: verify` 对 1.85 的支持）。
  4. 在 CI 中增加 MSRV 任务（BF-15）。
- **验收**：
  ```sh
  cargo +1.85 check --workspace --all-targets
  ```
  如果调整了 MSRV，把 `1.85` 换成新的 `rust-version`。`+1.85` 会覆盖 `rust-toolchain.toml` 的设置。期望：退出码 0。

### BF-15：GitHub Actions CI（macOS + Linux）

- [x] BF-15
- **位置**：新增 `.github/workflows/ci.yml`（仓库目前没有 `.github/` 目录）、`crates/host/local-env/src/os_sandbox/mod.rs`、`crates/host/local-env/src/process_session.rs`、`crates/host/web/src/tool.rs`、`crates/host/mcp/src/adapter.rs`
- **现象**：没有 CI，所有门禁只在开发者的本机上运行。
- **修法**：
  1. 触发条件：`push` 到 `main`，以及所有 `pull_request`。
  2. 平台矩阵：`ubuntu-latest`（x86_64）、`macos-latest`（arm64）。
  3. 直接调用 cargo，不调用 `just`：`justfile:1` 指定用 `zsh` 运行，而 CI 镜像不保证预装 `just` 和 `zsh`。
  4. 两个平台都运行 §5 完成定义中的全部命令。
  5. Linux 额外步骤：
     - 先执行 `sudo apt-get install -y bubblewrap`。Linux 沙箱后端会在 `/usr/bin`、`/bin` 和 `PATH` 中查找 `bwrap`（`crates/host/local-env/src/os_sandbox/linux.rs:17-35`）。
     - 沙箱测试会先探测 `bwrap --unshare-user`；探测失败时直接 `return`（`crates/host/local-env/src/os_sandbox/mod.rs:581-585`），PTY 测试也有类似的跳过逻辑（`crates/host/local-env/src/process_session.rs:1356-1359`）。所以 CI 全绿不代表沙箱测试真的执行了。
     - 第一次运行时必须确认这些测试真正执行了。较新的 Ubuntu 默认通过 AppArmor 限制非特权 user namespace，可能导致探测失败。需要时用 sysctl 放开限制（`kernel.apparmor_restrict_unprivileged_userns=0`，`TODO: verify` 该参数在当前 runner 镜像上的名称和默认值），或者为 `bwrap` 配置 AppArmor profile。
     - 建议在 CI 中让探测失败时输出明确的日志，或者增加一个 CI 专用开关：探测失败时直接判定测试失败，而不是跳过。
  6. 增加 MSRV 任务（只在 Linux 上运行）：安装 1.85 后执行 BF-14 的验收命令。
  7. CI 默认不运行真实 Provider 测试，因为需要密钥。真实 Provider 套件按发布标准门禁 C6 手动运行，或者放在受保护的工作流里运行。
- **验收**：`main` 分支最新提交的 CI 在两个平台上都是绿色，并且在 §6 验收记录中附上运行链接。建议再做一次反向验证：在临时 PR 中故意引入一个 rustdoc 断链，CI 必须失败。

### BF-16：`Cargo.lock` 中的 `pin-project-lite v0.2.18` 已被撤回

- [x] BF-16
- **位置**：`Cargo.lock`
- **现象**：基线 #7 输出 `warning: package `pin-project-lite v0.2.18` in Cargo.lock is yanked in registry `crates-io``。它是 `reqwest v0.12.28` 的间接依赖。
- **根因**：锁文件生成之后，这个版本在 crates.io 上被撤回了。
- **修法**：联网执行 `cargo update -p pin-project-lite`。dry-run 显示会升级到 `v0.2.19`。离线模式下这条命令会失败，因为本地缓存里没有其他可用版本。
- **验收**：
  ```sh
  cargo package --workspace --exclude xtask 2>&1 | rg yanked
  cargo test --workspace
  ```
  期望：第一条没有输出；第二条全部通过。

### BF-17：MSRV 升至 1.89 后 Clippy 启用的 `collapsible_if` 与 `as_chunks` 清理

- [x] BF-17
- **位置**：`xtask`、`hameo-llm`、`hameo-tools`（含 `crates/core/tools/src/output.rs`）、`hameo-context`、`hameo-core`、`hameo-eval`、`hameo-storage`、`hameo-host-local`、`hameo-llm-providers`、`hameo-mcp`、`hameo-host-web`、`hameo-server`
- **现象**：BF-14 将 `rust-version` 从 `1.85` 调整为 `1.89` 后，Clippy 启用了 Rust 1.88 稳定的 `let_chains` 与切片 `as_chunks` 检查，在 `cargo clippy --workspace --all-targets -- -D warnings -W clippy::redundant_clone` 下触发 `clippy::collapsible_if`（105 处）和 `clippy::chunks_exact_to_as_chunks`（1 处）。
- **根因**：原有代码以 `rust-version = "1.85"` 编写，当时 `let_chains` 和 `slice::as_chunks` 尚未稳定，Clippy 抑制了这两项 lint。
- **修法**：
  1. 在 `crates/core/tools/src/output.rs` 中将 `data.chunks_exact(64)` 改为 `data.as_chunks::<64>()`。
  2. 运行 `cargo clippy --fix --workspace --all-targets --allow-dirty --allow-staged -- -W clippy::redundant_clone` 折叠可合并的嵌套 `if` / `if let`，再执行 `cargo fmt --all`。
- **验收**：
  ```sh
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets -- -D warnings -W clippy::redundant_clone
  cargo +1.89 check --workspace --all-targets
  cargo test --workspace
  ```
  期望：四条命令全部退出码 0。

## 4. 执行顺序

1. BF-01～04 → BF-05：先让所有目标都能编译，后面的检查才能覆盖全部 crate。
2. BF-06：把"单独编译"和"无未使用依赖"变成门禁，防止回归。
3. BF-07、BF-08。
4. BF-09～11、BF-16。
5. BF-12、BF-13（BF-13 需要先拿到仓库 URL）。
6. BF-14。
7. BF-15：最后把以上所有命令接入 CI。

## 5. 完成定义（门禁 A 的最终验收）

在干净的检出目录中，分别在 macOS 和 Linux 上依次执行以下命令，全部退出码为 0：

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings -W clippy::redundant_clone
cargo test --workspace
cargo run -p xtask -- verify
cargo run -p xtask -- check-standalone
cargo check --workspace --lib --bins
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo package --workspace --exclude xtask
cargo +1.89 check --workspace --all-targets   # 已按实测与依赖要求从 1.85 调整为 1.89
```

此外还要满足：

- `cargo check --workspace --all-targets 2>&1 | rg '^warning'` 没有输出。
- 本清单 BF-01～BF-17 全部勾选，§6 验收记录填写完整。
- GitHub Actions 在两个平台上都是绿色（BF-15）。

## 6. 验收记录

| ID | 完成日期 | 提交 | 验收输出摘要 | 验收人 |
|---|---|---|---|---|
| BF-01 | 2026-12-08 | `13c77a2` | `cargo check -p hameo-llm-providers --lib` 退出码 0；`Cargo.toml` 含 2 行 `"macros"` 匹配 | AI (Antigravity) |
| BF-02 | 2026-12-08 | `13c77a2` | `cargo check -p hameo-host-local --lib` 退出码 0；`Cargo.toml` 含 2 行 `"macros"` 匹配 | AI (Antigravity) |
| BF-03 | 2026-12-08 | `13c77a2` | `cargo check -p hameo-mcp --lib` 退出码 0；`Cargo.toml` 含 2 行 `"macros"` 匹配 | AI (Antigravity) |
| BF-04 | 2026-12-08 | `13c77a2` | `cargo check -p hameo-host-web --lib` 退出码 0；`Cargo.toml` 含 2 行 `"macros"` 匹配 | AI (Antigravity) |
| BF-05 | 2026-12-08 | `13c77a2` | `hameo-server` 构建成功，`runtime/ping` 返回 `{"jsonrpc":"2.0","id":1,"result":{"contract_version":"hameo.runtime/v0.1","status":"ok"}}` | AI (Antigravity) |
| BF-06 | 2026-12-08 | `13c77a2` | `cargo run -p xtask -- check-standalone` 14 个包全 `ok`；缺 `macros` 与多余依赖反向验证均失败并准确报错 | AI (Antigravity) |
| BF-07 | 2026-12-08 | `13c77a2` | `extract.rs` 剥离 `title`；`hameo-host-web` 7 个单测全过（含 `title_text_is_not_duplicated_into_body`、`omitted_head_end_tag_keeps_body` 与回环测试） | AI (Antigravity) |
| BF-08 | 2026-12-08 | `13c77a2` | `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` 退出码 0，零断链警告 | AI (Antigravity) |
| BF-09 | 2026-12-08 | `13c77a2` | 移除根 `Cargo.toml` 未使用工作区依赖 `hameo-server`；`unused workspace dependency` 无输出 | AI (Antigravity) |
| BF-10 | 2026-12-08 | `13c77a2` | `hameo-eval` 中 `hameo-core`/`hameo-verify` 移至 `dev-dependencies`；`check-standalone` 全 `ok` | AI (Antigravity) |
| BF-11 | 2026-12-08 | `13c77a2` | `hameo-server` 6 项移至 `dev-dependencies` 并删 `tracing`；`cargo check --workspace --all-targets` 零警告 | AI (Antigravity) |
| BF-12 | 2026-12-08 | `13c77a2` | 13 个内部依赖补齐 `version = "0.1.0"`；`cargo package --workspace --exclude xtask` 退出码 0 | AI (Antigravity) |
| BF-13 | 2026-12-08 | `13c77a2` | 配置 `repository`、`readme`、`keywords`、`categories` 与 14 份 `LICENSE` 符号链接；零 `manifest has no` 警告，14 包均含 `LICENSE` 与 `README.md` | AI (Antigravity) |
| BF-14 | 2026-12-08 | `13c77a2` | 按方案 B 实测调整 `rust-version = "1.89"`、`resolver = "3"`；`cargo +1.89 check --workspace --all-targets` 退出码 0 | AI (Antigravity) |
| BF-15 | 2026-12-08 | `13c77a2` | 本地 `HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace` 182 passed/0 failed；CI `Verify (macos-latest)`、`Verify (ubuntu-latest)`、`MSRV (1.89)` 全绿：https://github.com/TuJinSAMA/hameo-agent-runtime/actions/runs/48012293876 | AI (Antigravity) |
| BF-16 | 2026-12-08 | `13c77a2` | `pin-project-lite` 更新至 `v0.2.19`；`cargo package` 输出无 `yanked` 警告，`cargo test --workspace` 全通过 | AI (Antigravity) |
| BF-17 | 2026-12-08 | `13c77a2` | 替换 `as_chunks::<64>()` 并完成 `collapsible_if` 清理；`fmt-check`、`clippy`、+1.89 与 182 个测试全部通过 | AI (Antigravity) |

## 7. 变更记录

| 日期 | 变更 |
|---|---|
| 2026-12-08 | 初版，基于当日基线，修法已在临时副本中预验证（§1） |
| 2026-12-08 | 完成 M0（BF-01～BF-17）：更新受影响文件位置；按方案 B 调整 MSRV 至 `1.89` 并新增 BF-17；接入 GitHub Actions CI（macOS + Ubuntu + MSRV 1.89）并填写 §6 验收记录 |
