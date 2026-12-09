# Audit data guide

Main report: `../2026-12-08-dependency-build-audit.md` (Japanese). All paths are relative to Workdir `yoi-origin`.

## Coverage / identifiers

- `dependency-inventory.json` / `.csv`: 723 root-lock package rows; name/version/source preserved. Metadata supplies 646 canonical IDs. The other 77 use explicitly synthetic `lock-only:` IDs (not canonical Cargo IDs).
- `all-lockfiles-packages.json` / `.csv`: 840 package occurrences, keyed by lockfile plus package key, across root and 3 standalone guest lockfiles. Do not add these to the 723 unique root-lock rows.
- `direct-declarations.json` / `.csv`: 672 workspace declarations with normal/build/dev, aliases, optional/default/features/cfg, inheritance, manifest lines and bounded lexical code references. Lexical references are not semantic proof of necessity. Absence is not unused proof.
- `all-dependency-declarations.json`: 4772 declaration rows from official metadata, including external aliases and target cfgs. External source files were not opened outside Workdir.
- `feature-origins.json`: definitions, incoming declarations, actual tree features and roots for 646 metadata packages. `*_metadata_upper_bound` is broader than actual current build selection.
- `coverage.json`: authoritative audit counts. `reachable_*` is actual saved cargo tree selection after reconciliation. Broad metadata resolution still includes inactive optional/weak-feature branches. Do not call these branches cached or compiled.

## Timing data

- `timing-units.json` / `.csv`: all 969 units with original index, target label, feature variants, start/duration/end, sections and unblock indices.
- `timing-unit-package-map.json` / `.csv`: 969 unit-to-package associations and inferred role. HTML lacks package/source ID and exact host/target unit kind; ordinary lib context stays unknown. Same name/version may still compile multiple times.
- `timing-summary.json`: provenance, input SHA-256/stat, summary, full observed terminal and longest release chains, aggregates and limits.
- `timing-unblock-edges.json`: observed scheduling release edges, NOT a full dependency graph. For rmeta releases use frontend offsets; do not sum full parent codegen durations through rmeta edges.
- `timing-concurrency.json`, `timing-cpu-usage.json`, `timing-extra-summary.json`: raw static JSON and left-step sample summaries. Unit elapsed sums are neither CPU seconds nor independently removable walltime. CPU gauge is not per-crate/per-process CPU.
- `timing-current-feature-comparison.json`: all 969 feature sets match a current tree variant. This does not prove historical source/profile/flags identity.

The original HTML is referenced, not copied or altered. No HTML JavaScript was executed; extraction uses `JSON.parse` of literal JSON arrays only. Closing HTML and record count are structural evidence, not proof of the original cargo exit code or test pass.

## Size data

- `artifact-files.json` / `.csv`: 7432 target file paths, stat metadata, package candidates and association evidence.
- `artifact-inodes.json`: 7333 unique target inodes; hardlinks count once. Other hash/profile/feature variants remain distinct existing files, not presumed garbage.
- `artifact-summary.json`: unique-inode totals/categories; attribution and unknown buckets. Directory allocation is excluded. `st_blocks*512` is inode allocation, NOT filesystem-exclusive physical extents; shared blocks beyond hardlinks remain unmeasured.
- `fingerprints.json`: declared/active features and opaque profile hashes. It is not a complete reconstruction of rustc flags.
- `local-cache-files.json` / `local-cache-summary.json`: stat-only scan of `.kache.local/cache`. 613 inode identities already occur in target, so adding the whole cache size would double count ~2.62 GiB. No cache API/service/status/GC/cleanup was invoked.
- `elf-sections.txt` / `elf-section-summary.json`: 4 existing ELF section headers. Debug sections and symbol/string tables are separate. Not crate-level final-binary attribution.
- Source footprint for workspace rows is tracked package-directory size, NOT compressed Cargo source distribution. External source sizes and all crate-level final-binary contributions are `null` with status reasons. Unknown does not mean 0 bytes.

## Reproduction / commands

Official non-compiling Cargo commands and finite timeouts are retained in `*.command.txt`, stderr, saved tree and metadata. `commands.json` indexes them. The unfiltered offline metadata attempt exited 101 for absent `mach2`; no download or alternate-checkout substitution occurred. Linux filtered metadata/tree succeeded. Initial Python-not-found and a console-only Node syntax error are noted; no package was installed.

Analysis order (all scripts write only audit outputs):

1. `analyze-timings.cjs` -> `timing-analysis.command.txt` / `.log`
2. `inventory.cjs`
3. `artifacts.cjs` (bounded one-pass target stat walk)
4. `enrich.cjs`
5. `tree-reconcile.cjs`
6. `timing-extra.cjs`
7. `cache-and-features.cjs` (bounded cache stat walk)
8. `reconcile-details.cjs`
9. `final-data.cjs` (audit consistency assertions, not Rust tests)
10. `generate-report.cjs` (creates a new report with `wx`, refuses overwrite)
11. `verify.cjs` (final hashes, counts, input preservation and Git snapshot)

Historical observations must be reused as captured. Re-running stat walks against later target/cache contents is a new snapshot. This guide does not authorize build/test/check/bench, clean, download/update/install/network, deletion, service operations or other Workdir access. Proposals and fixed-edge graph experiments are not verified speedups. `fixed-feature-graph-experiments.json` retains both broad-metadata and selected-tree simulations; only the latter is used in the report, and neither is a feature re-resolution or build result.

## Integrity

`input-hashes.json`: manifests/locks/repo config hashes. `initial-observation.txt`, `baseline-first-observation.txt`, `disk-mid-observation.txt`, `final-observation.txt`: observed source/Git/disk conditions. Initial status was clean before audit output creation; initial saved observation after directory creation naturally includes its untracked path.

`data-validation.json`: coverage and arithmetic assertions. `verification.json`: final counts, report/inventory/unit header excerpts and hashes, original HTML preservation, input-hash checks, Git status. `SHA256SUMS`: hashes of the report and all audit output files, including `verification.json`, excluding only `SHA256SUMS` itself. Verification does not embed its own hash or the checksum-manifest hash, so there is no circular checksum. The inventory CSV has quoted multiline descriptions: it contains 723 data records, not the physical `wc -l` line count. No large raw artifacts were copied. No upload, commit, push, Ticket, MR or independent review was requested or performed.
