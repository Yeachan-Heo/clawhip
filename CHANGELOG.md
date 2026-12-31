# Changelog

## Unreleased

## 0.6.21 - 2026-12-31

### Highlights

- add opt-in durable delivery for the personal GitHub notifications monitor (`monitors.github_notifications.durable_delivery = true`, alias `durable`)
- persist the polling watermark, bounded dedup state, pagination catch-up cursor, and bounded pending deliveries in `github-notifications-state.json` across daemon restarts
- keep the first-ever run silent while restarting after downtime catches up matching updates without replaying previously delivered threads
- retain pending deliveries until the configured sink acknowledges them, with bounded exponential retry backoff, bounded dead-letter evidence, and a stable destination-scoped idempotency key (`thread_id + updated_at + destination`)
- surface degraded and recovered delivery status through `source_degraded` / `source_recovered` telemetry, persisted state status, and `/api/status`

### Upgrade notes

- crate version is now `0.6.21`
- durable GitHub notification delivery is opt-in; set `durable_delivery = true` (or the `durable` alias) under `[monitors.github_notifications]`
- the existing read-only GitHub polling behavior, filters, and best-effort delivery default remain unchanged; no migration required

## 0.6.20 - 2026-12-30

### Highlights

- release: build the `aarch64-apple-darwin` artifact on the supported `macos-15` GitHub-hosted arm64 runner instead of the unsupported `macos-14` runner
- docs: update README contact address to contact@layofflabs.com
- fix(source): classify broken `.git` gitfile errors as gitdir-broken so declarative git monitors quarantine as designed instead of staying degraded

### Upgrade notes

- crate version is now `0.6.20`
- `v0.6.19` was tagged but never published (its Release workflow was cancelled on the unsupported `macos-14` runner); its changes ship in `0.6.20`
- no migration required; configuration unchanged

## 0.6.19 - 2026-12-30

### Highlights

- docs: update README contact address to contact@layofflabs.com
- fix(source): classify broken `.git` gitfile errors as gitdir-broken so declarative git monitors quarantine as designed instead of staying degraded

### Upgrade notes

- crate version is now `0.6.19`
- no migration required; configuration unchanged

## 0.6.18 - 2026-10-22

### Highlights

- fix GitHub notifications missing threads that were read elsewhere before the next poll

### Upgrade notes

- crate version is now `0.6.18`
- existing GitHub notification configuration and behavior remain fully compatible; no migration required
- GitHub notifications now poll with `all=true` to include threads previously read elsewhere; the watermark and per-thread `updated_at` dedup ensure re-delivery is prevented; cold-start catch-up is bounded by the startup cutoff
- fixes #400 where reading notification threads in the web UI would lose them from polling before the next poll cycle

## 0.6.17 - 2026-10-16

### Highlights

- fix GitHub issue comment notifications to emit for comments on existing older issues in busy repositories

### Upgrade notes

- crate version is now `0.6.17`
- existing GitHub notification configuration and behavior remain fully compatible; no migration required
- fixes #380 where comments on older existing issues failed to emit `github.issue-commented` events

## 0.6.16 - 2026-10-16

### Highlights

- add opt-in GitHub notifications source to poll authenticated user's notification inbox across all repositories
- fix PR metadata resolution for activity comments that fall outside the PR date window

### Upgrade notes

- crate version is now `0.6.16`
- new `[monitors.github_notifications]` source is optional and disabled by default
- to enable notifications polling, set `[monitors.github_notifications]` with `enabled = true`
- GitHub notifications API requires a classic personal access token (PAT) with `notifications` or `repo` scope; fine-grained personal access tokens are not supported
- credentials are read from `CLAWHIP_GITHUB_TOKEN` environment variable, then `monitors.github_token` config field, then `gh auth token`
- when enabled, the daemon polls the authenticated user's notification inbox; only activity in your inbox is observed (your PRs/issues, mentions, and review requests)
- new event type `github.notification` is emitted for each notification thread; see README for filtering examples
- existing PR activity and notification configuration remain fully compatible; no migration required

## 0.6.15 - 2026-10-16

### Highlights

- add webhook signature verification for authenticated GitHub events (issue/PR comments and reviews)

### Upgrade notes

- crate version is now `0.6.15`
- existing webhook configuration and behavior remain fully compatible; no migration required
- to enable signature verification for comment and review events, set `[providers.github].webhook_secret_env` to an environment variable containing the GitHub webhook secret
- without a configured secret, existing unsigned webhook behavior for `issues.opened`, `pull_request.opened`/`closed`, and `release` events continues unchanged
- comment and review event types require an authenticated webhook with configured secret to be processed; without a secret they are ignored with `202` to prevent unauthorized injection
- when a secret is configured, webhook requests with invalid or missing `X-Hub-Signature-256` header receive `401` before event processing

## 0.6.14 - 2026-10-16

### Highlights

- add opt-in GitHub pull request review and comment activity notifications as a complement to existing PR lifecycle events

### Upgrade notes

- crate version is now `0.6.14`
- to enable PR review and comment notifications on a git repository, set `emit_pr_activity = true` on `[[monitors.git.repos]]`
- when opt-in is enabled, three new event types are emitted: `github.pr-commented`, `github.pr-review-commented`, and `github.pr-reviewed`
- feature is opt-out by default; existing config remains compatible; no migration required

### Added

- add `emit_pr_activity` opt-in flag on `[[monitors.git.repos]]` config to enable pull request activity notifications
- emit `github.pr-commented` event when a pull request receives a new comment
- emit `github.pr-review-commented` event when a pull request review receives a reply comment
- emit `github.pr-reviewed` event when a pull request receives a review submission

## 0.6.13 - 2026-10-13

### Highlights

- add signed HTTP event sink for authenticated HTTP-based event delivery alongside the existing webhook sink
- harden GitHub CI baseline durability against terminal-run replay on restart, review-blocker races, and incomplete window states
- integrate persistent CI retry state management across merge events and daemon restarts so CI monitoring remains resilient to transient failures
- document permanent Discord community invite for GJC operator coordination

### Upgrade notes

- crate version is now `0.6.13`
- existing route/config schema remains compatible; no migration required

### Added

- add `http` sink with signed request delivery (digest authentication, optional webhook timestamp validation)
- add GitHub source CI retry budget and terminal state durability across daemon restarts
- add worktree-based build script checkout verification to prevent build script escapes

### Fixed

- harden GitHub CI baseline against review blocker races and incomplete baseline window states
- suppress historical GitHub CI terminal-run replay across daemon restart so stale CI events do not re-trigger alerts
- bind config recovery to save transaction and recover interrupted publication on startup
- match pending CI recovery by run attempt to prevent stale recovery requests from blocking new attempts

## 0.6.12 - 2026-08-19

### Highlights

- add durable event-ledger storage and compaction for auditable event history
- add a GitHub Actions status monitor backed by the public GitHub Statuspage API, with baseline and deduplication handling
- make runtime and tmux watch reconciliation converge safely across dead sessions, no-server states, same-name recreation, ownerless stale registrations, and orphaned registrations
- add official opt-in support for GJC setup questions and document the permanent Discord community invite
- harden config backup writes, candidate verification, retention labels, and cleanup against unsafe paths and malformed or lookalike entries
- bound batched compact CI Discord messages to Discord's 2000-scalar limit

### Upgrade notes

- crate version is now `0.6.12`
- existing route/config schema remains compatible; no migration required


### Added

- add `monitors.github_status` poller for GitHub Actions platform incidents via the public Statuspage API (`www.githubstatus.com/api/v2`), emitting `github.actions-status` and `github.actions-incident` with baseline/dedupe anti-spam; independent from websocket `[[subscriptions]]`
### Fixed

- config saves retire only strictly recognized stale legacy root-level snapshots alongside managed backups under the shared newest-10-or-newer-than-30-days retention policy. On Unix, temp commit, managed snapshot creation, and candidate deletion use directory-handle-relative exclusive/no-follow primitives so preplaced temp collisions, post-write temp replacement, managed-directory path swaps, and post-check candidate replacement cannot redirect writes or unlinks outside the validated objects; on platforms without those primitives, saves continue while cleanup preserves every candidate. Unknown, malformed, symlinked, directory, and unsafe linked entries remain untouched. No config schema migration or startup cleanup is required.
- restrict root-level config-backup cleanup to a finite set of evidenced clawhip labels, preserve lookalikes and unknown labels, and report public-safe classified/deleted/preserved counts after config saves.

## 0.6.11 - 2026-06-16

### Highlights

- keep `clawhip tmux new` sessions alive after launched child commands exit so operators can inspect exit status and scrollback instead of losing the tmux pane.

### Upgrade notes

- crate version is now `0.6.11`
- existing route/config schema remains compatible; no migration required

## 0.6.10 - 2026-06-11

### Highlights

- add GAJAE receipt ingestion, profile inspection, safe handler execution, integration preflight, doctor diagnostics, mutation plans, and approval hold events so clawhip can route operator decisions through public-safe receipts instead of ad-hoc followups
- suppress zero-backlog GAJAE followups while still emitting explicit public-safe checkpoint/notice events for auditability
- auto-scaffold public-safe channel repository profiles from memory context to reduce routing drift
- make GitHub API rate-limit fallback explicit in cron follow-up observations
- warn operators when an environment Discord token shadows the configured token, preventing confusing production token precedence surprises

### Upgrade notes

- crate version is now `0.6.10`
- existing route/config schema remains compatible; no migration required
- this release is tagged from the verified `dev` line; `main` still needs a separate sync conflict cleanup before it can mirror the release line

## 0.6.9 - 2026-06-04

### Highlights

- add local file sinks and skip idle tmux polling so operators can archive routing output without noisy dead-pane sweeps
- move CI/release execution onto the self-hosted GAJAE runner path and keep runner prerequisite failures actionable
- prevent terminal tmux watches from dispatching stale alerts after sessions complete or panes disappear
- add a recipe-first documentation front door for faster operator setup
- surface operator questions from native ask tools without losing route context
- support explicit Discord thread routing targets with redacted diagnostics and telemetry
- add gateway allowlist verification so route/channel drift is caught before dispatch
- expose the GAJAE CLI bridge for local profile/status dogfooding
- add a disabled-by-default Discord watch sidecar that persists local nudge intents without live dispatch

### Upgrade notes

- crate version is now `0.6.9`
- existing route/config schema remains compatible; no migration required
- release and CI workflows expect a self-hosted runner labelled `gajae-layofflabs-2`

## 0.6.8 - 2026-05-08

### Highlights

- harden tmux keyword monitoring so stale scrollback and wrapper/audit noise no longer re-trigger false alerts
- add native hook ingress observability and routing telemetry so dropped, deferred, default-routed, and explicitly-routed hook events are diagnosable without log archaeology
- make replay/restart handling safer by deferring stale native hook replays before they spray into live channels
- allow configuring clawhip daemon Tokio worker threads at startup for constrained hosts

### Upgrade notes

- crate version is now `0.6.8`
- existing route/config schema remains compatible; no migration required

## 0.6.7 - 2026-04-12

### Highlights

- fix native hook repo/worktree metadata so worktree prompt-submitted events route with canonical main-repo names instead of branch/worktree leaf names
- reconcile prompt-submit marker handling between generated native hooks and `clawhip deliver`, storing prompt-submit state at the effective worktree root
- align Codex hook installation with the official OpenAI contract by supporting both `~/.codex/hooks.json` and `<repo>/.codex/hooks.json` while keeping the clawhip bridge in `~/.clawhip`
- keep Claude Code provider-native hook installation global-only, with updated operator docs and regression coverage
- add regression suites for worktree metadata emission, Codex project/global hook detection, prompt-deliver marker reconciliation, and install-scope rejection

### Upgrade notes

- crate version is now `0.6.7`
- rerun `clawhip hooks install --provider codex --scope global --force` (or `--scope project` per-repo) and `clawhip hooks install --provider claude-code --scope global --force` to refresh existing hook files
- existing route/config schema remains compatible; no migration required

## 0.6.6 - 2026-04-10

### Highlights

- remove the residual dispatch bypass-delivery timing flake with a deterministic test path so CI stays boring under load
- fix `clawhip tmux new` false-negative launch failures by handing monitoring back to the daemon after successful session creation
- add `clawhip release preflight` and gate the release workflow on version / Cargo.lock / changelog consistency
- add `clawhip explain` plus route/delivery provenance output for operator debugging

### Upgrade notes

- crate version is now `0.6.5`
- existing config remains compatible; no migration required

### Highlights

- add Discord channel binding verification so misbound repo→channel routes are caught before config writes (#198)
  - new `clawhip config verify-bindings [--json]` command audits every channel ID in the config against live Discord state and exits non-zero on drift
  - new `clawhip setup --bind REPO=CHANNEL_ID [--expect-name REPO=NAME]` resolves the channel via Discord, writes a route with a `channel_name` hint, and refuses stale/mismatched bindings before saving
  - new optional `channel_name` hint field on `[[routes]]`, `[defaults]`, `[[monitors.git.repos]]`, and `[[monitors.tmux.sessions]]` — advisory only, old configs continue to load unchanged
- keep release preflight guarding Cargo.toml / Cargo.lock / CHANGELOG consistency before publish (#189)
- wire the release workflow so inconsistent tags are rejected before `dist plan` and `publish-crates` run

### Upgrade notes

- crate version is now `0.6.6`
- existing config remains compatible; no migration required

### How to use

- drift audit: `clawhip config verify-bindings` (text) or `--json` for CI. Exit code is non-zero on any failed binding.
- bind a repo to a Discord channel safely: `clawhip setup --bind oh-my-codex=1480171106324189335 --expect-name oh-my-codex=omx-dev`. Clawhip resolves the channel live, prints `bind: oh-my-codex -> 1480171106324189335 (#omx-dev)`, and writes `[[routes]] filter = { repo = "oh-my-codex" }, channel = "…", channel_name = "omx-dev"`. Name mismatches and 404s abort before the write.
- run `clawhip release preflight` locally in the repo root before tagging — omit the version to default to the current `Cargo.toml` version, or pass an explicit tag (`clawhip release preflight v0.6.5`, `clawhip release preflight refs/tags/v0.6.5`)
- the same command runs in CI via the new `preflight` job gating the release workflow

## 0.6.4 - 2026-04-10

### Breaking

- replace provider-specific wrapper/launcher docs with the shared provider-native Codex + Claude hook surface
- document `clawhip native hook` as the generic ingress for shared hook payload verification
- move public guidance to provider-native installation, git-derived repo/worktree routing identity, and additive `.clawhip/hooks/` augmentation

### Highlights

- add `clawhip deliver` for prompt-submit-aware prompt recovery into existing hooked tmux-backed provider sessions
- validate repo-local hook setup and active Codex/Claude (including OMC/OMX wrapper) panes before retrying Enter
- record prompt-submit readiness in `.clawhip/state/prompt-submit.json` so delivery can stop once the hook actually fires

### Upgrade notes

- if you were using wrapper-specific launch flows, migrate to provider-owned hook registration plus `clawhip native hook` for local testing
- the shared v1 contract now documents only `SessionStart`, `PreToolUse`, `PostToolUse`, `UserPromptSubmit`, and `Stop`

## 0.6.0 - 2026-04-09

### Highlights

- replace the old bespoke OMC/OMX wrapper glue with provider-native Codex + Claude hook registration built around `clawhip native hook`
- preserve prompt-submit and stop lifecycle events in the provider-native flow so real interactive sessions emit the same critical lifecycle signals clawhip expects
- fix Codex native-hook installation/detection to use `~/.codex/hooks.json` as the real hook registry surface instead of treating `.codex/config.toml` as installed-state evidence
- add tmux session/pane metadata to native hook payloads, including pane id, pane tty, attached state, and client count
- preserve the tmux metadata through normalization and rendering so local hook logs stay attributable to the originating tmux pane/session

### Documentation and tooling

- update public docs to describe the shared provider-native hook contract instead of the older wrapper/launcher-specific hook assets
- remove the checked-in OMC/OMX wrapper helper scripts and legacy hook assets that were superseded by provider-owned hook registration
- add provider-native docs regression coverage so the new installation guidance remains consistent

### Upgrade notes

- crate version is now `0.6.0`
- rerun `clawhip hooks install --all --scope global --force` to install the latest global Codex/Claude hook wiring into `~/.codex/hooks.json` and `~/.claude/settings.json`
- Codex hook installation now targets `~/.codex/hooks.json`; `.codex/config.toml` remains a general config surface and should not be treated as the hook registry
- if you were relying on the older wrapper-specific OMC/OMX launch helpers or checked-in wrapper hook assets, migrate to provider-owned hook registration plus `clawhip native hook` for local verification

## 0.5.4 - 2026-04-05

### Highlights

- native OMC/OMX lifecycle hooks with one-shot installer (`clawhip hooks install --omc|--omx|--all`)
- `clawhip omc "prompt"` and `clawhip omx launch "prompt"` for guaranteed prompt delivery with TUI detection
- session-init and session-stop hooks emit `session.started` / `session.finished` / `session.failed` to clawhip daemon
- cleaned up accidentally committed embedded worktree and local agent state from repo history

### Upgrade notes

- crate version is now `0.5.4`
- run `clawhip hooks install --omc` to deploy OMC lifecycle hooks to `~/.claude/hooks/`
- run `clawhip hooks install --omx` for OMX lifecycle hooks
- existing config remains compatible; no migration required

## 0.5.3 - 2026-04-04

### Highlights

- fix `clawhip send --channel` being overridden by route or default channel config
- for `custom` events, the explicit event channel now takes highest priority over route and default channels

### Upgrade notes

- crate version is now `0.5.3`
- existing config remains compatible; no migration required
- if you relied on a catch-all `event = "custom"` route to redirect all `clawhip send` traffic to a specific channel, that route channel will now only apply when `--channel` is not specified

## 0.5.2 - 2026-04-04

### Highlights

- reduced routine Discord burst noise with configurable batching for routine notifications
- allow `stale_minutes = 0` to disable tmux stale detection cleanly
- keep cron startup alive when persisted scheduler state is empty or invalid
- surface source failures as degraded alerts before the daemon appears healthy
- make matched route channels override source-provided channel hints consistently
- quiet invalid git monitor paths so they stop drowning out actionable failures

### Upgrade notes

- crate version is now `0.5.2`
- existing config remains compatible; no schema migration is required for this patch release
- `stale_minutes = 0` is now treated as an explicit disable for tmux stale alerts

## 0.3.0 - 2026-03-09

### Highlights

- introduced the typed internal event model used by the dispatcher pipeline
- generalized routing so one event can fan out to multiple deliveries
- extracted git, GitHub, and tmux monitoring into explicit event sources
- split rendering from transport and shipped the Discord sink on top of that boundary
- kept existing CLI and HTTP event ingress compatible while normalizing into the new architecture

### Upgrade notes

- crate version is now `0.3.0`
- `[providers.discord]` is the preferred config surface; legacy `[discord]` remains compatible
- routes may set `sink = "discord"`; omitting it still defaults to Discord in this release
