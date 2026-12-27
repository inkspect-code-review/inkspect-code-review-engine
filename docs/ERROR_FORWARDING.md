# Forward engine errors

Set `INKSPECT_ERROR_FEED` to an append-only JSONL file in a private directory
writable by the engine. A log shipper can tail this file and forward failures
to another destination. For a direct JSON POST, set `INKSPECT_ERROR_WEBHOOK_URL`
to an HTTPS receiver and optionally set `INKSPECT_ERROR_WEBHOOK_TOKEN` for
bearer authentication. The engine attempts delivery once with a three-second
timeout. Configure these options in the engine process environment. Workers
with an isolated subprocess environment can ship the existing per-operation
`usage.jsonl` files, selecting only `kind == "engine.failed"`.

The normal per-operation usage journal receives the
same event. On replay, use `event_id` to deduplicate records.

Each `engine.failed` record includes `schema_version` (currently 1),
`event_id`, `occurred_ms` (Unix milliseconds), `engine_version`, `code`
and `diagnostic_code`, with `run_id` and the engine source location (`engine_source`) when available. Git failures can also carry `git.operation`,
`git.cause`, `git.exit_code`, `git.signal` and `git.os_error`.
Collectors should accept additional fields. Raw stderr and credentials stay
out of the feed. A failed write is logged and preserves the engine exit status.
