# Changelog

Every change shipped from this repository must be recorded here, including code,
documentation, configuration, tests and repository automation. Add an entry in
the same commit or pull request as the change. Use the actual change date and
link related commits where available; do not invent released version numbers.

## Unreleased

## [0.3.43](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.42...v0.3.43) — 2027-01-02

- Let prepared reviews verify fixes for prior findings on supplied source paths. Reject duplicate thread identifiers, out-of-scope paths and review history on indexing or inspection requests. Add regression tests for these boundaries.

## [0.3.42](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.41...v0.3.42) — 2027-01-01

- Export, inspect, index and review filtered source manifests with the new `prepared` command. Reports identify the source provider and instance. The engine can review the supplied files without remote credentials.
- Keep tenant and repository information on paged index manifests. Test source exclusions and the reported revision and provider instance.

## [0.3.41](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.40...v0.3.41) — 2026-12-30

- Index eligible pinned files up to 8 MiB. Recheck files omitted by older size limits, bound concurrent reads and line buffering, and retain the smaller limit for review caches and auxiliary reads.

- Batch pinned Git object transfers and local reads. Apply configured parallel document embedding to review snapshots, isolate gateway retries, report scan and embedding progress for deltas, and reuse verified file mappings across reviews of the same base without changing the published index.

## [0.3.40](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.39...v0.3.40) — 2026-12-29

- Preserve the published priority of continuing findings unless verification confirms a material change in impact and cites the causal edit. Include the prior priority in reports for publishers.

## [0.3.39](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.38...v0.3.39) — 2026-12-29

- Preserve completed review work when an individual change exceeds the model input limit. Split on source lines, report gaps in coverage and continue with the remaining changes.
- Retry interrupted Qdrant writes for immutable index chunks up to three times using the same embeddings and point IDs. Keep manifest publication single-attempt.
- Add regression tests for partial reviews, budget limits, interrupted writes and retry boundaries.

## [0.3.38](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.37...v0.3.38) — 2026-12-28

- 2026-12-28 — Update the locked versions of `anyhow` to 1.0.105, `aws-smithy-runtime-api` to 1.22.0, `aws-smithy-types` to 1.10.1, `sha2` to 0.11.3 and `clap` to 4.6.10, including its builder and derive dependencies.
- 2026-12-28 — Build the engine Docker image with Rust 1.100.1 on Debian Bookworm.
- 2026-12-28 — Run the concurrent Qdrant indexing test in a separate Tokio task and fail after 30 seconds if it stalls. Keep checking that both revisions share each embedding exactly once.

## [0.3.37](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.36...v0.3.37) — 2026-12-27

- 2026-12-27 — Prioritize nearby implementation code in semantic and literal searches, including partial clones where generated metadata can crowd out source files.
- 2026-12-27 — Run the final evidence check alongside nonblocking P3 findings. Preserve verified findings and explain unresolved questions in the report and GitHub summary. Add regression tests for retrieval, review decisions and localized questions.

## [0.3.36](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.35...v0.3.36) — 2026-12-27

- 2026-12-27 — Recover omitted incremental review ranges from the pinned Git delta. Fall back to the full review when the requested ranges cannot be verified. Add regression tests for large files, edit boundaries and fallback behavior.

## [0.3.35](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.34...v0.3.35) — 2026-12-27

- 2026-12-27 — Keep the standard @inkspectbot follow-up command for the renamed GitHub App.

## [0.3.34](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.33...v0.3.34) — 2026-12-27

- 2026-12-27 — Allow quoted API key prefixes and validation patterns in local snapshots. Keep rejecting keys with partial or complete values. Add regression tests for both cases.
- 2026-12-27 — Use the current default HTTPS client for Amazon Bedrock and remove the legacy Rustls client from the SDK dependency graph.

## [0.3.33](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.32...v0.3.33) — 2026-12-27

- 2026-12-27 — Compare verified findings across files when they share at least two source excerpts covering at least half the smaller citation set. Merge only when the reviewer confirms that one correction resolves both findings.

## [0.3.32](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.31...v0.3.32) — 2026-12-25

- 2026-12-25 — Retry interrupted Qdrant writes for PR vectors up to three times with increasing delays. Reuse the same vectors and point IDs on every attempt.
- 2026-12-23: Reject redirects when fetching missing source files, matching the existing clone settings.
- 2026-12-22 — Enable Agentic semantic search for documentation-only changes while keeping them in the primary review. Search verified repository sources during the final evidence check within the existing query and lookup limits. Test Markdown follow-ups, stale results, repeated evidence and fallback to literal search.

## [0.3.31](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.30...v0.3.31) — 2026-12-22

- 2026-12-22 — Run Rust CI on Linux only. Keep the release build and version checks on main.
- 2026-12-22 — Run the final evidence check on eligible Agentic follow-ups and reviews with prior findings. Recognize lowercase names from inline code in the patch. Cover documentation attribution, missing evidence, exhausted lookups and preservation of verified thread resolutions.

## [0.3.30](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.29...v0.3.30) — 2026-12-22

- 2026-12-22 — Compare verified hybrid findings on adjacent lines when both cite the same source excerpt covering those lines. Merge evidence only when one correction resolves both findings.

## [0.3.29](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.28...v0.3.29) — 2026-12-21

- 2026-12-19 — Keep the final evidence check available after both discovery rounds when the host still permits source reads. Test nearly exhausted and fully exhausted discovery rounds and enforce the host limit.

## [0.3.28](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.27...v0.3.28) — 2026-12-21

- 2026-12-21 — Build PR context from changed paths when the current or archived index matches the merge base. Keep deletions, renames and concurrent reviews isolated. Compare the full file tree if no matching index is available.

## [0.3.27](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.26...v0.3.27) — 2026-12-19

- 2026-12-19 — Add a final evidence check for Agentic reviews with one unanswered question and no findings. Verify quoted source at the reviewed revision and follow Rust parsers into checksum-verified offline dependencies. Cover BOM-prefixed manifests, missing evidence and exhausted budgets.

## [0.3.26](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.25...v0.3.26) — 2026-12-19

- 2026-12-19 — Add optional parallel file reads and embedding batches for full repository indexing. Keep serial execution by default, preserve saved chunks and publish the index only after all writes succeed. Cover concurrency limits, interrupted batches and out-of-order results with tests.

## [0.3.25](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.24...v0.3.25) — 2026-12-18

- 2026-12-18 — Compare verified hybrid review findings across overlapping line ranges, including findings whose IDs changed during verification. Merge evidence when the same fix resolves both reports. Cover separate defects on the same line and invalid comparison responses with regression tests.

## [0.3.24](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.23...v0.3.24) — 2026-12-18

- 2026-12-18 — Recognize Rattle source and specification files. Inspect unfamiliar text formats for code during local review, indexing and pinned source lookup. Test small edits, ignored paths, binary content and sensitive files.
- 2026-12-18 — Supplement eligible agentic PR reviews with bounded before-and-after snapshots and a separate diff pass. Verify proposals together, check explicit contracts and consolidate repeated diagnoses after verification. Test that a verified snapshot finding reaches the exported report.

## [0.3.23](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.22...v0.3.23) — 2026-12-18

- 2026-12-18 — Find matching files missing from partial clones using the review's index, then verify the source at the reviewed commit. Added regression tests for unchanged renderers, stale indexes and unrelated matches.

## [0.3.22](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.21...v0.3.22) — 2026-12-17

- 2026-12-17 — Price each verification call using the model route recorded by the local broker. Apply the same rates when reading usage history and cover the most expensive configured route when reserving a hard budget. Document receipt tags and test mixed routes, cache usage and long inputs.

## [0.3.21](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.20...v0.3.21) — 2026-12-16

- 2026-12-16 — Allow 315 seconds for a verification model response while retaining the existing local broker deadline. Report timeouts without replaying an uncertain request.

## [0.3.20](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.19...v0.3.20) — 2026-12-16

- 2026-12-16 — Read and search pinned source files up to 8 MiB during reviews while keeping the 512 KiB indexing limit. Preserve exact line ranges and check the whole file before returning excerpts.
- 2026-12-16 — Accept a single redundant closing brace after a fully decoded agentic review. Reject malformed findings, appended actions and trailing prose.

## [0.3.19](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.18...v0.3.19) — 2026-12-16

- 2026-12-16 — Bump the patch version for the review worker release. The Rust engine retains the review behavior of v0.3.18.

## [0.3.18](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.17...v0.3.18) — 2026-12-16

- 2026-12-16 — Bump the patch version for the review worker release. The Rust engine retains the review behavior of v0.3.17.

## [0.3.17](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.16...v0.3.17) — 2026-12-16

- 2026-12-14 — Add the ReviewBench Docker image and CLI adapter for full Agentic PR reviews from mounted Git objects. Support trusted indexed hosts and include final P0–P3 severity in finding messages. Test source lookup, independent verification, PR identity checks and findings export. Document local validation and portal setup.

## [0.3.16](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.15...v0.3.16) — 2026-12-16

- 2026-12-16 — Bump the patch version for the review worker release. The Rust engine retains the review behavior of v0.3.15.

## [0.3.15](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.14...v0.3.15) — 2026-12-15

- 2026-12-15 — Run Agentic discovery, semantic retrieval and independent verification on follow-up reviews. Preserve mapped diagnoses and validate resolution anchors. Group related files when splitting oversized requests.

## [0.3.14](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.13...v0.3.14) — 2026-12-14

- 2026-12-14 — Support native GitHub suggestions on a verified edit range overlapping the finding while preserving its identity and evidence.

## [0.3.13](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.12...v0.3.13) — 2026-12-14

- 2026-12-14 — Verify claimed fixes against the current revision and preserve independent severity assessment for deferred findings and accepted risks.

## [0.3.12](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.11...v0.3.12) — 2026-12-14

- 2026-12-14 — Allow local verification brokers to signal progress while waiting for capacity. Keep the idle timeout and active exchange deadlines, and record queue progress without replaying a model request.

## [0.3.11](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.10...v0.3.11) — 2026-12-14

- 2026-12-14 — Support larger parallel source requests in one Claude Code session. Validate each metered turn before delivery and allow one format correction within existing budgets. Record rejection reasons and retain the unverified candidate list when private context capture is enabled. Document and test compatibility, incomplete submissions and budget limits.

## [0.3.10](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.9...v0.3.10) — 2026-12-14

- 2026-12-14 — Ask the CLI verifier for an independent impact rating on each confirmed finding. Recompute the review decision from final severities and keep scores and diagrams when only ratings change.

- 2026-12-14 — Render GitHub summary sections with finding IDs. Keep the complete report and omit inline details from directly published review bodies.

## [0.3.9](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.8...v0.3.9) — 2026-12-14

- 2026-12-14 — Remove candidate-based verification output limits. Allow a compact final submission after a metered cutoff and stop publication on failed CLI sessions. Use consistent GitHub outcome headings and preserve hyphenated inline identifiers.

## [0.3.8](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.7...v0.3.8) — 2026-12-14

- 2026-12-14 — Send all findings from a full Agentic review to one independent Claude Code session when configured. Include bounded repository context up front and keep model verdicts independent of citation and patch formatting. Test tool permissions, spending limits, source links and final rendering.
- 2026-12-14 — Find multiple uses and nearby dependencies of a symbol in Agentic reviews. Search opened head files even when a partial clone's earlier search missed them. Keep source IDs and excerpts within the existing tool budget.
- 2026-12-14 — Request evidence before a first-turn Agentic abstention. For an early submission with no findings, search for missing repository context within the existing allowance. Preserve unresolved decisions on misses and test recovery, misses and repeated uncertainty.
- 2026-12-14 — Keep optional verification gaps in the full report without marking completed, covered reviews as incomplete. Preserve simple inline identifiers in summaries and test both blocking and nonblocking messages.
- 2026-12-14 — Let Agentic verifiers request a targeted source read or search for library behavior using existing repository and dependency evidence on the normal retry. Document and test both requests.
- 2026-12-14 — Compare changed dispatch and fallback behavior in Agentic reviews. Keep cited callers and consumers together during verification and check previous implementation quotes against the pinned base revision separately from current source.

## [0.3.7](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.6...v0.3.7) — 2026-12-13

- 2026-12-13 — Prioritize changed embedded scripts and reuse verified dependency methods for missing evidence. Allow up to 20 independently checked citations for multi-step findings.
- 2026-12-13 — Retain short import sections when clipping source and preserve Rustdoc citation ranges across empty documentation separators.
- 2026-12-13 — Investigate data conversions at API, storage and runtime boundaries even in single-part Agentic reviews. Keep related source excerpts together across verification retries.
- 2026-12-13 — Support offline Rust string conversion evidence from an optional operator-managed crate cache. Verify archive checksums against the pinned Cargo.lock before reading source.

## [0.3.6](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.5...v0.3.6) — 2026-12-13

- 2026-12-13 — Keep score explanations consistent in the score table and improvement prompt. Use a verified finding title when the full reason and location exceed the display limit.
- 2026-12-13 — Distinguish stable platform semantics from external contracts in Agentic discovery and verification. Keep exact source checks for every priority.
- 2026-12-13 — Keep an independent current-flow diagram when reassessment omits it. Label scores with partial verification in GitHub and full reports, including reviews with no confirmed findings.

## [0.3.5](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.4...v0.3.5) — 2026-12-12

- 2026-12-12 — Search the repository index for missing verification evidence and follow unambiguous source references in documentation. Check excerpts against the reviewed commit.
- 2026-12-12 — Retain a narrower Agentic finding when the evidence proves a smaller impact at the same location. Reassess the report using the verified claims.
- 2026-12-12 — Withhold scores when no findings survive and verification gaps remain. Keep the summary and diagram available.

## [0.3.4](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.3...v0.3.4) — 2026-12-12

- 2026-12-12 — Let Agentic verification include a small GitHub suggestion for a confirmed finding when every original line matches the reviewed diff. Keep findings with unusable optional edits.

## [0.3.3](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.2...v0.3.3) — 2026-12-12

- 2026-12-12 — Accept a single final JSON-fenced review after introductory prose. Reject competing payloads and trailing text without retrying the model.
- 2026-12-12 — Consolidate repeated verified diagnoses on overlapping changed lines before scoring and publication. Keep the higher priority and preserve distinct problems at the same location.
- 2026-12-12 — Accept structured lists of score improvements when each item points to a retained finding on a visible edit. Keep the report format unchanged.
- 2026-12-12 — Tie PR score deductions to actionable findings at the cited edit. Independently check Agentic P3 suggestions once and drop unsupported suggestions without a coverage warning.
- 2026-12-12 — Keep the GitHub overview distinct from the findings section on partial reviews. Avoid repeating finding titles when no descriptive assessment is available.

## [0.3.2](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.1...v0.3.2) — 2026-12-12

- 2026-12-12 — Search locally available files in partial clones without fetching the entire tree. Distinguish incomplete evidence searches from Git failures and record sanitized diagnostics.

- 2026-12-12 — Restore validated behavior diagrams in Agentic submissions. Refresh missing scores and PR summaries from bounded diff excerpts after verification, preserving coverage gaps and excluding rejected findings.

## [0.3.1](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.3.0...v0.3.1) — 2026-12-12

- 2026-12-12 — Clarify where Agentic submissions put the review language. Accept a single sibling localization object, including one extra closing brace before it, while preserving source verification and rejecting mixed actions.

## [0.3.0](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.2.4...v0.3.0) — 2026-12-12

- 2026-12-12 — Verify Agentic P0, P1 and P2 findings individually against pinned source. Preserve P3 references and replace stale summaries and scores after removing unsupported candidates.

- 2026-12-12 — Cache PR fragment embeddings in Qdrant for reuse across attempts and commits. Rebuild the allowed set from the pinned diff. Agentic can search that set and verified repository sources on demand, with bounded tool output and usage counters.

- 2026-12-12 — Discard simulated continuations after tool requests and use at most one remaining Agentic turn for a malformed response. Never replay invalid model output.

- 2026-12-12 — Reuse the pinned fragment vector for an explicitly throttled supplementary search in Classic and Agentic reviews. Keep reranking and source validation.
- 2026-12-12 — Add opt-in Classic and Agentic strategies for token-planned PRs. Classic reviews each fitting diff in one pass. Agentic can request bounded source reads and submit findings with engine-assigned source IDs. The default strategy remains Current.
- 2026-12-12 — Limit optional focus passes to relevant diff windows, skip redundant implementation lookups, and cache repeated system instructions for eligible Bedrock reviews.
- 2026-12-12 — Share overlapping source excerpts between two verification candidates while checking each verdict against its own source indices and changed lines.
- 2026-12-12 — Resolve unique verification quotes at their actual source lines. Require an exact line number for repeated matches and retain the changed-location check.
- 2026-12-12 — Recover a surplus closing brace after a complete code fix before verification or the end of a finding. Accept a single terminal verification verdict after prose, retain source checks, and classify unrecoverable review schemas as invalid model responses.
- 2026-12-12 — Include visible added-line ranges in the final PR assessment to ground score deductions in partial excerpts.
- 2026-12-12 — Use model-suggested source identifiers during evidence selection. Allow an exact line number to disambiguate repeated quotes and one budgeted recheck for a completed verdict with invalid citations.
- 2026-12-12 — Recover off-diff PR symptoms from verified causal edits, distinguish empty context from lost supporting code, and record rejection reasons in the usage journal.
- 2026-12-12 — Require actionable PR score deductions tied to visible edits and check security deductions against finding locations.

## [0.2.4](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.2.3...v0.2.4) — 2026-12-11

- 2026-12-11 — Remove the incomplete-check outcome from GitHub publication labels. Detailed reports retain coverage and verification notes.

## [0.2.3](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.2.2...v0.2.3) — 2026-12-11

- 2026-12-11 — Keep unproven candidate findings as optional verification notes. A completed evidence check with insufficient evidence can now pass CI when the review covered the changes and found no blocking issues.

## [0.2.2](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.2.1...v0.2.2) — 2026-12-10

- 2026-12-10 — Generate the PR summary, intent alignment and quality and security scores from the reviewed changes when verification removes the preliminary assessment.
- 2026-12-10 — Preserve the verified report if the final assessment request fails or exceeds the remaining review budget.
- 2026-12-10 — Identify truncated assessment excerpts and skip model setup when an empty-findings PR report already has scores and intent alignment.

- 2026-12-10 — Use the version tag alone as the GitHub Release title.

## [0.2.1](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.2.0...v0.2.1) — 2026-12-10

- 2026-12-10 — Show findings or a no-findings result in completed PR comments along with available intent alignment, scores and diagrams. Keep verification gaps and coverage notices in the full report.

- Use the Cargo package version in the CLI and review reports. Publish versioned builds from main as GitHub Releases.

- 2026-12-10 — Plan follow-up retrieval and review calls from the verified previous revision’s diff and the source needed to recheck earlier findings.

- 2026-12-10 — Show the rerun command only on the last inline finding published in each GitHub review.

- 2026-12-10 — Verify every finding (P0–P3) against cited source before publication and link verified source ranges to each finding through structured evidence records. Keep unresolved candidates as verification gaps and remove contradicted findings from the report.

- 2026-12-10 — Use the configured source context allowance, prioritize verified implementation excerpts, and revisit changed files with relevant supporting code while the review budget allows. Check migrations, updates of existing resources and semantic input validation.

- 2026-12-10 — Show `@inkspectbot review again` in GitHub finding comments for the standard installation.

## [0.2.0](https://github.com/inkspect-code-review/inkspect-code-review-engine/compare/v0.1.0...v0.2.0) — 2026-12-07

- 2026-12-06 — Reassess legacy dismissals against current code, keep findings backed by a new edit with their current advice and historical confirmations (by reference or exact diagnosis) with their full published advice, verify reworded continuing diagnoses by their published reference and mapped site, bound historical review context, retain findings at distinct sites, share causal ranges across batches and use full review scope when a target range cannot be verified.

- 2026-12-06 — Pass PR feedback to each review batch for reassessment against current code. Scope follow-up findings to edited lines, previously reported diagnoses, or cross-file effects with a verifiable source line.

- 2026-12-05 — Accept PR-scoped false-positive feedback verified for the current revision and omit recurring findings at their mapped location.

- 2026-12-05 — Review suggestions now explain missing preconditions and how to verify them. Findings retain their severity when the proposed fix is uncertain. The output schema marks the inline patch as optional and requires its omission when a necessary fix precondition is unresolved.

- 2026-12-05 — Record structured engine errors and deliver sanitized failure events to optional webhook and file destinations.

- 2026-12-04 — Reserve independent main finding files for focused passes and require a source connection for discretionary follow-ups.

- 2026-12-04 — Select each focused PR pass from the updated report and remaining changes. Include known findings from supporting files when checking related paths.

- 2026-12-04 — Trace ownership, failure exits and independent sibling fixes in focused PR reviews, using referenced changed files as supporting evidence.

- 2026-12-04 — Add optional focused passes over related PR changes before rendering one report. A host-supplied spend threshold controls admission of additional calls.

- 2026-12-02 — Retrieve relevant workspace passages from changed paths and diff lines while retaining always-included review rules.

- 2026-12-02 — Apply base-revision REVIEW.md criteria to PR changes under each directory and link verified rule lines in findings. Accept optional workspace review context independently.

- 2026-12-02 — Generate repository descriptions from a varied sample of eligible files at the indexed revision, including projects without a README or package manifest. Respect repository ignore rules when sampling.

- 2026-12-02 — Share immutable chunk vectors across concurrent repository revisions and size embedding batches for gateways that can route around throttling.

- 2026-12-01 — Process large repository indexes and PR hunk indexes in batches without a fixed total chunk count. Support worker-supervised progress deadlines.

- 2026-11-29 — Generate review headings and GitHub labels in the selected PR language with the first review response, including Turkish.

- 2026-11-28 — Render the entire PR review in its selected language, including findings, scores, coverage notes and inline comments.

- 2026-11-28 — Write review prose and diagram labels in English or the language of the pull request title and description.

- 2026-11-27 — Scale the retained model response size for larger output token allowances.

- 2026-11-27 — Keep indexing progress accurate while saving, reusing, or resuming partial batches across files.

- 2026-11-28 — Render the complete pull request review in the selected language, including findings, scores, coverage notes and inline comments.

- 2026-11-27 — Emit an activity receipt when a review starts preparing its repository index, including the indexed revision when known.

- 2026-11-27 — Render PR diagrams vertically by default, with diamonds for decisions and distinct colors for decisions and issues. Hosts can select a horizontal layout.

- 2026-11-27 — Batched PR reviews with required indexed context now prepare the index for the reviewed commit before inference. Concurrent reviews keep their own file lists and can reuse unchanged vectors from the shared repository index.

- 2026-11-27 — Support resumable bounded index batches and incremental repository snapshots.

### 2026-11-26

#### Changed

- Document the local review path from snapshot to output and the unit tests for finding validation.

- Add a local review quick start and move advanced workflows into the usage guide.

### 2026-11-25

#### Changed

- Build repository snapshots incrementally from the pinned Git tree. Unchanged chunks share existing vectors, and searches and source citations use only the chunks in the selected snapshot.

#### Fixed

- Resume indexing from persisted chunks and retain prior snapshots for verified review context. Optional retrieval failures allow review of the pinned diff.

## [0.1.0](https://github.com/inkspect-code-review/inkspect-code-review-engine/releases/tag/v0.1.0) — 2026-11-24

### 2026-11-23

#### Changed

- Pace document embedding batches against a rolling token budget shared by worker jobs, and pause them on provider throttling.

- Use a temporary review index to match changed code against PR documents and verified repository context in token-planned reviews.

- Summarize large, newly added validation JSON results in token-planned reviews. Check candidate findings against the original diff before publishing.

- Give the fix verifier the final line count of each changed file so it can cite valid evidence ranges.

### 2026-11-22

#### Changed

- Show code quality and security scores alongside their rationales in a table in the review summary.

#### Added

- Offer GitHub's native commit suggestion for concrete fixes that match the selected lines of a pull request.

#### Fixed

- Split a rejected review fragment down to individual diff lines before skipping it, preserving source coordinates.
- Report a distinct failure code when the next review request exceeds the remaining inference budget.
- Enforce the configured inference budget across all token-planned review requests.

### 2026-11-21

#### Fixed

- Allow reviews with an unlisted OpenAI model to split the input when the provider reports a context limit.
- Retain verification gaps and incomplete coverage across review batches, giving blocking findings precedence in the combined decision.

#### Added

- Timestamp engine receipts and record revision checks, checkout preparation and report assembly.

### 2026-11-20

#### Added

- Reassess supplied prior findings during PR review and return a specific explanation and changed source line for each verified repair.

### 2026-11-17

#### Fixed

- Require a separate, evidenced assessment of subsequent state transitions before accepting a repair, so initial-trigger closure alone cannot authorize publication.

- Verify larger repair candidates with exact numbered change context for supporting files; unchanged spans are checked locally and candidate receipts still bind every byte.

#### Added

- Accept an explicit, bounded file-path scope for independent candidate verification while preserving containment, content checks, and default repair restrictions.

### 2026-11-15

#### Added

- Optional strict indexed review mode that refreshes stale revisions and fails on
  retrieval errors, plus an operator limit on index embedding input bytes.
- Durable review scope, index revision and selected context location receipts,
  with atomic progress while indexing during review. No source bodies in receipts.

### 2026-11-12

#### Added

- Independent repair verification with source evidence, candidate-bound receipts,
  bounded refinement attempts, and explicit reporting when no safe repair exists.
- Atomic indexing progress snapshots with file and chunk counters.

#### Changed

- Replace Python setup and launcher scripts with native Rust `setup`,
  `with-provider` and `prepare-job` commands and a small shell build wrapper.
  Keep direct-provider keys on a private pipe to the review subprocess, preserve
  setup-only behavior and private config permissions, and update local, Docker,
  agent and CI instructions. Move setup regression coverage into Cargo tests.
- Reuse saved review repair instructions and record generation and verification
  usage separately, with operation-wide request and cost limits.
- Serve source ranges and retrieval results from validated saved index snapshots
  without requiring a new repository checkout.

### 2026-11-06

#### Added

- Inline before/after snapshot reviews for agent and editor integrations, with
  task acceptance criteria, verified source citations and explicit client-test
  provenance. Missing evidence and runtime-only criteria stay unverified; no
  repository access or project execution is required. Added regression coverage
  for input digests, unsafe paths, unsupported assessments and incomplete scope.

### 2026-10-30

#### Added

- An AI-agent setup guide and helper that prepares private local configuration,
  checks/builds prerequisites, and runs a review only with `--run`. Added setup
  and key-handling regression tests and linked the workflow from the README.
- A starter `.inkspectignore` policy for build outputs, local credentials and
  key material, with parser coverage and instructions for adapting it without
  overwriting existing rules. Excluded Python bytecode caches from Git.
- Direct OpenAI, Anthropic and Google provider support, with credentials delivered
  through stdin and measured token usage. Added bounded repair proposals through
  `service --mode fix`; applying or publishing them remains an integration concern.
- Standalone installation, provider configuration and first-review instructions,
  generic example files, and light/dark Inkspect logo assets.
- Local reviews for Git working trees and ordinary source folders, with no GitHub
  account required. Includes uncommitted/untracked changes, deletions and an
  optional local comparison revision via `--base`; local source remains unchanged.
- Local-review regression tests for exclusions, line locations, staged/untracked
  changes, clean and unborn repositories, symlinks, secrets and size limits.
- A non-root Docker image and Compose services for the engine and optional Qdrant.
  No PostgreSQL dependency or service is included.
- MIT licensing, contribution/security/support/community guides, issue forms and
  a pull-request checklist. Added Linux/macOS CI, pull-request title validation,
  and Dependabot configuration for Cargo, Actions and Docker.

#### Fixed

- Local Git review in containers now trusts only the explicitly selected project
  root when the bind mount's ownership differs from the runtime user; global Git
  trust settings are not changed.

#### Changed

- Prepared a clean public repository with a single initial commit, generic
  examples and a GitHub noreply commit identity. Removed obsolete commit links.
- Renamed the package and executable from `inkspect-rust-engine` to
  `inkspect-engine`; updated commands and container entrypoints. Local reports
  identify a snapshot and omit the hosted dashboard link.
- Established `type(scope): short imperative description` for commit subjects
  and pull-request titles, with matching squash-merge settings.
- Rebuilt this changelog from actual history and established a mandatory changelog
  entry for every future shipped change, including documentation and maintenance.

### 2026-10-29

#### Changed

- Improved related-code selection with file diversity, cross-query deduplication,
  relevance filtering, source/test relationships and bounded context allocation.
- Expanded provider-usage auditing and preserved the exact pre-provider review
  context, including the selected retrieved chunks. Added retrieval and audit
  regression tests.

### 2026-10-28

#### Added

- Initial Rust review engine: GitHub PR snapshot verification, temporary cloning,
  structured diffs, repository context retrieval, one review-model call, finding
  validation, Markdown/JSON reports and optional inline PR comments.
- Integration operations for indexing, context retrieval, source reads and
  repository descriptions, with engine-authored report presentation.
- Documentation of the review pipeline, indexing, prompt boundaries, configuration
  and module responsibilities.

#### Changed

- Removed repository-specific test configuration and kept generic examples for
  users to adapt to their own repositories.

#### Fixed

- Corrected `.inkspectignore` line counting when the file has no trailing newline.
