# BUILDER-REPORT: ORM-ERG (fewer failed and oversized calls)

Branch: feat/agent-ergonomics. Base: 56b9bef. Code commit: 0af8cd0.

## Changed files
- rust-mcp/src/mcp/tools.rs: field hint in call_tool, metadata fields filter and context-aware cache, search_read default limit, list_instances op, instance_summaries.
- rust-mcp/src/odoo/types.rs: shared FIELDS_GET_ATTRIBUTES.
- rust-mcp/src/odoo/client.rs, rust-mcp/src/odoo/legacy_client.rs: fields_get use FIELDS_GET_ATTRIBUTES.
- rust-mcp/config-defaults/tools.json: fields on odoo_get_model_metadata; new odoo_list_instances.
- rust-mcp/tests/odoo_agent_ergonomics.rs: 11 wiremock tests (new).
- docs/src/functional/tools-reference.md, CHANGELOG.md (Unreleased).

## Commands and results (toolchain: stable 1.96.1, see Environment)
- `cargo fmt --all --check --manifest-path rust-mcp/Cargo.toml` -> exit 0
- `cargo clippy --all-features --manifest-path rust-mcp/Cargo.toml -- -D warnings` -> exit 0
- `cargo test --all-features --manifest-path rust-mcp/Cargo.toml` -> exit 0; lib 259 passed, 0 failed; integration binaries all ok; three "1 ignored" are live-Odoo tests.
- `cargo test --test odoo_agent_ergonomics` -> 11 passed, 0 failed.

## Acceptance criteria
- AC-1 Field hint: met. Centralised in call_tool. Parser covers the three shapes. Tests: invalid_field_error_suggests_close_field_names (group_ids -> groups_id), invalid_leaf_error_suggests_names_and_keeps_api_status (input_cost -> cost_input, status 400 kept), invalid_field_error_without_close_name_is_unchanged. No retry added.
- AC-2 Shared fields_get attributes: met. Both clients use FIELDS_GET_ATTRIBUTES (legacy list + store, aggregator, group_operator). Readers grepped: tools.rs read_group uses aggregator/group_operator; cleanup/database.rs checks key presence of `active`; flatten_binary_fields reads `type`. All kept. Test: fields_get_requests_the_shared_attribute_list.
- AC-3 Metadata fields filter: met. Unknown names in unknownFields; no fields = all. Cache always holds full set. Tests: metadata_returns_only_requested_fields_and_lists_unknown_ones, metadata_without_fields_returns_every_field_and_cache_keeps_full_set.
- AC-4 No cache with non-empty context: met. Test: metadata_with_context_bypasses_the_cache (asserts empty cache and two fields_get calls).
- AC-5 search_read default limit: met. Requests 81, returns 80, has_more and note. Explicit limit (0 included) passes through with unchanged shape. cleanup and capability callers untouched (0 diff lines). Tests: search_read_without_limit_fetches_one_extra_and_reports_more, search_read_without_limit_and_few_records_reports_no_more, search_read_with_explicit_limit_is_passed_through_unchanged.
- AC-6 odoo_list_instances: met in code and defaults. Sorted by name, no network. Test: list_instances_returns_safe_summaries_without_network (asserts exact payload, no url/db/credentials). Unit test instance_summaries_omit_connection_secrets.
- AC-7 Docs and changelog: met for tools-reference.md and CHANGELOG (Changed entry for the limit, and a note that runtime tools.json needs the new definitions). Incomplete for the runtime `rust-mcp/config/tools.json`, see Unmet.

## Unmet criteria and blockers
1. Runtime `rust-mcp/config/tools.json` was not updated. It was byte-identical to config-defaults/tools.json at HEAD. It is outside the allowed list, so per the stop rule I did not edit it. Effect: a default dev run (MCP_TOOLS_JSON unset) will not expose the new `fields` parameter or odoo_list_instances until that file is synced. Decision needed from the planner: approve a follow-up edit to rust-mcp/config/tools.json (mirror the config-defaults diff), or accept that it is synced separately. The CHANGELOG already tells runtime-file owners to copy the definitions.
2. The handoff's `cargo gc` prefix did not work as written here (see Environment). Commands were run with the same cargo binary, not a gc wrapper. Results above come from that run.

## Environment notes
- The `cargo` on PATH is a snap wrapper that fails with snap-confine errors in this sandbox. Running with PATH set to ~/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin first works; all commands above used that PATH and CARGO_BUILD_JOBS=6.
- No `cargo gc` alias is configured. A separate `cargo-gc` binary exists, but it is a cleanup tool and not a build wrapper, so I did not use it.
- No real Odoo instance was contacted. Tests use wiremock only. ~/.config/odoo-rust-mcp was not read or edited.

## Risks
- Behaviour change: odoo_search_read without limit now returns at most 80 records (documented in CHANGELOG Changed).
- Hint lookup can issue one fields_get on a failing call (cached when TTL > 0). It runs only on the three invalid-field shapes.
- Hint uses a simple similarity (shared `_` parts, then edit distance) with at most five results. Suggestions are advisory and never change the error status.
- No security change beyond AC-6 (list_instances omits url, db, username, password, apiKey). Tests assert this.
- No accounting or migration impact.

## Rollback
Revert commit 0af8cd0 (and this report commit). No data migration.
