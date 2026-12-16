# Inkspect on ReviewBench

The `reviewbench` command runs a full pull request through the engine's
[Agentic strategy](USAGE.md#choosing-a-pr-review-strategy). The reviewer can inspect pinned source files and
request evidence across the repository. In the standalone image, the same provider
and model handle independent checks of candidates, including P3 suggestions.
The adapter exports the resulting findings without a severity filter.

The standalone image uses the mounted Git objects for source lookup. It needs no GitHub
credentials, external vector index, workspace knowledge, or verification broker.
It never posts comments or runs code from the reviewed checkout. Only the
configured model provider receives review prompts and selected source. Your
provider bills your account for model calls.

## Build and test without model charges

From the engine checkout, build the dedicated image for the ReviewBench runner.
The Dockerfile cross-compiles on ARM64 builders such as Apple Silicon.

```sh
docker build --platform linux/amd64 -f Dockerfile.reviewbench -t inkspect-reviewbench:local .
cargo test --locked reviewbench
INKSPECT_TEST_REVIEWBENCH_IMAGE=inkspect-reviewbench:local cargo test --locked --test reviewbench_cli
```

Unit tests use a loopback model server to exercise source reads and independent
verification. The Docker test disables networking and mounts a synthetic PR
whose only change is excluded by the base policy. It checks both a mismatched
PR number and successful empty output. The default engine image still starts
the normal CLI.

## Indexed mode for a trusted host

An operator can run `inkspect-engine reviewbench --config /trusted/host.json`
inside a separate launcher. The operator supplies a validated Agentic host
profile, a local authenticated model and verification transport, Qdrant
access, and a model label matching the profile. Never load the host profile
from the reviewed checkout. This mode requires a head-specific index snapshot,
semantic retrieval and independent verification. Missing required context
fails the review. The launcher controls provider selection, credentials,
output limits and network access. The standalone image does not supply these
services.

Index identity uses a separate ReviewBench namespace and the normalized
owner and repository name. Each review selects its own head's chunks, so
reusing unchanged vectors does not move another review's snapshot. Give the
launcher dedicated storage access and include all external destinations in
the runner's allowlist.

## Register a standalone configuration

Use a model you have access to. The only supported configuration label is
`model=YOUR_MODEL_ID`. Other labels are rejected so a leaderboard row cannot
claim settings the engine ignores. Each request allows up to 16,384 output
tokens. The runner enforces its per-PR timeout and the engine caps it at one hour.

| Provider | Model API URL | Secret name |
| --- | --- | --- |
| OpenAI | `https://api.openai.com/v1` | `OPENAI_API_KEY` |
| Anthropic | `https://api.anthropic.com/v1` | `ANTHROPIC_API_KEY` |
| Google | `https://generativelanguage.googleapis.com/v1beta` | `GEMINI_API_KEY` |

The URL selects the engine's fixed provider transport. Custom endpoints
are rejected. Enter the secret name during registration and its value in
the portal's credentials form. Keep keys out of images, labels and arguments.

To try one real PR, set your provider key and `RB_CONFIG_MODEL` privately
in the shell. Run the following in a [ReviewBench checkout](https://github.com/review-bench/ReviewBench)
for OpenAI. This step incurs model charges.

```sh
scripts/try-agent.sh inkspect-reviewbench:local --pr 0 \
  -e RB_MODEL_BASE_URL=https://api.openai.com/v1 -e RB_CONFIG_MODEL -e OPENAI_API_KEY
```

For the [submission portal](https://review-bench.ai/submit/), publish the
tested image to GHCR under your account and enter its immutable
`ghcr.io/OWNER/IMAGE@sha256:DIGEST` reference. Follow the
[onboarding guide](https://github.com/review-bench/ReviewBench/blob/main/docs/ONBOARDING.md)
for package visibility, approval and private test runs.

## Input and output

The [agent contract](https://github.com/review-bench/ReviewBench/blob/main/AGENT_CONTRACT.md)
supplies a checkout at `RB_REPO` (default `/work/repo`), metadata in
`RB_PR_JSON`, and the destination `RB_OUT`. The engine cross-checks the
repository, PR number and both SHAs with `RB_NWO`, `RB_PR_NUMBER`,
`RB_BASE` and `RB_HEAD`. The checkout must contain the objects for the
comparison and have the expected HEAD.

The engine reconstructs the three-dot diff from those objects instead of
parsing `RB_DIFF`. Review rules and exclusions come from the merge base.
The output preserves the original base tip, uses head line numbers, and
copies `RB_AGENT` into both the agent and producer fields. Each message
starts with the final severity, such as `[P1]`, followed by the title and reason. A completed review with no findings
writes an empty array. Invalid input, provider failures, incomplete coverage
and blocking verification gaps cause a nonzero exit.
