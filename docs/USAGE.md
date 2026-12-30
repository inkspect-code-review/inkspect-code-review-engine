# Review engine guide

## 1. Install the engine

These examples use a macOS or Linux terminal. Windows users can follow them in
WSL with a Linux toolchain.

Install these tools first:

| Tool | Why you need it |
| --- | --- |
| Rust **1.94.1 or newer**, including Cargo | Builds the engine. |
| Git | Downloads repository contents for review. |
| GitHub CLI (`gh`), optional | Only needed for the GitHub PR examples. Local reviews do not need it. |
| A native C/C++ build toolchain and CMake | Builds native dependencies if required by your platform. |

Check your installations:

```sh
rustc --version
cargo --version
git --version
gh --version
```

Download the repository and build the executable:

```sh
git clone https://github.com/inkspect-code-review/inkspect-code-review-engine.git
cd inkspect-code-review-engine
cargo build --release --locked
./target/release/inkspect-engine --help
```

The first build downloads and compiles dependencies, so it can take a while.
Run the remaining examples from this repository's root directory.

## 2. Connect GitHub

Skip this section for local reviews.

Sign in with an account that can access the repository you want to review:

```sh
gh auth login --hostname github.com
export INKSPECT_GITHUB_READ_TOKEN="$(gh auth token --hostname github.com)"
```

The engine uses this token to read PR details and fetch source files. If you use
a fine-grained token instead, grant access to the selected repository with
**Contents: read** and **Pull requests: read** permissions. Supply it through your
shell or secret manager as `INKSPECT_GITHUB_READ_TOKEN`.

For your first run, leave `publish_inline_comments` set to `false`. This saves a
local report without posting a review to GitHub.

## 3. Create your configuration

```sh
mkdir -p .local
chmod 700 .local
cp examples/host.example.json .local/host.json
```

Open `.local/host.json` in your editor. It controls the model and resource limits;
it is **not** where you put API keys.

| Setting | What to put here |
| --- | --- |
| `model_region` | The AWS region for Bedrock reviews. Ignored for direct-provider reviews below. |
| `model_id` | A Bedrock model or inference profile ID your AWS account can invoke. Ignored for direct-provider reviews. |
| `model_max_output_tokens` | Maximum response length. The example starts at `8192`; your model must support it. |
| `timeout_seconds` | Maximum duration of the whole review. The example allows 30 minutes. |
| `retrieval.content_bytes` | `0` in the example: start without a vector database or embedding calls. |
| `retrieval.max_files` | Also `0` in the example. Enable both retrieval limits when adding repository context. |
| `sandbox.clone_mib` | Maximum temporary clone size, in MiB. The example uses `500`. |
| `sandbox.containerize` | Keep `false`. The built-in container clone mode is not implemented in this release. |

The other retrieval fields can stay as supplied while retrieval is disabled.
The `sandbox.runtime`, `image`, CPU, memory and PID fields do not enforce container
limits in host mode. Use your own runner/container limits for server deployments.

## Review a local project (no GitHub required)

After copying the host config, choose your provider as described below. For
Bedrock, use:

```sh
./target/release/inkspect-engine local \
  --config .local/host.json \
  --repo /absolute/path/to/your-project \
  --out .local/report.md
```

For OpenAI, Anthropic or Google, use the native `with-provider` command in
Option B. You do not need a GitHub token, PR, job JSON, Qdrant
or PostgreSQL for local reviews.

| Folder | What gets reviewed |
| --- | --- |
| Git working-tree root with commits | Current on-disk changes against `HEAD`, including staged changes as they exist on disk, unstaged changes, untracked files and deletions. |
| Git working tree with no commits | Eligible tracked/untracked source files as a first snapshot. |
| Ordinary folder without `.git` | Eligible source files, treated as an initial snapshot. |

To include committed changes on a branch, specify a local comparison point:

```sh
./target/release/inkspect-engine local \
  --config .local/host.json --repo /absolute/path/to/your-project \
  --base main --out .local/report.md
```

`--base` compares the **current working-tree contents directly against that
local commit or branch**; it does not fetch a remote or compute a merge base.
If you want merge-base semantics, resolve that commit yourself and pass its SHA.
Use the Git working-tree root for Git-aware mode. A nested directory without
its own `.git` is treated as an ordinary folder.

Local mode never stages, commits, checks out, fetches, or publishes files. It
reads a snapshot; later edits are not part of the saved report. A clean working
tree produces a report without a model call. It does not review intermediate
staged content that you have subsequently overwritten in the working tree.

Local `.inkspectignore` rules come from the current folder. Git mode also omits
Git-ignored untracked files. Plain-folder mode uses `.inkspectignore` and built-in
source filters, **not `.gitignore`**. Hidden paths, symlinks, common generated and
sensitive paths are skipped. Binary, non-UTF-8, oversized selected files and
obvious secret markers stop the review before a model call. These checks are not
a complete secret scanner.

Each review is limited to 200 changed source files, 128 KB per source file and
512 KB of combined before/after source. Narrow the folder or add exclusions when
a limit is reached. Local mode currently uses the diff/snapshot only; Qdrant
retrieval is available for GitHub PR reviews, not local snapshots.

## 4. Choose a pull request

Replace `YOUR_ORG/YOUR_REPO` and `123` with your repository and PR number:

```sh
export REVIEW_REPOSITORY="YOUR_ORG/YOUR_REPO"
export REVIEW_PR="123"
```

Run this block to create `.local/job.json`. It asks GitHub for the repository ID
and current commit IDs, so you do not need to copy them by hand:

```sh
./target/release/inkspect-engine prepare-job \
  --repository "$REVIEW_REPOSITORY" --pull "$REVIEW_PR" \
  --out .local/job.json
```

This uses your authenticated `gh` CLI against github.com. The output is private
(mode 0600); an existing job is never overwritten. To refresh a job, choose a
new `--out` path or remove the old job first. The parent directory must be private
(mode 0700). `--tenant` defaults to `my-local-workspace`.

A *merge base* is the common commit from which the two branches diverged. The
engine reviews changes between that commit and the PR's current head.

`tenant_id` is your own workspace label, used to separate indexed context. It
does not need to come from an Inkspect account. Keep it stable for the same
workspace, and use separate labels for unrelated tenants.

Hosts can pass active PR comments in `finding_feedback` on every review of the
same pull request. Each entry identifies the original finding, its revision
(`original_head`), its path and inclusive lines, the thread ID and the verbatim
participant feedback. A host may also supply `current_location` and
`previous_code` when it can map the anchor. The review model receives the
history even if the anchor moved, disappeared or belongs to a different file
from the current review batch. It evaluates the explanation against the current
code. A historical comment alone cannot automatically suppress a new finding.

Hosts can pass `dismissed_findings` for prior false positives on the same PR.
Each entry carries a thread ID, path, inclusive current line range (`start` and
`end`), original title and reason, and the participant's feedback. The host
verifies the revision comparison and maps the range before supplying an entry.
For an edited range, `previous_code` requests a fresh check against current
source. The model checks whether the dismissal still applies. A finding it reports after reassessment remains eligible even when its wording matches the original.

To add review focus, edit `review_notes`, for example:

```json
[{ "author": "reviewer", "body": "Focus on error handling and missing tests." }]
```

### Choosing a PR review strategy

The trusted host can select a strategy for PR reviews. Existing hosts
default to `current`. The two experimental strategies require
`token_planned_review`. For example, set these fields in the host configuration.

```json
{
  "token_planned_review": true,
  "review_strategy": "agentic"
}
```

| Strategy | Behavior |
|---|---|
| `current` | Standard pipeline with optional focus passes, independent verification and final assessment when needed. |
| `classic` | One model call per fitting diff, with retrieved context and deterministic validation. This is a new baseline using the current prompt and report format. |
| `agentic` | One reviewer per fitting diff. It requests evidence and proposes findings. An independent verifier checks candidates, including nonblocking suggestions, before publication. |

Both experiments keep the normal exclusions, repository rules and any required
index preparation. When using the eager retrieval path, an explicitly
throttled supplementary query can reuse the original fragment vector
and still rerank the results. The journal records this as
`review.query_vector_reused`. A failed mandatory index build still stops
the review.

Both experiments split inputs that exceed the configured limits and skip
separate focus passes. Classic skips independent verification and assessment.
Agentic uses the same reviewer, retrieval tools and independent verification
for initial reviews, incremental reviews and jobs with prior threads. It
combines the parts before verification. When a request is too large, it
prioritizes keeping callers with unique definitions or explicit file
references, then groups files sharing distinctive identifiers. Size limits
can still separate related changes. All parts retain read access to the
eligible pinned source. Classic falls back to the current pipeline for
follow-ups and jobs with prior threads.
The strategy setting applies to hosted pull-request jobs. It does not switch
the local snapshot reviewer or the repair workflow.

The agent receives the diff with source IDs for runs of at most five added
lines. Its read-only requests can list eligible paths, read head or base
lines, read a diff window, search for literals, find identifier references,
or search tests and previously retrieved excerpts. Searches are bounded and
may miss references. Tests are read as source. No commands from the reviewer
are executed. A tool result is untrusted data.

Reference searches can return multiple ranges from one file. They prefer
definitions and uses over imports and comments. They can also include a
same-file helper or getter used by the matching definition. These are
lexical hints. Check the actual call path before relying on a match.
The reviewer searches files already opened at the pinned head even when
an earlier local search could only see part of the repository.

For a split review with tools available, the prompt asks the reviewer to
investigate an interaction across files before submitting. If the model
continues a valid request with a simulated result, the engine discards the
continuation and executes only the request. A submission must stand alone.
If an action is malformed and another turn has already been budgeted, the
engine requests one final submission using only the actual observations
and records `review.submission_retry`. This consumes a remaining turn.
Invalid final submissions fail the review.

When an essential fact is missing, the reviewer should request evidence
before submitting. If it immediately returns `needs_evidence` with no
findings outside the boundary investigation below, the engine can use the
last 320 bytes of its summary as a repository search query and look up a
quoted identifier. The semantic lookup excludes raw PR diff hits and
uses the existing query budget. The engine records
`review.early_evidence_lookup` with the number of supporting excerpts.
A miss keeps the original decision. New excerpts allow one final
assessment within the existing turn limit. A remaining essential gap
still marks the review incomplete.

Single-part Agentic reviews also request an investigation when added code
contains both a data conversion and a service, storage or runtime boundary.
The reviewer traces producers and consumers in both directions. A direct
submission on this first turn triggers bounded supporting reads when the
budget permits. Verification keeps prior source excerpts alongside new
evidence on retry, subject to the request limits.
For Rust changes the verifier can also read a sibling script referenced
by a literal `include_str!` alongside its host code. These reads use the
same pinned revision, ignore rules, file limits and secret checks.
When multiple scripts are included, a changed sibling takes precedence,
then one matching the host file stem. A host and script pair can satisfy
the initial investigation without a separate model call to choose paths.
The evidence still consumes a tool round and its byte and file allowances.

With repository retrieval enabled, the first excerpt-based Agentic verification call
for a P0–P2 candidate can request a specific missing fact. For example,
the model can ask how a library handles duplicate keys.

```json
{
  "status": "insufficient",
  "premise": "The result depends on how duplicate object keys are decoded.",
  "external_contract": true,
  "evidence": [],
  "missing_fact": "Which value does this decoder retain by default?",
  "missing_terms": ["json.loads", "object_pairs_hook"],
  "evidence_request": {
    "tool": "lookup_contract",
    "library": "CPython",
    "symbol": "json.loads"
  }
}
```

- `read_source` takes a repository-relative `path` and literal `term`.
  The verifier reads a small window of new lines from the filtered head.
- `lookup_contract` takes a `library` and `symbol` in any language.
  Both are search hints for repository sources, cached dependency
  implementations and semantic retrieval where available. The model must
  cite the changed code and independent evidence for disputed behavior.
  The tool does not download packages or consult external websites.

The verifier can spend up to three explicit tool requests per review and
one per eligible finding. New evidence uses the existing second verification
turn. P3 still receives only one check. The journal records the tool name
in `review.verification_tool` without logging the question or answer.

For optional offline Rust evidence, set `INKSPECT_CRATE_CACHE` to an absolute
directory of trusted, read-only crates.io archives named `name-version.crate`.
For restricted environments, builders can set `INKSPECT_DEFAULT_CRATE_CACHE`
at compile time. The runtime setting takes precedence. An empty runtime
setting disables the cache even if the binary has a default.
Use an operator-managed directory outside the reviewed checkout. Source
excerpts may be sent to the configured model. The engine reads the pinned
root `Cargo.lock` unless excluded. It skips ambiguous versions, mismatched
SHA-256 digests and archives larger than 2 MB. No package is downloaded,
unpacked to disk or executed. The initial resolver looks for explicit
`Type::try_from` calls with an imported type and an implementation of
`TryFrom<String>`. The reviewer must check the actual overload. Up to two
matches and nearby helpers can accompany the investigation. The verifier
checks quotes against the implementation. Repository citations point to
the corresponding lock entry. When a verifier requests missing methods
or iteration semantics, the same verified archive can supply bounded
implementation and documentation excerpts on the existing retry. Missing
evidence leaves the ordinary source checks in place. The verifier accepts
up to 20 citations and checks each quote. In Rust documentation excerpts,
a quote consisting entirely of doc lines may omit empty `///` separators.
The reported range preserves original line numbers.

The host retrieval limits can reduce the maximum of two tool rounds per
part, six requests per round and 24,000 serialized result bytes per round.
Zero retrieval bytes or files disables tool use. The planner checks space
and spending headroom for another turn before offering tools. On eligible
Bedrock hosts the immutable user prefix can be cached in the user role for
the duration of the review. Cache writes count toward provider usage.

When a single Agentic review part ends with one explicit evidence question
and no findings, the engine can make one final model call after discovery
and assessment. This check can use up to two additional lookups and
24,000 bytes within the remaining host retrieval and request budgets.
Exhausting the two discovery rounds alone does not disable this check.
With a repository index and remaining query allowance, the final check
can spend one lookup on a semantic search for the outstanding question.
It checks repository hits against the reviewed head before reranking and
excludes PR diff fragments from this search. Remaining lookups can search
for exact identifiers even if the semantic service is unavailable.
It can recognize lowercase names marked as inline code in the patch
even when the question omits the backticks.
For an imported Rust type parsed with `.parse::<Type>()`, it can also
trace `FromStr` and a direct dependency in the offline cache described
above. This lookup needs a unique lock entry and matching archive checksum
for each package. It does not resolve dependencies online.

The final call must explain the result and quote the new source. A parser
check needs quotes from both the entry point and the disputed behavior.
A clean supplemental pass alone cannot close a gap. Missing sources,
budget limits and unsupported answers preserve the original decision.
The same check applies to follow-ups and reviews with prior findings.
It can clear the current coverage gap without changing which prior
threads the reviewer explicitly verified as fixed. It does not open
external links to corroborate documentation. The journal records the
search method and fresh source count in `review.final_lookup` and the
outcome in `review.final_check`. Split reviews and reviews with candidates
keep their existing checks.

The model must cite an added-line ID for each finding. Unknown source
IDs cannot produce links. A source link establishes what the reviewer saw.
It does not independently establish the model's diagnosis. The reviewer
can include a structured diagram of the observed flow. Only verification
can supply an inline replacement patch in Agentic mode. Inspect
`review.reviewer_turn`, `review.tool`, `review.references_rejected` and
`review.reviewer_complete` alongside `model.usage` when evaluating a run.

### Independent checks in Agentic reviews

#### One CLI session per review with candidates

A trusted host can supply an `agentic_verifier` profile and a compatible
local broker for Agentic reviews. After combining the review parts,
the engine sends every candidate together, ordered by source location, to one
Claude Code print-mode session. The CLI receives descriptions, locations,
proposed remedies and the changed file list. Discovery ratings are withheld. It reads the pinned base and head through three read-only
tools, `Read`, `Grep` and `Glob`. The model uses high reasoning effort.
The session can use up to ten inference calls and 64 tool calls within the
review budget. The verifier leaves the output allowance to the provider
unless a hard operator budget requires reserving the configured output limit.
If the provider explicitly reports a metered output cutoff, the same session
can request one compact final submission within the remaining budget.
The engine checks each metered turn before forwarding it to the CLI.
One malformed turn per review can request a correction within the same
CLI session, call limit and budget. This includes duplicate IDs, missing
verdicts and batches larger than the runner accepts. The engine discards
the entire invalid turn and never retries ambiguous transport failures.
Older runners accept 16 parallel requests. New runners can advertise a
larger batch within the 64-tool session limit.
No candidates means no CLI process.

The verifier checks cumulative spend against `start_nano_usd` before each
new call. A local broker that switches models can set `receipt_pricing` on
the verifier profile. Each key is a request ID tag and each value uses
the same format as `pricing`. For example, a receipt ID of `route:large:123`
uses the `route:large` entry in preference to `route`. Unmatched receipts use
the default profile. Hard budget reservations cover the most expensive
configured route until the broker returns a receipt.

For each candidate, the model can confirm the finding, reject it as a false
positive or leave it uncertain. The engine checks that the returned IDs and
verdicts match the complete candidate list and the metered response. Each
JSON entry requests a short reason, decisive source ranges and a final
`severity` (P0–P3 for confirmed findings, null otherwise). Missing or invalid
confirmed ratings stop publication. The verifier rates the demonstrated
consequence independently. P2 requires a material failure. P3 includes
limited behavioral defects and concrete maintenance or testing costs.
A severity change alone updates the ordering and decision without a new
assessment call. A confirmed
finding may include a safe replacement or a narrower diagnosis. The engine publishes
only source links that correspond to complete lines returned in the session.
A missing or unusable link does not change a verdict. Distinct confirmed
findings remain separate even when their wording and source ranges overlap.
A patch still has to match the original lines before it becomes a suggestion.

When the CLI is required, a failed session or missing verdict fails the
review before publication. An explicit uncertain verdict remains a valid
result. Inspect `review.verification_session` for the runner, candidate count,
model requests, tool calls, output cutoffs, corrections, completion and
diagnostic code. Each `review.verification_rejected` event identifies the
failed format check and request number without recording source or claims.
When private context capture is enabled, `verification-candidates.json`
beside the context file holds the unverified findings before CLI processing.
This optional snapshot uses the same private permissions as the context.
An archive failure emits `review.candidate_snapshot_failed` and the review continues.
GitHub headings use the Inkspect name and localized review outcome.
A partial review cannot use the clean outcome heading.

#### Excerpt verification without a CLI profile

Every P0, P1 and P2 candidate can affect the review decision. Each gets its
own fresh request to the configured review model. The verifier sees the
candidate title, severity, reason, location and suggested remedy alongside
numbered source excerpts. It receives no reviewer transcript. When available,
head locations cited by the reviewer are read again at the pinned revision.
Base reads cannot serve as current head evidence.

The existing Agentic verification call may propose an optional `code_fix`
for a confirmed finding. A self-contained replacement of at most 20 lines
appears as a GitHub suggestion only if the original lines match the complete
edit range in a single diff hunk, including indentation. The optional
`code_fix.start_line` and number of original lines select an overlapping
range in the same file. Without a start line the edit must match the full
finding range. A different verified range is exported as `suggestion_location`
without changing the finding ID or diagnostic location. A missing, malformed or
stale edit leaves the finding visible without an actionable patch. The engine
does not execute the change or claim that repository tests passed.

A P3 suggestion gets one independent check under the same spending limits.
This check also sees the proposed remedy. It requires a concrete consequence
and verifies the supporting lines. An unsupported P3 is dropped without
a second verification call or a coverage warning. A confirmed P3 can explain
a quality deduction and appears alongside other inline review comments when
GitHub can anchor it. It does not request changes in the engine decision.

The verifier looks for counterexamples and must support the trigger and
decisive premise with exact source lines, including the changed location.
Stable language and platform rules can explain a local effect, such as a
callback reading a captured value. The verifier must identify the rule
and quote the relevant code. It must check possible recovery paths and
avoid inferring missing logic from a partial excerpt. Version-specific
behavior, library defaults, service responses and product requirements
still need evidence independent of the call site.
One follow-up may repair a citation or supply newly found source.
Initial excerpt selection targets 12,000 bytes for P3, 20,000 for P2 and 32,000 for P0/P1.
All requests share the review budget and host request limits.

When a verifier identifies a missing fact, Agentic can spend up to four
remaining search queries per review on repository evidence. It checks hits
against the pinned head and can follow up to two unambiguous source references
in matching Markdown excerpts. The existing follow-up request uses the new
evidence. Inspect `review.evidence_search` for the number of semantic hits.

If a candidate overstates the impact, the verifier can retain a narrower claim
at the same changed location. The trigger and narrower impact still require
source evidence. Severity can stay the same or decrease. The engine discards
the original fix and reassesses the report. The `review.finding_narrowed`
event links the original and revised finding IDs.

Only confirmed candidates survive these checks. A contradiction removes the
candidate. Insufficient evidence creates a verification gap instead of a
finding for P0 through P2. Missing inputs, unavailable verification or an exhausted budget
can leave coverage incomplete. An unresolved citation on P0/P1 also blocks a
clean decision. If a candidate is removed, the engine discards stale prose,
alignment and scores. It can request a new assessment of the visible changes
even with incomplete coverage. Only surviving findings can lower a score.
The full report and GitHub summary label scores as partial when coverage
is incomplete, a gap is blocking, or the decision requires more evidence.
Nonblocking gaps remain in the full report without triggering that warning
on their own. Scores describe the reviewed scope, which can be just the
latest changes on a follow-up. Unavailable or invalid scores stay blank.

If reassessment omits the diagram, Agentic can reuse the original validated
current flow. Proposed changes, issue markers, missing edges, evidence
references and labels that copy a candidate claim disqualify that diagram.
This fallback does not require another model call.

Inspect `review.agentic_verification` and `review.finding_verified` alongside
`model.usage` for counts and individual outcomes.

After excerpt verification the engine compares overlapping findings from the same
revision. It checks for shared source evidence, similar diagnoses and similar
remedies. Matching candidates retain the higher severity and, at equal severity,
the wider location. The journal records the number removed in
`review.duplicates_removed`. This comparison uses no model requests.

#### Duplicate findings after additional discovery

When a snapshot or diff discovery pass completes, Agentic can ask the review
model to compare verified findings before the final assessment. This applies
to both CLI and excerpt verification. Eligible pairs have overlapping ranges
or sit on adjacent lines covered by a single head excerpt that both cite.
The model must identify the same faulty operation with one correction that
resolves both claims. The engine combines their evidence and records each
merge in `review.repeat`. If the budget prevents comparison or the reply
is invalid, both findings stay in the report.

### PR vector reuse and on-demand search

Agentic keeps documentation-only changes in the primary review while
making them searchable. A Markdown follow-up can search both the PR
and the indexed repository, even when no implementation files changed.
Repository evidence for these reviews follows relevance order.

With a CLI verifier and a repository index, Agentic spends one available
query before discovery to find additional source context for the first part.
The query uses the PR title, changed paths and added identifiers. Up to three
reranked, head-checked chunks fit within an 8 KiB allowance alongside the
diff, repository rules and selected workspace knowledge. The engine skips
supplementary context when space is tight. `review.initial_context` records
the number of sources and bytes included. Further searches remain on demand.

The review collection caches document vectors by tenant, repository,
embedding model, schema and exact input (path and diff fragment including
line coordinates). It stores an opaque ID, a type and an expiry alongside
each vector. Source text and paths stay out of the cache payload. The engine
rebuilds membership in memory from the current allowed diff on every attempt.
It reuses identical fragments across retries and revisions. A moved hunk
with different coordinates gets a new embedding. Expiry is 24 hours from
creation. The last hour is reserved for active reviews. Later preparations
remove expired points, so expiry does not guarantee immediate physical deletion.
Current and Classic use temporary search points isolated to each attempt.
`review.pr_vectors` counts reused and newly embedded fragments.

With PR indexing enabled and positive retrieval query and candidate limits,
Agentic uses `semantic_search` on demand. A single query searches this PR
and the repository when indexed. PR text comes from the pinned diff. The
engine checks repository hits against the head revision before reranking.
Up to eight candidates per index enter a single ranking request and at most
five results fit within a 12,000 byte result budget. Results are untrusted.
Duplicate queries reuse results within the review. Each part can initiate up
to four searches, with a review-wide ceiling of the smaller of 16 and
`retrieval.queries`. Exact reads remain available without semantic search.
An unavailable search is inconclusive. An empty result cannot prove absence.

Inspect `review.semantic_search` for candidate and selection counts,
`review.semantic_unavailable` for lookup failures and `review.semantic_evidence`
for findings referencing a returned source location. These counters measure
retrieval and citations. Correctness requires a separate evaluation.
Document embedding, query embedding, reranking and generation are metered
separately. A warm document cache can still incur query and inference costs.

### Optional focus passes

For token-planned PR reviews, the host may also set `focus_start_nano_usd`.
The engine groups changed files by shared identifiers, starting with files cited
by the main review. Each distinct main finding file is reserved as a primary
focus, in severity order within the available call budget. Several findings
in one primary file are reviewed together. Subsequent passes follow changed-line calls
to unique visible definitions and explicit source file references. With a clean
main report, an explicit link can seed a pair of files. A remaining changed file
can also receive a pass when retrieval supplies matching implementation code
from the pinned repository that the main pass did not already receive for that
file. Each pass selects evidence for its own files within
`retrieval.content_bytes`, `retrieval.max_files` and the model's input limits.
Passes end when all eligible files have been visited or admission stops them.
A focused pass follows ownership and
failure paths across its primary files. A literal file reference can bring a
changed helper into the request as supporting evidence when its path is
unambiguous. Findings must cite a changed line in a primary file.
Optional passes send selected windows of large diffs, preserving target line
numbers. Directly linked sites and existing finding ranges take priority over
the size target. Related files with new implementation evidence can share
one pass. Each group selects up to 24,000 bytes of matching evidence, giving
distinct source paths priority and excluding exact duplicates in its diff
windows. The main review and evidence verifier keep the full diff.

On Bedrock, token-planned reviews using `anthropic.claude-sonnet-4-6` with
overage enabled and matching cache pricing can checkpoint a repeated system
prompt. In the current strategy these checkpoints exclude the user payload. Compare cache reads and writes
in `model.usage` when measuring cost.

An in-flight pass can finish above the focus spending threshold. A missing model usage receipt stops additional passes. Existing
request and operation limits still apply. Admission uses host-supplied cache
rates in `focus_pricing` when available, or the configured input and output
rates for the same model. A zero threshold disables the additional passes.

For a follow-up, a host can attach `followup` with the previous reviewed
head, the published diagnoses, and the verified target-side line ranges changed
since that head. The PR diff stays available as context to check repairs. New
findings must cite a causal edit, either at the finding itself or through
`change_evidence` with an exact source line. The engine can also retain an
existing diagnosis. An initial review or a job without a reliable comparison
uses the full PR scope. The same fallback applies when the cumulative diff
cannot verify all supplied edit ranges, such as a file restored to its base
version. To confirm a historical diagnosis, supply its verified target-side
`current_location` and its `published` severity, suggestion and verification,
even when the title and reason match exactly. A confirmation republishes the
original claim and advice together. A verified new edit takes precedence.
All batches receive the previous diagnoses and ranges. In Agentic mode the
reviewer cites an observed addition ID in `causal_edit`. The engine resolves
the ID to a source line and validates it against the follow-up scope.
A prior thread can be marked resolved only with a visible repair in scope.

With `followup.incremental` enabled, the engine compares the pinned previous
head with the target and includes historical PR hunks needed for earlier
diagnoses and open threads. Base reads still refer to the PR base. Hosts
should omit the follow-up scope when reviewing the same head again or
when a complete comparison is unavailable.

Serialized `finding_feedback` is limited to 65,536 bytes and 512 entries.
Serialized `followup` is limited to 32,768 bytes, 512 ranges and 200 prior
diagnoses. Both job and snapshot validation reject oversized inputs explicitly.

Generate a fresh job after new commits are pushed. The engine checks the PR again
before reviewing and stops if the pinned commits no longer match.

## 5. Choose your AI provider and run

| Provider | Available now? | Credentials |
| --- | --- | --- |
| AWS Bedrock | Yes | Your AWS credentials or Bedrock API key. |
| OpenAI | Yes | Your OpenAI API key and an accessible model ID. |
| Anthropic | Yes | Your Anthropic API key and an accessible model ID. |
| Google Gemini | Yes | Your Google API key and an accessible model ID. |
| Inkspect AI | Planned | An Inkspect API key using your workspace's credits. Not available in this CLI yet. |

### Option A: AWS Bedrock

In `.local/host.json`, replace `YOUR_BEDROCK_MODEL_ID` with a model or inference
profile ID available in your account, and set its `model_region`.

The engine uses the standard AWS credential chain. For example, if you already
have an AWS profile configured:

```sh
export AWS_PROFILE="your-profile-name"
```

An IAM role on your runner/server also works. Alternatively, supply a Bedrock API
key as `AWS_BEARER_TOKEN_BEDROCK` through your secret manager. Your AWS identity
needs permission to invoke the chosen model; a model ID from another account or
region is not automatically usable.

Then run:

```sh
./target/release/inkspect-engine review \
  --config .local/host.json \
  --job .local/job.json \
  --format markdown \
  --out .local/report.md
```

### Option B: OpenAI, Anthropic, or Google

The native `with-provider` launcher reads the selected key from your environment,
then starts a review subprocess with credential JSON on a private stdin pipe.
It removes all three direct-provider key variables from the child environment;
keys never enter config files or command-line arguments. Existing integrations
can continue to provide credential JSON on stdin with `INKSPECT_BYOK_STDIN=1`.

Set `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, or `GEMINI_API_KEY` privately through
your secret manager or terminal. Never paste a key into chat or a shell command
that will be saved in history. For an interactive Bash prompt, for example:

```bash
read -r -s -p 'OpenAI API key: ' OPENAI_API_KEY
printf '\n'
export OPENAI_API_KEY
```

Keep retrieval disabled for this first run; a direct-provider review without
retrieval does not need AWS credentials. Run a local review:

```sh
./target/release/inkspect-engine with-provider \
  --provider openai --model YOUR_MODEL_ID -- \
  local --config .local/host.json --repo /absolute/path/to/your-project \
  --format markdown --out .local/report.md
```

For a GitHub PR, replace `local --repo /absolute/path/to/your-project` with
`review --job .local/job.json`, keeping the config and output options. The launcher
also accepts `snapshot`. It rejects other subcommands and never retries a failed
review. Use `--provider anthropic` or `--provider google` for the other keys.
Bedrock uses the ordinary review commands and the model/region in the host config.

Use a model ID your own provider account can access. If its output limit is
below `8192`, add `--max-output-tokens` before `--` and lower
`model_max_output_tokens` in the host config. The smaller limit is used.
There is no automatic provider or model fallback. Unset the key variable after
use if it is no longer needed. The parent launcher's environment is still sensitive;
do not dump it to logs.

The engine uses OpenAI Responses, Anthropic Messages, or Google GenerateContent.
API keys are passed only to the selected provider's fixed HTTPS endpoint.

### Read the result

Open `.local/report.md` in a Markdown viewer. For structured output, change
`--format markdown --out .local/report.md` to
`--format json --out .local/report.json` in your chosen command or launcher.
Each review invocation makes a new model request and may incur a new charge.

You can turn an existing JSON report into presentation data **without another
model call**:

```sh
./target/release/inkspect-engine render \
  --report .local/report.json --out .local/presentation.json
```

The result includes the complete `markdown` report, generated fix prompts and
a size-limited `github_summary`. For reviews with findings, the optional
`github_summary_parts` field contains `intro`, `heading`, ordered `findings`
(each with `id` and `markdown`), a localized `omitted` notice and `outro`.
Publishers can replace a block with its confirmed discussion link by ID before
applying the size limit. Keep the block if delivery is uncertain. Use
`github_summary` unchanged for older presentations without these sections.

## Post the review to GitHub

Once you are happy with local reports:

1. Give your GitHub token **Pull requests: read and write** permission.
2. Supply it as `INKSPECT_GITHUB_WRITE_TOKEN`.
3. Set `"publish_inline_comments": true` in `.local/job.json`.
4. Run the review command again with your chosen provider.

If the token from `gh auth login` already has those permissions:

```sh
export INKSPECT_GITHUB_WRITE_TOKEN="$INKSPECT_GITHUB_READ_TOKEN"
```

Publishing creates a review summary and inline comments on eligible changed
lines. It does not approve, merge, or commit code. A publishing failure can leave
a successful local report; check the terminal warning and PR before rerunning,
because another review run can incur another model charge.

For a shared installation, you can use your own GitHub App instead of user tokens:

```sh
export INKSPECT_GITHUB_APP_ID="YOUR_NUMERIC_APP_ID"
export INKSPECT_GITHUB_APP_PRIVATE_KEY_FILE="/absolute/path/to/github-app.pem"
```

Install that App on the repository and grant Contents read access, plus Pull
requests read access (write access when publishing). App credentials take
precedence over explicit read/write tokens for the `review` command.

## Exclude files with `.inkspectignore`

Start with the [example `.inkspectignore`](../.inkspectignore) included in this repo.
Copy or merge it into the root of the project **being reviewed**, keeping any
existing project-specific rules. For example:

```gitignore
# Skip generated files and build output.
dist/
coverage/
**/*.generated.ts

# Keep this file in scope even if an earlier pattern excluded it.
!src/important.generated.ts
```

For GitHub reviews, the engine reads exclusions from the comparison base, not the PR's new version,
so a PR cannot hide its own changes. Add the policy to your base branch before
relying on it. Nested `.inkspectignore` files are ignored.

Supported patterns include `*`, `?`, `**`, directory patterns and `!` exceptions.
Invalid policies stop the review before the model call. If all changes are
excluded, the model call is skipped.

## Optional: add repository context

Start with the diff-only setup above. For related-code retrieval, you also need:

- A Qdrant instance you operate.
- AWS access to the configured Cohere Embed and Rerank models.
- Nonzero `retrieval.content_bytes` and `retrieval.max_files` in your host config.

For example, use `content_bytes: 192000` and `max_files: 40`, and configure the
embedding/reranking model IDs and regions available in your AWS account. Then set:

```sh
export INKSPECT_QDRANT_URL="http://127.0.0.1:6333"
# If your Qdrant instance requires authentication, supply
# INKSPECT_QDRANT_API_KEY through your secret manager.
```

Set `"auto_review": true` in the job to build an index when the required snapshot
has no index. **For this CLI, that flag enables initial indexing; it does not
watch GitHub or schedule future reviews.** Embedding and reranking have their own
provider costs, even when the review model uses a direct OpenAI or Anthropic key.

Retrieved chunks are checked against the pinned repository revision before use.
By default, the review can continue if retrieval fails. To require indexed
context for batched PR reviews, set `token_planned_review`,
`require_indexed_context` and `prepare_review_snapshot` to `true` in the host
config. The engine indexes eligible files at the PR head, reuses vectors for
unchanged code and starts model review after retrieval succeeds. Each review
uses its own file list. The shared repository index stays available to other
readers. Keep the embedding model and dimensions consistent with your index.

## Docker Compose

Compose includes the CLI and **optional Qdrant**. There is no PostgreSQL service:
the standalone engine does not use PostgreSQL.

```sh
mkdir -p .local/reports
cp examples/host.example.json .local/host.json
export INKSPECT_CONFIG=./.local/host.json
export INKSPECT_REPO_PATH=/absolute/path/to/your-project
export INKSPECT_UID="$(id -u)"
export INKSPECT_GID="$(id -g)"
docker compose --profile review build engine
```

Edit `.local/host.json` with your Bedrock region/model first. Supply AWS credentials
through your shell or secret manager, then run:

```sh
docker compose run --rm engine local \
  --config /config/host.json --repo /workspace --out /reports/report.md
```

Your project is mounted read-only. Reports are written to `.local/reports` on your
host. The image runs as a non-root user; UID/GID above allow it to write to that
directory on Linux. The process has a read-only root filesystem and bounded
writable temporary storage. AWS profiles from your host are not automatically
mounted: pass session credentials or a Bedrock API key to the container.

For direct providers, use the same native launcher inside the container. Supply
`OPENAI_API_KEY` privately in your host environment first; `-e OPENAI_API_KEY`
forwards its value without placing it in the command arguments:

```sh
docker compose run --rm -T -e OPENAI_API_KEY engine with-provider \
  --provider openai --model YOUR_MODEL_ID -- \
  local --config /config/host.json --repo /workspace --out /reports/report.md
```

For Anthropic or Google, change both the environment variable and `--provider`.
The launcher removes direct-provider keys from the review subprocess environment
and supplies the selected key on stdin. The container configuration still contains
the forwarded environment value and must be accessible only to trusted operators.
No host Python, Node.js, jq or Rust installation is needed for the Docker workflow.

To add Qdrant for **GitHub PR context**, start the context profile:

```sh
docker compose --profile context up -d qdrant
```

The database persists in the `qdrant-data` volume; its HTTP port is bound to
`127.0.0.1:6333`. Set `QDRANT_API_KEY` before starting services if you want
authentication; the engine and Qdrant receive the same key. Do not expose an
unauthenticated Qdrant instance to a public network.

Prepare `.local/job.json` using the GitHub steps above, set
`INKSPECT_JOB=./.local/job.json`, enable retrieval in the config, and set the job's
`auto_review` to `true`. Then run the container's `review` command with
`--job /config/job.json` instead of `local --repo /workspace`. Supply a GitHub read
token and AWS embedding/reranking credentials as well as your review provider.

```sh
docker compose --profile context down
```

Stopping services preserves Qdrant data. Only add `--volumes` if you deliberately
want to delete that stored index. See [.env.example](../.env.example) for path and
port settings; real keys should stay out of version control.

## Self-hosting and CI

The CLI is a one-shot process: give it a config and a local folder or PR job, run it, and collect
the report. It does not start an HTTP server, a webhook listener, or a dashboard.

For an unattended runner:

1. Build the binary and install Git in the runtime environment.
2. Supply GitHub and provider credentials from the runner's secret store. For
   direct providers, use `with-provider`, or pass credential JSON on stdin with
   `INKSPECT_BYOK_STDIN=1` from an existing integration.
3. For GitHub reviews, generate a fresh job from the PR event or current metadata.
   For local reviews, mount the project read-only and pass its path with `--repo`.
4. Keep the host config under operator control, outside the reviewed PR's control.
5. Run one review process per job and retain the report as a private CI artifact.
6. Configure your own concurrency, timeouts, disk/memory limits and artifact retention.

Host-mode cloning uses a temporary bare repository and disables hooks, submodules
and Git LFS smudging. It does not execute project scripts. For stronger process
isolation, run the entire CLI inside your own container or isolated runner; the
`sandbox.containerize` switch itself is not available yet.

The standalone CLI does not include Inkspect's hosted billing, automatic-fix
scheduler, or commit publisher. Advanced `service` commands are building blocks
for integrations, not a self-hosted application server. In particular,
`service --mode fix` produces proposed file changes; it does not push them.

### Optional diagnostics

```sh
export INKSPECT_USAGE_FILE="$PWD/.local/usage.jsonl"
export INKSPECT_REVIEW_CONTEXT_FILE="$PWD/.local/model-context.json"
```

The usage journal records provider-call events and available token measurements;
it is not a monetary spending cap. The context file records the exact prompt,
including source snippets, immediately before sending it. Keep both private.
Use a new context filename for each run: an existing capture is not overwritten,
and a capture failure stops the model call.

### Understanding verification and scores

For a PR, discovery can suggest up to four literal source identifiers per
candidate. The verifier prioritizes matching code within its context allowance.
With repository retrieval enabled it can read matching excerpts from the
pinned head, respecting file exclusions. Search hints are private and are
omitted from the report.

The engine can remove a surplus closing brace after a complete code fix
before verification or the end of a finding. After introductory text it can
read a single final JSON verdict or a single review in a terminal Markdown
JSON fence. These recoveries run locally, retain strict schema and
source checks, and emit a `review.response_repaired` event. They require no
additional model request.

When two candidates share enough identical source text, the Bedrock verifier
can send both in one request. The engine checks each answer against the
candidate's own source list and location. A paired request emits one usage
receipt and a `review.verification_pair` event identifying both candidates.
Strictly budgeted calls remain sequential.

The engine locates a unique quote within its cited excerpt and checks the
observed lines against the changed location. Repeated quotes require an
exact line number. A complete verdict with an invalid citation can receive one fresh check with
selected source excerpts and an engine-generated reason code. The same
second-call allowance covers a search for missing evidence. Both paths use
the existing request and spending limits. A failed provider call or undecodable
response does not trigger another verification request.

A verification note can mean a claim remains unproven even though the review
ran to completion. Check the gap's `blocking` flag and `run.coverage_complete`
to distinguish that case from a missed source fragment or a failed check.
The usage journal records `review.finding_location`, `review.citation_recheck`,
`review.evidence_recheck`, `review.finding_verified`, `review.coverage_gap`
and `review.score_rejected` when applicable. Count `model.started` events with
phase `priority_verification` and match `model.usage` by `id` within one run
to measure token use. A planned recheck can stop before inference.

Each PR deduction requires a finding on the cited added line. A concrete P3
improvement can lower code quality. Security deductions require a security
finding. The report uses the finding's reason and suggestion for the deduction.
A final assessment can also supply up to twelve separate improvements, each
with a note and its own location. Every cited edit must pass validation.
A single suggestion at an overlapping location must identify one remedy.
A list of quality improvements can refer to a group of overlapping findings.
Only retained findings supply the public reasons and suggestions.
The score table and improvement prompt share the same explanation. When a
reason and its location exceed 600 bytes, the engine uses the verified
finding title. Grouped deductions include only whole entries.
A score of 5 means there was no supported deduction in
the reviewed changes. Check coverage separately.
If the score pair cannot be validated after assessment, the report can omit
scores while retaining the verified findings.

## Planned: Inkspect AI as a provider

The intended flow is to create an API key in Inkspect Settings, choose
**Inkspect AI** in the CLI, and use your workspace's credits for local review
requests. **API-key creation and this CLI provider are not implemented yet.**
There is no Inkspect key or endpoint to configure in this release. Use one of the
available providers above for now.

## Troubleshooting

| Problem | What to check |
| --- | --- |
| Cargo says the Rust version is too old | Install Rust 1.94.1 or newer, then build again with `--locked`. |
| `missing read token` or `pull not accessible` | GitHub credentials, selected repository access, and PR number. |
| `github.pull_request_changed` | The PR changed. Regenerate `.local/job.json` before retrying. |
| The model request is rejected | Provider key/permissions, exact model ID, account access, and output-token limit. For Bedrock, also check the region. |
| `source.invalid_ignore` | Fix the `.inkspectignore` policy in the comparison base. |
| `retrieval skipped` | Check Qdrant and AWS model access, or leave retrieval disabled for a first run. |
| `container clone mode is not yet implemented` | Set `sandbox.containerize` to `false`; use your own isolated runner if needed. |
| The report exists but GitHub has no comments | Check `publish_inline_comments`, write-token permissions, and publishing warnings. |
| You only have a local folder | Use `local --repo /path/to/project`. `review --repo-dir` is a separate advanced option that still requires GitHub. |

## Development

```sh
cargo test --locked
cargo run -- prompt
cargo run -- review --help
```

`prompt` prints the fixed review instructions without accessing a repository or
calling a model. Source modules are grouped by responsibility:

| Module | Purpose |
| --- | --- |
| `config.rs`, `main.rs` | Configuration and CLI commands. |
| `pipeline.rs`, `local.rs` | GitHub PR and local-folder review workflows. |
| `github.rs`, `github_app.rs` | PR verification, credentials and optional publishing. |
| `sandbox.rs`, `git.rs`, `ignore.rs` | Temporary clone, diff and exclusions. |
| `model.rs`, `byok.rs`, `prompts.rs` | Provider calls and separation of instructions from untrusted source. |
| `retrieval/` | Repository indexing, search, reranking and context selection. |
| `review.rs`, `render.rs` | Finding verification and report presentation. |
| `fix.rs`, `service.rs` | Repair proposals and integration operations. |

## License

Licensed under the [MIT License](../LICENSE). The Inkspect name and logo identify
the project; using them must not imply endorsement of your own product.

## Inline snapshot reviews for integrations

Integrations can supply before/after source text without mounting a repository:

```sh
./target/release/inkspect-engine snapshot \
  --config .local/host.json --request examples/snapshot.example.json \
  --out .local/snapshot-report.json
```

Use the existing operator-owned model configuration and credential transport.
The snapshot command never reads paths from the supplied source list, accesses
GitHub, or executes project code. It computes changed lines from the inline
contents and uses the existing single-call reviewer and changed-line checks.

The request contains the original task, source or execution acceptance criteria,
a comparison baseline label, full before/after files, client-reported tests and
explicit omissions. See `examples/snapshot.example.json`. Added/deleted files
use null before/after values; context files have equal contents. Renames can be
represented as deletion plus addition. The snapshot ID is SHA-256 of the UTF-8
compact JSON file array sorted by path, with each file's fields ordered as
`path`, `before`, `after`, `role`. Prefix it with `sha256:`. Test records contain
`id`, `command`, `exit_code`, `output`, and that exact `snapshot_id`.

Limits are 750,000 request bytes, 80 files, 64,000 bytes per before/after value,
400,000 source bytes, 1-30 criteria, 10 test records with at most 8,000 output
bytes each, and 200 omissions. Sensitive paths, symlinks represented by callers,
binary contents and invalid digests must not be submitted. The engine validates
inline paths and bounded text and never resolves them on the filesystem.

The output wraps the ordinary review in `review` and includes `assessments`,
`evidence` and `snapshot_id`. Source citations are checked against the supplied
contents. They do not prove that a remote repository matches the snapshot.
Client test references are labeled `client_supplied`; execution criteria cannot
be independently satisfied by those claims. Missing/duplicate criteria or
unsupported citations become unverified. Declared omissions make coverage
incomplete. The integration owns source transport, authorization, storage and
cleanup; the engine performs no automatic retry of a paid model call.


### Pull request review language

The host setting `review_language` defaults to `english`. Set it to
`pull_request` to match the author's description or title, with English as the
fallback for unclear prose. The report, inline comments, diagram labels and
coverage notes share that language. Source snippets and GitHub commands stay
verbatim. The first model response selects the locale for every part of the
review. For every non-English language, that same response translates all
headings and publication labels. The engine saves those labels with the report
and reuses them for later batches and rendering. An entirely excluded change skips inference and
shows the PR title, revision and excluded file count.

### Prepared source manifests

`prepared --mode export --repo PATH --request input.json --out output.json` reads a pinned local object database with Git supporting `cat-file --batch-command`. Supply `revision`, `policy_revision` and optionally a list of `exclude` patterns. Only eligible regular text files are returned. The trusted host must verify both revisions and select the trusted policy revision before calling the command.

`prepared --mode inspect --request input.json --out report.json` accepts a validated review job under `job`, an origin (`provider` and `instance`), and filtered `base` and `head` path-to-text maps. It verifies that the temporary trees can be read and compared. No source checkout or network credentials are required. The operator remains responsible for associating these filtered trees with the supplied original revision IDs.

With a trusted `--config host.json`, `index` publishes a default-branch index, `review` uses indexed context and `projected-review` restricts tools to an externally selected set of files. The latter must include both versions of all edits and unchanged evidence on both sides. Only the indexed mode prepares a Qdrant snapshot. None of these commands publish comments.
