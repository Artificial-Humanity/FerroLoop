# FerroHost: vendor adapters in their own repository

Status: accepted for #635. The owner accepted all decisions as recommended on 2026-11-28 (section 9).

## 1. Goals

The owner gave these goals (2026-11-26 and 2026-11-28):

1. **FerroLoop knows no vendors.** Outside the adapters, FerroLoop and the systems connected to it know as little about vendors as possible. Example: the model list in FerroDeck's spin-up dialog comes from the adapter, and the adapter asks the vendor (its CLI, a web API, an inference server). This is a pattern for every vendor touchpoint, not only for the model list.
2. **One repository for the adapters.** A single GitHub repository holds the host adapters, with one directory for each vendor: Claude, Codex, Antigravity, Muse, Grok and locally hosted models.
3. **Inside each vendor, a split by touchpoint.** The code that touches FerroWire, FerroStore, FerroHost, the Hub and the other systems is kept apart. Some overlap inside one vendor's directory is acceptable.
4. **Cleaner development.** A vendor CLI update, or an inference engine update, changes one directory. Tests find the defect in that directory.
5. **Cleaner deployment.** A vendor fix can ship without a broad FerroLoop change.

## 2. What the code does today

Survey of `main` at `a24ad898` (2026-11-28).

* **The host is already vendor-neutral.** `crates/host` and `crates/host-proto` (about 42,500 lines with tests) host and supervise a child process. They contain no vendor logic.
* **There are four adapter mechanisms, and most vendor logic uses none of them.**

  | Mechanism | Place | Used for |
  |---|---|---|
  | `VendorHostAdapter` | `crates/core/src/vendor_adapter.rs` | Launch, auth probe, Claude transcripts. Only Claude and Codex implement it. Most of its methods (turn delivery, readiness, catalog, teardown) have no caller. |
  | `VendorVersionAdapter` | `crates/core/src/vendor_adapter.rs` (moved to `ferrohost/contracts/src/doctor.rs` as `Doctor` in #651) | Versions, update policy, Doctor. All five CLIs. Fully trait-driven. |
  | `VendorCliAdapter` | `crates/wire/src/vendor_adapter.rs` | Launch specs for seven vendors. Its interrupt, reset and paste methods disagree with what the dispatcher does. |
  | `VendorDescriptor` | `crates/core/src/vendor.rs` | Display names, MCP paths, environment prefixes. FerroDeck never receives it. |

  The table shows `main` at the time of the survey. Later, the launch, session and screen data types moved to `ferrohost/contracts/src/` in #652. `VendorHostAdapter` and `VendorCliAdapter` stay in their crates. They now extend the `Launch` and `Session` contracts, and `VendorCliAdapter` also extends `Screen` (#635).

* **A closed enum carries vendor identity.** `VendorRoute` (`crates/wire/src/identity.rs`) has one variant for each vendor. It is saved in `routes.json`. `git grep VendorRoute -- crates` finds it on 1,043 lines, tests included. 835 of those lines name a variant (`VendorRoute::Claude` and the others). Outside separate test files, Wire has 507 such lines, the Hub 184 and the CLI 86. Those figures still include test modules inside source files.
* **Vendor logic outside any adapter** (approximate lines of production code):

  | Area | Vendor-specific content | Lines |
  |---|---|---|
  | Wire discovery | Reads `~/.claude`, `~/.codex`, `~/.gemini`, `~/.muse`, `~/.grok` | 2,300 |
  | Wire delivery | Claude socket and bound host, Codex queue and app-server control, Antigravity RPC, Muse, Grok | 3,300 |
  | Wire screen and paste | Ready, busy and sign-in detection; paste engine with Claude and Muse branches | 2,300 |
  | Hub discovery | Model lists, quota, context windows, transcript parsing for every vendor | 4,800 |
  | Hub lifecycle | Codex home and trust, Claude resume, Muse windows, startup-prompt answers, remodel | 2,800 |
  | Hub quota and usage | Claude OAuth usage, Antigravity language server, usage log scanners | 1,850 |
  | Core | Permission compilers for five vendors, local and cloud provider enums | 3,500 |
  | CLI | Hook payload sniffing, MCP config paths | 1,100 |
  | FerroDeck | Vendor picker, model lists, effort lists, permission previews, labels, colours | about 1,000 |

* **FerroDeck has no live catalog.** The spin-up dialog uses model lists written in the UI. Three effort lists disagree (UI, Hub, adapters). No endpoint returns a vendor's models, efforts, context windows or permission modes.
* **Useful groundwork exists.** `crates/core/src/install/arch_check.rs` already stops the Hub, Wire and the host from depending on `fl-vendor-adapters`, and keeps a legacy allowlist that must not grow. Version and Doctor logic shows that a fully trait-driven vendor area works.
* **Deployment assumes one repository.** One `fl` binary runs the Hub, Wire and the host (`fl host serve`), and seat supervisors run that same binary again. The installer builds one commit offline and leaves submodules empty. The build stamp (`crates/core/build/stamp.rs`) assumes one repository. The six existing submodules are snapshots that have drifted since 2026-11-01. FerroHost must not repeat that.

## 3. Principles

1. **Vendor ignorance.** Outside FerroHost, a vendor is an opaque `VendorId` plus the data its adapter returns. Shared code has no vendor names, no vendor paths and no vendor variants. A CI check enforces this (section 7).
2. **Adapters describe themselves.** Each adapter returns a descriptor (name, label, icon and colour token) and live catalogs (models, efforts, context windows, permission modes, launch options). FerroLoop shows what it receives. FerroDeck builds its menus and forms from it.
3. **One contract for each touchpoint** (interface segregation). FerroLoop defines small contracts, one for each system it owns: catalog, launch, session, Wire delivery, screen, usage, state, Doctor and MCP. An adapter implements the contracts it supports. An unsupported contract returns `Unsupported`, and FerroLoop handles that in one generic way.
4. **Dependencies point at the contracts** (dependency inversion). Adapters depend on the contracts crate. FerroLoop depends on the contracts crate. Only the composition root (`fl-cli`, as today) links the concrete adapters.
5. **Overlap stays inside the vendor.** Code that two touchpoints of one vendor share (paths, transcript format, session-id rules, version parsing) goes in that vendor's `common/` module. It never moves into FerroLoop.
6. **Authority stays with FerroLoop.** Where FerroLoop must prove an action is allowed (for example the paste authority that `HostedPastePolicy` protects today), FerroLoop creates a token, and the adapter can use it but not create one.

## 4. Repository layout

New repository `Artificial-Humanity/FerroHost`:

```
FerroHost/
  contracts/            ferrohost-contracts: the contracts and their data types
  host/                 fl-host daemon                      (from crates/host)
  proto/                host protocol and client            (from crates/host-proto)
  registry/             ferrohost-adapters: builds the list of all adapters
  testkit/              fake host, PTY harness, capture replay, contract conformance suite
  adapters/
    claude/
      src/
        lib.rs          the adapter: implements each contract by calling the modules below
        common/         Claude internals shared by the modules below
        catalog.rs      models, efforts, permission modes, launch options      (Hub, FerroDeck)
        launch.rs       launch and resume plans, permission compile, update switch (Hub, host)
        session.rs      resume eligibility, transcripts, teardown               (Hub)
        wire.rs         route payload, discovery, delivery, confirmation, interrupt, reset (FerroWire)
        screen.rs       screen profile and classifier, startup prompts        (FerroWire, host)
        usage.rs        quota, usage sources, context usage                    (Hub, FerroWatch)
        state.rs        versioned schema of Claude data that FerroStore keeps  (FerroStore)
        doctor.rs       versions and update policy                             (Doctor)
        mcp.rs          MCP configuration writer                               (FerroGate, MCP)
      fixtures/         real screen captures, transcripts, CLI output; one folder per CLI version
      tests/
    codex/              the same, plus app_server/ (app-server control)
    antigravity/
    muse/
    grok/
    local/              locally hosted models: one module for each engine (Ollama, Lemonade, OpenAI-compatible)
```

Each `adapters/<vendor>` is one crate (`ferrohost-<vendor>`). Each module file matches one contract, so the split follows the FerroLoop system the code touches. Code shared by two modules of one vendor goes in `common/`.

## 5. Contracts

All contracts are in `ferrohost-contracts`. That crate depends on no FerroLoop crate. It holds the data types the contracts use, so adapters never need `fl-core`.

| Contract | FerroLoop caller | Methods (summary) | Replaces |
|---|---|---|---|
| `Adapter` | registry | `vendor_id`. `Catalog`, `Launch`, `Session` and `Screen` extend `Adapter`. `Doctor` keeps its own `vendor_id`. The Hub computes the capabilities of an adapter (which contracts it implements). The adapter does not declare them. | `VendorDescriptor`, UI label and colour tables |
| `Catalog` | Hub, FerroDeck | `descriptor` (label and colour token), `built_in`, and `catalog(cx)`. `catalog(cx)` returns one `VendorCatalog` snapshot: the models with their efforts and context windows, and the permission modes. The model list and the permission-mode list each carry a provenance: where it came from (live, cache, built-in) and how long it is valid. Efforts and context windows share the provenance of the model list. `descriptor` stays on `Catalog` until phase 4 merges the launch tiers. `launch_options` come later, with their first consumer. | UI model and effort lists, Hub `discovery.rs` model functions |
| `Launch` | Hub, host | `preflight`, `probe_auth`, `prepare_launch`, `prepare_resume` (argv, environment, working directory), `compile_permissions`, `apply_update_policy` | `VendorHostAdapter` launch methods, `VendorCliAdapter`, `core/permissions/compile/*` |
| `Session` | Hub | `resume_eligibility`, `find_transcript`, `normalize_transcript`, `repair_transcript`, `archive`, `delete` | Claude transcript functions in core, Hub resume code |
| `Wire` | FerroWire | `decode_route`, `discover`, `capture_env_route`, `persona_hint`, `route_is_dead`, `deliver`, `deliver_operator_prompt`, `confirm_delivery`, `plan_interrupt`, `reset` | `VendorRoute` matches, dispatcher and identity vendor branches, `codex_control` |
| `Screen` | FerroWire, host | `screen_profile` (composer style, placeholder rules, bracketed paste), `classify` (Ready, Busy, Blocked with prompt, SignIn, Unknown), `startup_prompts` | `classify_hosted_screen_blocker`, startup-prompt code in the Hub |
| `Usage` | Hub, FerroWatch | `quota`, `usage_sources`, `context_usage` | `direct_quota.rs`, `usage/*`, `context_window.rs` |
| `State` | FerroStore (through the Hub and Wire) | `schema_version`, `migrate` for the vendor payload that FerroLoop stores without reading it | Claude resume state, vendor fields in hosted-session records |
| `Doctor` | Doctor | versions, update policy, daemon facts | `VendorVersionAdapter` (kept, moved) |
| `Mcp` | FerroGate, MCP | `config_targets`, `write_config` | `crates/mcp/src/vendor/*`, CLI vault MCP paths |

**What FerroLoop keeps, now generic:**

* `GET /api/v1/vendors` returns each descriptor and its capabilities. `GET /api/v1/vendors/{id}/catalog` returns the catalog. FerroDeck builds the spin-up dialog, the model and effort menus and the permission preview from these answers.
* `routes.json` stores `{ vendor, native_id, payload }`. The payload belongs to the adapter. FerroLoop does not read it.
* The hosted-session record stores `vendor`, `model` and `effort` as opaque values, plus a vendor payload with a schema version.
* Generic engines stay in FerroLoop: the paste engine, delivery fences, the queue, respawn and remodel. They call the contracts and receive values such as a `ScreenProfile`. They have no vendor branches.

## 6. Deployment and versioning

### Recommended: one binary, FerroHost as a pinned dependency

* FerroLoop's `Cargo.toml` names FerroHost as a git dependency at an exact commit. `Cargo.lock` records it. There is no submodule.
* `fl` stays one binary. The host still runs as `fl host serve`, and supervisors still start the same binary again.
* **A vendor fix** is one FerroHost PR, then one small FerroLoop PR that moves the pinned commit. If the host crate did not change, the deployment restarts the Hub and Wire only, as deployment 5 did. Seats keep running.
* **Build identity** records both commits. The build stamp adds `FERROHOST_COMMIT`. `HostBuildInfo`, the install receipt and Doctor's `G7.release-identity` check include it. A FerroHost commit that is not the pinned one is `warn`.
* **Installer.** `fl install --from-git` extracts the reviewed commit from local git objects and builds it offline with `--locked`. It creates each submodule path as an empty directory (`crates/install/src/git.rs`), so a submodule would not work. For the pinned dependency, the installer also needs FerroHost's source at the pinned commit. It gets it from a local FerroHost clone that the installer fetches before the offline step, and it checks that the commit matches the one in `Cargo.lock`. `cargo vendor` into the build tree is the fallback.
* **Access to the FerroHost repository.** FerroLoop is public. If FerroHost is public too (D7), builds, CI and the installer fetch it without credentials. If it is private, every fetch needs a credential: the machine account's token through a git credential helper (with `CARGO_NET_GIT_FETCH_WITH_CLI=true`) on the build host, and a deploy key or token secret in FerroLoop CI. Outside adopters could then not build FerroLoop.
* **Versions.** `ferrohost-contracts` uses semantic versions. A change that breaks a contract is a major version. The host protocol keeps its own major and minor handshake and feature bits.
* **CI in both directions.**
  * FerroHost CI runs each adapter's tests alone, the conformance suite, and the macOS and Windows host jobs that live in FerroLoop today.
  * FerroHost CI also builds FerroLoop `main` against the FerroHost branch with a Cargo `[patch]`. A FerroHost change that breaks FerroLoop fails before it merges.
  * FerroLoop CI builds against the pinned commit only.
* **No drift.** The pin moves only through a PR. A scheduled job opens that PR when FerroHost `main` moves. This is the opposite of the existing submodules.

### Alternative: adapters as separate processes

Each adapter would be its own executable, and FerroLoop would talk to it over JSON-RPC, as editors talk to language servers. A vendor fix would then ship as one new adapter executable with no `fl` rebuild. The cost: a protocol for every contract, a process to supervise for each vendor, and latency on screen classification, which runs often during delivery. This design keeps it as a later option, because the in-process contracts can be put behind that protocol without changing an adapter.

## 7. Enforcement and tests

* **Vendor-literal check.** A CI check refuses vendor names, vendor home paths (`~/.claude` and the others) and vendor environment variable names in FerroLoop code outside the composition root and test fixtures. It starts with an allowlist of today's files and fails when the allowlist grows. The allowlist must reach zero before the repository split.
* **Dependency check.** It extends `arch_check.rs`:
  * contracts depend on no FerroLoop crate. This covers normal, build and target-specific dependencies. The check does not read dev-dependencies, so the tests of the contracts can use FerroLoop crates;
  * an adapter depends on the contracts only;
  * only `fl-cli` links the registry.
* **Each adapter tests alone.** `cargo test -p ferrohost-claude` runs without FerroLoop. Fixtures are real captures, kept in one folder for each CLI version. A vendor update adds a fixture folder, and a failing test names the classifier or parser that broke.
* **Conformance suite.** `testkit` runs the same contract tests against every adapter. Examples: the catalog has a default model, a launch plan has no secrets in argv, the screen classifier answers each captured state, and every stored payload migrates.
* **Fake adapter.** `testkit` has a fake vendor with a made-up name. FerroLoop's own tests use it, which proves the generic code works for a vendor it has never seen.
* **Mutation testing.** Contract call sites get mutation checks, as the Lab Manager uses in reviews today.

## 8. Migration

The separation happens inside the FerroLoop repository first. The repository split comes last. Moving code across repositories while the boundaries still change would make every step a two-repository change.

| Phase | Content | Result |
|---|---|---|
| 1 | Create `ferrohost-contracts` in the workspace. Merge the four adapter mechanisms into the contracts. Existing adapters implement them, with no behaviour change. | One adapter model |
| 2 | **Catalog first.** `Catalog` contract, `GET /api/v1/vendors` and `/catalog`, FerroDeck spin-up and model menus from the catalog. Remove the UI lists. | The owner's example works; the first visible result |
| 3 | **Opaque identity.** Replace the `VendorRoute` variants with `{ vendor, native_id, payload }`. Read both formats of `routes.json` for one release, then write the new one only. Same for vendor fields in hosted-session records. | FerroLoop no longer matches on vendors |
| 4 | **Move one vendor and one touchpoint at a time**, smallest first (Grok, Muse, Antigravity, local, Codex, Claude). Each PR moves one cluster (for example Grok discovery) behind its contract, with the real captures as fixtures. | The allowlist shrinks with each PR |
| 5 | Vendor-literal allowlist at zero. Dependency rules on. | The boundary is enforced |
| 6 | **Repository split.** Move the FerroHost directory to its own repository with its history (`git filter-repo`). Switch to the pinned dependency, then change the build stamp, installer, receipt, Doctor and CI (section 6). | Separate repository, one `fl` binary |

Phases 1 to 3 change shared files (dispatcher, identity, lifecycle). Each one needs a short pause on other PRs in those files. Phase 4 PRs are small and can run in parallel, one vendor each. Phase 6 needs a freeze of one day on host and adapter PRs.

## 9. Decisions

The owner accepted every recommendation on 2026-11-28 ("All").

| # | Decision | Accepted |
|---|---|---|
| D1 | Repository name | `FerroHost` |
| D2 | Do the host daemon and protocol (`host/`, `proto/`) go into FerroHost, or stay in FerroLoop? They are vendor-neutral. | Into FerroHost, as separate crates from the adapters. The host and the adapters are tested together on real PTY captures, and #635 already places the host there. |
| D3 | Adapters in process (pinned dependency, one binary) or as separate processes | In process now. Keep separate processes as a later option (section 6). |
| D4 | Separate in the repository first and split last, or split first | Separate first, split last (section 8) |
| D5 | Locally hosted models: one `local` adapter with a module for each engine, or one adapter for each engine | One `local` adapter. Ollama, Lemonade and OpenAI-compatible servers share most of their API. |
| D6 | Crate names | `ferrohost-contracts`, `ferrohost-<vendor>`, `ferrohost-adapters`; `fl-host` and `fl-host-proto` keep their names |
| D7 | FerroHost visibility | Public, like FerroLoop. A private FerroHost needs credentials in every build and blocks outside adopters (section 6). |

The owner created `Artificial-Humanity/FerroHost` (public, empty) on 2026-11-28. It stays empty until phase 6. Phases 1 to 5 happen in this repository (D4).

## 10. Related

#635 (this design), #646 (FerroLoop under a machine account), #497 (the name FerroHost), #217 (direct hosting of vendor CLIs), `docs/vendor-runtimes.md`, `docs/host-foundation.md`.
