# CLAUDE.md — Reparo Project Guide

## What is this project?

Reparo is a Rust CLI tool that automates SonarQube technical debt fixing using `claude -d`. It scans a project for issues, prioritizes them by severity, ensures test coverage, fixes each issue, validates tests still pass, and creates pull requests.

## Build & Test

```bash
cargo build              # dev build
cargo build --release    # release build
cargo test               # run all 253 unit tests
```

Tests create temporary git repos via `tempfile` — they are self-contained and need no external services.

## Project Structure

```
src/
  main.rs           Entry point, logging, timeout, exit codes
  config.rs         CLI args (clap), validation, scanner detection
  yaml_config.rs    reparo.yaml loading, env interpolation, merging
  orchestrator.rs   Main workflow loop — the heart of the system
  sonar.rs          SonarQube API client (issues, coverage, rules, scanner)
  claude.rs         Claude CLI invocation with per-call timeout, prompt builders
  engine.rs         Multi-engine AI dispatch (Claude, Gemini, Aider) + tier routing
  git.rs            Git operations (branch, commit, push, PR via gh, stash)
  runner.rs         Test/build/lint execution, framework detection
  report.rs         REPORT.md, TECHDEBT_CHANGELOG.md, REVIEW_NEEDED.md
  retry.rs          Retry with exponential backoff for network/CLI calls
  state.rs          Execution state persistence for --resume support

US/                 User stories (US-001 through US-014)
test-project/       Small Python project with intentional SonarQube issues
```

## Architecture

The flow is sequential and single-threaded:

```
main.rs → Config::validate() → Orchestrator::run()
  Step 0: check clean git working tree [git.rs] (or stage WIP changes if --allow-wip)
  Step 0b: preflight build + tests — abort with visible error if either fails [runner.rs]
  Step 1: check_connection() [sonar.rs]
  Step 2: run_scanner() + wait_for_analysis() [sonar.rs]
  Step 3: fetch_issues() sorted by severity [sonar.rs]
  Step 3b: boost_coverage_to_threshold() — wave-based, N files per wave [engine.rs + runner.rs + git.rs]
  Step 3c: snapshot_baseline_lcov() — freeze lcov so every per-issue coverage check reads the same immutable file [orchestrator/coverage.rs]
  Step 3d: run_lint_scan() — run `commands.lint`, parse output, queue findings as synthetic `lint:<format>:<rule>` issues [linter/mod.rs]
  Step 4: for each batch of issues:
    create_branch [git.rs]
    for each issue:
      check_coverage [sonar.rs → CoverageResult]
      generate_tests_with_retry [engine.rs + runner.rs] (max 3 attempts)
      clean [runner.rs, if commands.clean set]
      run AI fix [engine.rs]
      format [runner.rs, if commands.format set]
      build [runner.rs, if commands.build set — blocking]
      run tests [runner.rs — blocking]
      lint [runner.rs, if commands.lint set — non-blocking]
      commit [git.rs]
    create_batch_pr [git.rs → gh pr create]
    append_changelog [report.rs]
    checkout base branch [git.rs]
  Step 5: generate_report() [report.rs]
  Step 6: reference branch comparison — diff QG / measures / severity counts
          between current branch and `sonar.reference_branch`, append section
          to REPORT.md, escalate exit code to 2 on regression [comparison.rs]
```

## Key Design Decisions

- **Tests must never be modified during a fix.** If Claude modifies test files, the fix is reverted immediately. If tests fail after a fix, the fix is reverted and logged in REVIEW_NEEDED.md.
- **Config priority**: CLI flags > ENV vars > YAML file > defaults.
- **Idempotency**: If a branch `fix/sonar-<key>` already exists, the issue is skipped.
- **Batch mode**: `--batch-size N` groups N fixes into one PR. `--batch-size 0` = all in one PR.
- **Commands in YAML** (`commands.build`, `commands.test`, etc.) are executed directly via `sh -c`, never through an LLM.
- **Scanner property overlay**: `sonar-properties.yaml` (or `.yml`) placed alongside `reparo.yaml` is loaded by `yaml_config::load_scanner_properties` and threaded onto `ValidatedConfig.scanner_properties`. `SonarClient::run_scanner` appends each entry as `-Dkey=value` after the core args, so YAML wins over `sonar-project.properties`. Reserved keys (`sonar.projectKey`, `sonar.host.url`, `sonar.token`, `sonar.login`, `sonar.branch.name`) are skipped with a warning. Missing or malformed file → warn + continue (overlay is optional).

**Linter output format** (`commands.lint_format`): one of `"clippy"`, `"eslint"`, `"ruff"`, or `"auto"` (default). Auto-detection inspects the `commands.lint` string — set the format explicitly for linters Reparo can't infer. Supported parsers live in `src/linter/`.

## Code Conventions

- Error handling: `anyhow::Result` everywhere, `bail!` for user-facing errors.
- Logging: `tracing` crate (`info!`, `warn!`, `error!`). JSON output via `--log-format json`.
- Tests: inline `#[cfg(test)] mod tests` in each module. Use `tempfile::tempdir()` for filesystem tests.
- No `unwrap()` on fallible operations in non-test code.
- String truncation must use `.chars().take(N)` — never byte-based slicing (UTF-8 safety).

## Module Responsibilities

| Module | Owns | Does NOT own |
|--------|------|-------------|
| `config.rs` | CLI parsing, validation, scanner detection | YAML parsing (that's `yaml_config.rs`) |
| `yaml_config.rs` | YAML loading, env interpolation, command resolution | Validation of non-YAML params |
| `orchestrator.rs` | Workflow orchestration, batch loop, process_issue | API calls, git commands, file I/O |
| `sonar.rs` | All SonarQube API interaction | Git, Claude, test execution |
| `claude.rs` | Running `claude` CLI, building prompts | Deciding what to fix or when to retry |
| `engine.rs` | Multi-engine dispatch (Claude/Gemini/Aider), tier routing, `run_engine()` | Deciding which task to fix or when to retry |
| `git.rs` | All git/gh commands, stash push/pop/drop | Deciding when to branch or commit |
| `runner.rs` | Executing shell commands (test, build, lint, format) | Deciding which commands to run |
| `report.rs` | Writing REPORT.md, CHANGELOG, REVIEW_NEEDED | Deciding what status an issue gets |

## Adding a New Feature

1. Check if there's a relevant US in `US/`. If not, create one.
2. Identify which module(s) are affected.
3. Add the implementation with tests in the same module.
4. Run `cargo test` — all 253+ tests must pass.
5. Run `cargo build` — no errors, only the `dead_code` warning for `ValidatedConfig` fields is acceptable.

## Common Tasks

**Add a new CLI flag**: Edit `Config` struct in `config.rs` (clap derive), add to `ValidatedConfig`, wire in `validate()`.

**Add a new project command**: Add field to `CommandsYaml` and `ProjectCommands` in `yaml_config.rs`, integrate in `orchestrator.rs::process_issue()`.

**Support a new test runner**: Add detection in `runner.rs::detect_test_command()` and `detect_coverage_command()`.

**Support a new scanner**: Add variant to `ScannerKind` in `config.rs`, add detection in `resolve_scanner()`, add execution branch in `sonar.rs::run_scanner()`.

**Change prompt strategy**: Edit `claude.rs::build_fix_prompt()` or `build_test_generation_prompt()`.

## Step Enable/Disable Reference

Every optional step can be enabled or disabled via CLI flags and/or YAML configuration. Default: all disabled except core workflow steps which default to enabled.

| Step | CLI flag | YAML field | Default | Notes |
|------|----------|------------|---------|-------|
| Initial formatting | `--skip-format` | `execution.format_on_start: false` | enabled | Format & commit before fixes |
| Coverage boost | `--skip-coverage` | `execution.coverage_boost: false` | enabled | Generate tests until min_coverage |
| Contract/pact testing | `--skip-pact` | `pact:` section present | enabled when section present | Presence of the `pact:` section activates the phase; missing section is a hard error unless `--skip-pact`. `PactConfig::validate()` bails on missing `verify_command`/`test_command`. |
| Deduplication | `--skip-dedup` | `execution.dedup_on_completion: false` | enabled | Remove duplicate fixes |
| Final validation (tests) | `--skip-final-validation` | `execution.final_validation: false` | enabled | Run full suite after all fixes |
| Documentation quality | `--skip-docs` | `documentation.enabled: true` | disabled | Must enable via YAML |
| Pre-push rebase | `--skip-rebase` | `execution.auto_rebase: false` | enabled | Rebase onto latest base before push, AI-resolves conflicts |
| Local linter scan | `--skip-linter-scan` | `execution.linter_scan: false` | enabled when `commands.lint` is set | Runs `commands.lint`, parses output per `commands.lint_format` (clippy / eslint / ruff; `auto` detects from command), and folds findings into the fix queue alongside SonarQube issues. Rules carry a `lint:<format>:<rule>` key. `--linter-autofix` runs the linter's native `--fix` first. `--max-linter-findings N` caps the queue (default 200). |
| PR creation | `--no-pr` | — | enabled | Create PR via `gh` |
| Reference branch comparison | `--skip-reference-comparison` | `execution.reference_comparison: false` | enabled when `sonar.reference_branch` (or `--reference-branch`) is set | Diff QG / measures (`bugs`, `vulnerabilities`, `code_smells`, `security_hotspots`, `coverage`, `duplicated_lines_density`) / severity counts between current branch and reference. Appends section to REPORT.md. Regression escalates exit code to 2. Skips with warn on Community Edition or when reference branch is not analyzed in Sonar. |
| WIP working tree | `--allow-wip` (env `REPARO_ALLOW_WIP`) | — | disabled (clean tree required) | Stage pending changes at startup; they are folded into the first commit Reparo creates |

**Priority**: CLI flags > ENV vars > YAML > defaults.

**Pact sub-steps** (all default `false`, set in YAML `pact:` section):
- `check_contracts` — check if file is API-related
- `generate_tests` — generate contract tests
- `verify_before_fix` — verify contracts before applying fix
- `verify_after_fix` — verify contracts after applying fix

**Coverage boost parallelism** (`execution` YAML section / CLI flags):

| Parameter | CLI flag | YAML field | Default | Description |
|-----------|----------|------------|---------|-------------|
| Wave size | `--coverage-wave-size` | `execution.coverage_wave_size` | 3 | Files per wave (AI gen in sequence, tests run once per wave) |
| Commit batch | `--coverage-commit-batch` | `execution.coverage_commit_batch` | 0 (= same as wave size) | Files per git commit. 0 uses `coverage_wave_size`. 1 = one commit per file (original behavior). |
| Ticket ref | `--commit-issue` | — (CLI only) | — | External issue ref (Jira/Linear) embedded as `{ticket}` in commit messages |

**Per-fix latency knobs** (reduce wall time per issue):

| Parameter | CLI flag | YAML field | Default | Description |
|-----------|----------|------------|---------|-------------|
| Report-only coverage | — | `commands.coverage_report_only` | auto-derived for Maven/Gradle | Regenerate coverage report *without* re-running tests after per-fix validation. Saves ~77s/issue on Maven. Falls back to full `coverage` command on failure. |
| Targeted tests first | `--skip-targeted-tests` | `execution.targeted_tests_first` | true | Run Surefire `-Dtest=<ChangedClass>*Test` before full suite. If targeted passes, full suite still runs for confirmation. Maven-only; no-op for other runners. |
| Rescan batch size | `--rescan-batch-size N` | `execution.rescan_batch_size` | 1 | Run SonarQube rescan verification only every N fixes (default every fix). N=5 saves ~80s per 5 issues in sequential mode. |

For very large projects, combine with `--parallel 4 --batch-size 1` (per-issue worktree parallelism). The orchestrator prints a hint at startup when running sequentially with > 10 issues.

**Coverage-dependent vs static-analysis rules**: the fix_loop now skips the coverage regeneration step entirely when the rule being fixed isn't coverage-dependent (vulnerabilities, bugs, most code smells, **all `lint:*` findings**). See `orchestrator/helpers.rs::rule_is_coverage_dependent`.

**Baseline coverage snapshot**: per-issue coverage checks (`fix_loop::check_coverage`) read from a frozen lcov copy at `<project>/.reparo/baseline.<ext>`, captured once in Step 3c. The per-worktree lcov is never consulted — this is what "the last complete test run" means in practice. Parallel workers all read the same immutable file.

**Test-repair tier**: the per-fix test-failure repair now uses `haiku:medium` (via `claude::classify_test_repair_tier`) instead of `sonnet:medium`. Shallow failures repair in seconds instead of minutes. Build/lint repair and coverage boost repair still use `sonnet`.

**Sonar effort overlay**: `classify_issue_tier` accepts `effort_minutes: Option<u32>` parsed from SonarQube's `effort` field (`"5min"`, `"1h30min"`, `"1d"` → minutes via `sonar::parse_effort_minutes`). When effort ≥ 30min the base tier escalates haiku/sonnet:low → sonnet:medium; ≥ 120min escalates sonnet:medium → sonnet:high. Skipped for `lint:*` rules (no server-side effort) and for S3776 cognitive complexity (already scaled by the parsed number in the message). Never escalates past `sonnet:high`.

**YAML example** (all steps explicit):
```yaml
execution:
  format_on_start: true
  linter_scan: true          # run local linter (Step 3d)
  linter_autofix: false      # run linter's --fix before queuing findings
  max_linter_findings: 200   # cap queued findings (0 = no cap)
  coverage_boost: true
  coverage_attempts: 3
  coverage_rounds: 3
  coverage_wave_size: 3
  coverage_commit_batch: 0
  coverage_exclude: []
  final_validation: true
  final_validation_attempts: 5
  dedup_on_completion: true
  max_dedup: 10
  auto_rebase: true
  targeted_tests_first: true
  rescan_batch_size: 1

pact:
  enabled: false
  pact_dir: "./pacts"
  check_contracts: false
  generate_tests: false
  verify_before_fix: false
  verify_after_fix: false

documentation:
  enabled: false
```

## Exit Codes

| Code | Meaning |
|------|---------|
| 0 | All issues fixed, none found, or dry-run |
| 1 | Configuration or connectivity error |
| 2 | Partial success |
| 3 | Unexpected error |

## Dependencies

Core: `clap` (CLI), `reqwest` (HTTP), `serde`/`serde_json`/`serde_yaml` (serialization), `tokio` (async), `anyhow` (errors), `tracing` (logging), `chrono` (timestamps), `which` (binary detection), `glob` (file patterns), `regex` (env interpolation).

Dev only: `tempfile` (test fixtures).
