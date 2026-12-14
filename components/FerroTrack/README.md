# FerroTrack (`fl-github`)

<p align="center">
  <img src="docs/assets/ferrotrack-hero.jpg" alt="FerroTrack records and review illustration" width="100%" />
</p>

**Two-tier records and findings tracking for FerroLoop: GitHub Issues as the GitHub tier, an append-only `fl/ledger` branch for gate-run, attempt and decision evidence, and the pull-request REST client behind tiered PR governance.**

FerroTrack is an independent sub-product of the [FerroLoop](https://github.com/FerroLoop/Agent-Orchestration-Platform) suite. This README covers the standalone `fl-github` library in `components/FerroTrack`. The platform CLI uses the integrated `fl-github` under `crates/github`. The documents in [docs/](docs/) describe the behavior of the FerroLoop commands `fl github ...` and `fl record ...`.

## What lives here, and what does not

| In this crate (`fl-github`) | In FerroLoop (`fl-core`, `fl`) |
| --- | --- |
| `GithubTracker`: records and findings as GitHub issues, with label and metadata-block encoding, divergence detection and repair, conflict detection, and the issue an escalated item becomes. | The `Tracker` and related store traits, the local store, gates and the gate engine, and the CLI. |
| `GithubLedger`: the `fl/ledger` branch (init, publish, read, verify, quarantine, decision comments). | The routing map (`RoutingMap`), the routing tracker (`TieredTracker`) and the escalation protocol (marks and tombstones). |
| Credentials (`EnvToken`, `AppCredentials`) and the blocking REST and GraphQL `Client`. | The configuration file and the commands that read it. |
| Pull-request REST operations: create, get, list commits, files and reviews, request reviewers, submit a review, merge. | The pure pull-request policy engine, `fl_core::pr_policy` (see [Tiered PR governance](#tiered-pr-governance)). |
| An in-process fake GitHub, behind the `fake` feature, for tests. | |

The crate implements `fl-core` traits (`Tracker`, `Handles`, `GithubTier`, `RemoteLedger`) and needs a local store for what it remembers: `GithubTracker::open` takes `fl-core`'s `Bindings` role, and `GithubLedger::new` takes `LedgerMemory` (`Bindings`, `LedgerCache` and `Outbox`). `fl_core::MemStore` from the pinned core implements these traits. Any other backend must implement the traits from that same `fl-core` Git source and revision.

## Two-tier tracking

A project can keep its records and findings in two places at once ([docs/routing.md](docs/routing.md)):

* the **local tier**, the project's local store, for developer-level items such as code, code quality and unit tests;
* the **GitHub tier**, a bound GitHub repository's Issues, for human-level items such as design, product and security review.

Each new record or finding goes to one tier by its **area** (a short name such as `code` or `design`) through the project's routing map. The starting areas are `code` and `tests` (local) and `design`, `product` and `security` (GitHub), with `security` marked sensitive; a sensitive item is never sent to a repository that is not private. The routing map and the router are in `fl-core`; this crate provides the GitHub tier the router calls.

Records move through the states `todo`, `doing`, `review`, `done` and `needs_human`, by transitions that name the gates that must pass first. These states are defined in `fl-core`; here they appear as issue labels. This record and state model is the tracking model; this crate stores it, and the board view of it (a Kanban board) lives in FerroLoop's hub, not in this crate.

### How an item looks in GitHub ([docs/github-tracker.md](docs/github-tracker.md))

* A record is an issue with the labels `fl:record` and one state label such as `fl:record/doing`. A finding is an issue with `fl:finding` and one state label such as `fl:finding/reproduced`. An item in a routed project also carries `fl:area/<name>`.
* Fields a label cannot hold live in a metadata block at the end of the body, an HTML comment (`<!-- fl:meta ... -->`) holding one line of JSON with an `fl_format` number. A block with an unknown field, trailing text or an unknown format is refused, never half-read.
* Open or closed is a projection that fl writes and never reads state from: a record in `done` and a finding in `fixed` are closed as completed, a `withdrawn` finding is closed as not planned.
* **Divergence and repair.** On every read the state label, the block and the open or closed status are compared. If they disagree the item is reported as diverged, neither side is adopted, and a repair rewrites the labels and status from the block.
* **Conflicts.** GitHub has no conditional update, so fl detects a crossing write (by re-reading the issue before writing and by checking the timeline and body edit history around its write) and reports a `Conflict` error rather than success. The doc states which parts of the underlying model were measured against GitHub and which were not.
* **Security findings** are written only to a repository whose visibility reads as `private`, checked on every raise.
* **Creates** are two calls (the issue, then its labels), carry a create key so a lost answer can be searched for before a retry, and verify that GitHub's answer matches what was sent.

## Gate-verified findings

A finding is a claim about a record. Its states are `raised`, `reproduced`, `assigned`, `fixed` and `withdrawn`. The rule that makes it gate-verified is enforced by FerroLoop, which runs gates: a finding is not actionable until a gate fails because of it (`fl finding reproduce` is refused unless the gate currently fails), and `fl finding verify` closes it only when the reproduction now passes and every other gate that passed before still passes. This crate stores each finding's state on its issue, in the state label and the metadata block, and keeps the evidence of each decision on the ledger.

## Local-to-GitHub escalation

An item in the local tier can be escalated to GitHub ([docs/routing.md](docs/routing.md), "Escalating an item"). The escalation protocol itself (marking the local item "escalating", then replacing it with a tombstone) is in `fl-core` and the CLI. This crate supplies the GitHub half: `GithubTracker::create_escalated` makes the issue, which records who escalated it, why, and the item's old local IRI (in a block of `fl_format` 3), and `find_escalated` (a method of the `fl_core::routing::GithubTier` trait, which `GithubTracker` implements, not an inherent method) finds an issue a stopped escalation may already have made, by its create key (an `Iri`), so a rerun never makes a second one. Nothing sensitive is escalated to a repository that is not private.

## The `fl/ledger` branch ([docs/github-ledger.md](docs/github-ledger.md))

By default every gate run and attempt stays in the local store. A project that keeps its records in GitHub can also publish the evidence of each *decision* to an append-only branch, `fl/ledger`, that every machine working on the project reads, plus one comment per decision on the issue it concerns.

* **Layout.** The branch shares no history with the code and holds a `format` file, a `README.md`, a `quarantine.jsonl` when a line has been quarantined, and JSON Lines segments under `runs/<key>/<n>.jsonl` (one directory per gate), `attempts/<key>/<n>.jsonl` (per project) and `decisions/<key>/<n>.jsonl` (per record or finding). A key is the first 32 hexadecimal digits of the SHA-256 of the item's IRI. A segment closes before it would pass 256 KiB.
* **Append-only, and checked.** Readers check that each file only grows and refuse a ledger that was rewritten. `GithubLedger::verify` walks every commit from the first to the head, checks that each only adds lines or segments, and checks that no id sits on two different lines. A line that cannot be read stops reads of its directory until it is quarantined: quarantine appends a line naming it, and nothing is removed.
* **Publish before the state change.** A decision (a move, a check tied to a record, a reproduction, a verification) publishes itself and the entries it rests on in one commit before the state change it supports; if the commit cannot be made, the decision is refused and nothing changes. An attempt is the exception: a failed publish is a warning and the next decision publishes it.
* **Two modes.** With an active ruleset on `fl/ledger` holding `non_fast_forward` and `deletion`, the mode is *protected*: GitHub refuses a rewrite or deletion and fl detects an edit. Otherwise (no ruleset, or a plan that does not offer rulesets) it is *detection-only*: fl detects a rewrite, a deletion or an edit, but nothing prevents them. `init` prints the `gh api` command an administrator runs to add the ruleset; the credential is not meant to hold Administration permission.
* **Disclosure.** On a repository that is not private, nothing machine-specific is published: output excerpts become `null`, error detail becomes a fixed text, and the paths an attempt touched become a count. The repository's visibility is read live before every decision. If a private repository is made public later, excerpts already in the ledger's history become public with it; the doc lists this as a known limit.
* **Decision comments.** Each decision posts one comment on its issue with a hidden `<!-- fl:decision {"id":...} -->` marker. Names are escaped so a comment mentions no one and links no issue by accident. A comment that could not be posted can be recovered later from the ledger.

## Tiered PR governance

Pull-request governance is split across two crates, and the split matters:

* **Policy: `fl_core::pr_policy` in FerroLoop.** A pure, deterministic engine that evaluates commit `Co-authored-by:` trailers, changed file paths against protected path patterns (by default `.github/**`, `.fl/manifest.json` and `.agents/**`), the agent registry, and structured `<!-- fl-review: ... -->` review markers. It enforces a tier hierarchy of `assistant` or `custom:<slug>`, then `lead(<project>)`, then `lab_manager`, then `owner`. It performs no I/O and is not part of this repository.
* **GitHub access: `fl_github::pr` in this crate.** The REST operations the CLI's `fl github pr` needs, with no policy of their own: `create_pr`, `get_pr`, `list_pr_commits`, `list_pr_files`, `list_pr_reviews`, `request_pr_reviewers`, `submit_pr_review` and `merge_pr` (with `MergeMethod` of `merge`, `squash` or `rebase`). Every function takes a `Client`, so the caller chooses the credential per call: the module documents routing tracker credentials to creation and inspection, and a Reviewer App's (`<slug>[bot]`) credentials to formal reviews and merges. `merge_pr` sends the head SHA the caller expects.

Details that come from reading `src/pr.rs`: a renamed file is listed under both its new and old path (the old one may be protected); a file or commit listing that reaches GitHub's cap (3000 files, 250 commits) is an error rather than a short list; and a review whose author's account was deleted is attributed to `ghost` instead of failing the listing. The `reviewer_logins` setting, which limits which logins' reviews may carry an agent marker, is part of the `fl` config described in [docs/github-tracker.md](docs/github-tracker.md); it is not read by this crate.

## Credentials and client

* `EnvToken` reads `FL_GITHUB_TOKEN`, then `GITHUB_TOKEN` (an empty value counts as unset). `AppCredentials` signs a short-lived JWT with the App's RSA private key (PEM, via `ring`), looks up the App's installation on the bound repository, exchanges it for an installation token and renews it before it expires. The key is read from a file and never appears in a message; a message may name the path.
* There is no fallback from one source to the other.
* `Client` is a blocking client (`ureq`) for REST and GraphQL. It classifies every answer once so a failure is not read as data, reports rate limits rather than waiting them out, and reads at most 10 MiB per answer ([docs/github-tracker.md](docs/github-tracker.md), "Limits and costs").

## Features and testing

The `fake` feature compiles an in-process fake GitHub (`fake::FakeGithub`, on a loopback port, with a fake git layer for the ledger). The crate's own tests always have it. The fake proves structure, not integration: it agrees with the code because both were written from the same reading of GitHub's documentation.

`tests/live.rs` checks that reading against GitHub itself. All 18 tests in it are `#[ignore]`d, so `cargo test` skips them. Once dependencies are available, **`cargo test --workspace` needs no access to GitHub**. To run the live tests, use `components/FerroTrack` as the working directory and provide throwaway repositories and a token (see the "The live tests" section of [docs/github-tracker.md](docs/github-tracker.md#the-live-tests) and of [docs/github-ledger.md](docs/github-ledger.md#the-live-tests)):

```bash
FL_GITHUB_LIVE_REPO=owner/throwaway-repo \
  cargo test -p fl-github --test live -- --ignored --nocapture --test-threads=1
```

They create issues and append to `fl/ledger` and never delete either, so use only private, throwaway repositories (`FL_GITHUB_LIVE_PUBLIC_REPO`, `FL_GITHUB_LIVE_EMPTY_REPO` and `FL_GITHUB_LIVE_READ_ONLY_TOKEN` enable more ledger tests; an unset one skips its test). The docs record when the live tests last passed and with which credential; they have not been run writing as a GitHub App.

## Why `fl-core` is pinned

`fl-github` depends on `fl-core`, a crate in the FerroLoop workspace, for its error type, store traits, ids and the policy types it re-exports. `Cargo.toml` uses `crates/core` from the platform repository at `rev = "af85c42feb097fa2e1e483391c774a2044dfce0c"`, and `Cargo.lock` is committed. The pin keeps the standalone build tied to the pull-request summary types this code populates. The dev-dependency on `fl-core` enables its `conformance` feature for the tests.

## Installation

FerroTrack is a library crate and needs Rust 1.98 or newer (edition 2024):

```bash
git clone https://github.com/FerroLoop/Agent-Orchestration-Platform.git
cd Agent-Orchestration-Platform/components/FerroTrack
cargo build --locked
```

With a platform checkout next to your project directory, add the standalone crate from `components/FerroTrack` to your `Cargo.toml`.

```toml
[dependencies]
fl-github = { path = "../Agent-Orchestration-Platform/components/FerroTrack" }
```

Cargo fetches the pinned `fl-core` from GitHub on the first build.

## Verification

Run these commands from `components/FerroTrack` in the platform checkout.

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --workspace -- -D warnings
cargo test --workspace
```

## Documentation

* [docs/github-tracker.md](docs/github-tracker.md): records and findings in GitHub Issues.
* [docs/github-ledger.md](docs/github-ledger.md): the `fl/ledger` branch.
* [docs/routing.md](docs/routing.md): routing items between the local store and GitHub, and escalation.

Those documents write commands as `fl ...` and refer to FerroLoop's shared-gates manifest ([sharing-gates.md in FerroLoop](https://github.com/Artificial-Humanity/FerroLoop/blob/af85c42feb097fa2e1e483391c774a2044dfce0c/docs/sharing-gates.md)); the commands belong to the FerroLoop CLI.

## License

Apache-2.0. See [LICENSE](LICENSE).
