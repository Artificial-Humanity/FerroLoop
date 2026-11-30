# Director model + multi-tier: design (Ferris, 2026-11-30)

Source of owner decisions: Notes branch `kayla/kaggle-multi-tier`, `Kaggle/ferroloop-multi-tier-gaps.md` sections 7-9. STATUS: APPROVED by the owner 2026-11-30 ("I approve", in Ferris's session). Slice 1 started in parallel with the presets chain (low file overlap).

This file is the plan of record, copied from the working plan and corrected where the slice 1 implementation proved a fact wrong. The **Slice** tags say which slice implements each part.

## Owner decisions (2026-11-30)
- Nodes: top = Workspace (virtual). Below: Projects, nested by store parent links only; placement on disk is free (A /projects/a, B /projects/a/b, C /projects/c, D /other-projects/d; a project outside the workspace dir, e.g. ~/Projects/Kaggle/..., can sit under the Workspace).
- One supervising role: Director (replaces Lab Manager, Lead, Project Lead, Project Director/Manager). An agent directs ONE node; several Directors may share a node; a project need not have a Director.
- Coverage by inheritance: effective Director(s) of a node = Directors assigned to the nearest ancestor node (self included) that has any. Covering = directing.
- FerroLoop = mechanism, not policy: no hard-coded participation limits; rules live in the workspace's own instruction files (.agents).
- Several Directors on a node: any may take a request; sender picks by duty fit, then workload, then random.
- Review: co-Directors of the same node may review each other (peers yes); a lower-node Director may NOT review a higher Director's request; an ancestor Director may approve directly (skipping levels allowed).
- Workspace node = `artificial-humanity`.
- Pick: skip exited sessions; if no live Director at a level, notify the next level up. Do not log the pick in the PR body. A PR is transferable: the author may ask another Director up the chain.
- Coverage is logical: review chain, reports_to, @tree: and hydration follow store parent links, not directories.

## Design (from research on main ffe20333)
- **No store migration** (slice 1, confirmed). Keep stored role slugs (registry/events, wire messages whose digest includes the role string, GitHub review markers, hosted session records). One authority resolver maps at use sites: `lead` -> Director of its project; `lab_manager` -> Director of the Workspace node; `director` for new registrations. Old slugs stay readable aliases. Ferris/Kayla/Jarvis re-register once as `director`.
  - Correction: `director` is not new. `AgentRole::Director` already existed (wire `director`, catalog label "Project Director"). Slice 1 keeps the stored value and gives it the new meaning in the resolver: a `director` directs its primary project. The section 8 idea "today's `director` = Director of its parent node" is not adopted. No decoder mapping changed.
  - Correction: the store already holds the parent link (`AreaRecord.parent`, format step `FORMAT_WITH_AREA_PARENT` = 10). No format change is needed, but the first parent link written raises the store to format 10, and older fl builds then refuse the store. Upgrade every fl binary that opens the workspace store before the first link.
- **Directed node** = the agent's primary project (area); a `lab_manager` directs the Workspace; an agent whose primary project is the Workspace area directs the Workspace. Effective Director = nearest assigned ancestor. Extra areas confer no direction. (Slice 1: `fl_core::authority::DirectorTree`, `directs`, `director_of`, `effective_directors`.)
- **Legacy gate** (slice 1, added): the Director model governs only once an active `director` agent exists or any area has a parent link (`DirectorTree::in_use`). Until then every review decision is exactly the legacy Lead / Lab Manager one (differential test over the legacy fixtures). The live registry has neither today.
- **Review chain** (slice 1). Eligible = Directors of the author's effective node (excluding co-authors; peers allowed) and every ancestor node's Directors (skip allowed). Directors of descendant nodes are never eligible for an ancestor's PR. `RequiredTier` gets `Director { area, eligible }`; keep Lead/LabManager variants; upgrade MCP/UI clients first.
  - Implemented: the chain starts at the PR project's level, raised to the highest level on that chain that a co-author directs; every non-co-author Director from there to the Workspace is eligible, nearest level first, names sorted within a level. No eligible Director -> Owner. A broken tree (cycle, dangling parent, more than 32 links) fails closed to Owner. Protected paths, unattributed commits, unknown co-authors and Owner-authored PRs still require the Owner.
  - Correction: the variant field is `area`, not `node` (this plan says to avoid "node" in code). JSON: `{"tier":"director","area":"a","eligible":["adir2","jarvis"]}`; old variants unchanged (`{"tier":"lead","project":"x"}`, `{"tier":"lab_manager"}`, `{"tier":"owner"}`). Display: `director(<area>)`. `authorize_agent_action` accepts any name in `eligible`.
  - An old MCP/UI client cannot decode the `director` tier. It is emitted only once the gate is on, so upgrade those clients before the first `director` registration or parent link.
- reports_to: Directors of the nearest ancestor with any (list; add reports_to_all; keep the 7 string sites). (Slice 2.)
- Policy out of code: the 4 "one Lead per project" checks (store/state.rs:741,1014; core/mem.rs:1323,1484; hub/agents.rs:170,311) removed or made config. (Slice 2.)
- **Config**: Owner-protected `.agents/ferroloop.toml` (read from the workspace, never a PR head): Workspace node key, duties/path globs per Director, pick policy, virtual-node instruction locations.
  - Slice 1 reads only `[directors] workspace_node = "artificial-humanity"`, from `<workspace root>/.agents/ferroloop.toml` (the CLI finds the workspace root from its working directory, the hub from its repo root). A missing or invalid file or key gives no Workspace area: the Workspace level is then unnamed and directed by `lab_manager` agents only. `.agents/**` is a protected path, so a PR that changes the file needs the Owner. The file does not exist yet; adding it is an Owner change.
  - Duties, path globs, pick policy and instruction locations: later slices.
- Pick: `fl agent pick --area <slug> --role director [--duty d]` (skip exited; duty fit; fewest queued wire messages + unacked review notices; seeded random; escalate a level when none live). Used by senders and `fl github pr create` notify. Approval stays open to any eligible Director. (Slice 3. Until then `fl github pr create` notifies the first eligible Director.)
- Wire: add `@tree:<slug>[/<role>]` (descendants via parent links); keep `@<group>`; ship after all decoders upgrade. (G5, later slice.)
- Hydration (G3): walk store parent links; per ancestor: its directory's AGENTS/WORKFLOW/PERSONA if it has a path, else configured location (default `.agents/projects/<node>/`); role files `.agents/roles/<node>/director.md`. Path checks must allow registered project roots OUTSIDE the workspace directory (owner: placement free); keep symlink/containment checks relative to each registered root. Per vendor: scoped read allow (Claude) or capped inline content. (G3, later slice; it uses `fl_core::authority::parent_chain`.)
- **Prerequisite: parent links** (slice 1). No area has one today. Command: `fl agent area set-parent <area> <parent>` and `fl agent area set-parent <area> --none` (not `fl area set-parent`). It refuses an unknown area or parent, a self link, a cycle, and a link that leaves any area deeper than 32 links.
  - Known gap: the hub's display hierarchy (`project_hierarchy::ancestors`, now built on the shared core walk) still shows a link only when the display names nest (`A` / `A/B`). A link between areas whose names do not nest governs authority but shows as top-level in the hub roster until the UI slice.
- Avoid the word "node" in code (already = machine hosts, hub/nodes.rs:56). Code says "area" and "level"; the config key `workspace_node` is owner-facing and kept as approved.
- Not changed in slice 1: workflow step approval tiers (`workflow.rs` `ApprovalTier`) still use the legacy Lead / Lab Manager rule.

## Estimate
G1+G2 merged ~1,050-1,100 prod + ~1,000 tests (resolver, chain, tier, reports_to, wire selectors, one-Lead checks to config, CLI/UI labels, set-parent); routing config + pick ~350 + 300; G3 ~250; G5 ~200. Gate ~3,000 LOC, 10-12 working days, separate PRs: resolver + chain first.

Slice 1 actual: about 520 production and 760 test lines (set-parent, shared ancestry walk, resolver, review chain, workspace config key).

## Slices
1. Parent links (`fl agent area set-parent`), shared ancestry walk in core, authority resolver, tree-derived PR review chain, `[directors] workspace_node`. (This PR.)
2. `reports_to` from the tree; the one-Lead checks out of code; CLI/UI/MCP labels and `RequiredTier::Director` support in clients.
3. Routing config and the pick.
4. G3 hydration, G5 `@tree:`.

## Acceptance (owner allowed a test child project)
Kaggle/Multi-Tier-Test with a test Director/agents (test-agent grant: Codex gpt-6.1-terra medium; Antigravity Hydrogen medium after #702): PR routing up the chain, reports_to, inherited instructions at hydration, @tree:kaggle delivery, pick skipping an exited Director; then archive/remove.

## Later (not gate)
G4 ancestor state scopes, G6 reparent/rename (#310; Kaggle-Gemma4 -> Kaggle/Gemma4-SWE archive, key kaggle-gemma4 unchanged), G7 resource ledger (governor-style; interim Append runtime at group:kaggle), G8 archive lifecycle, G9 bootstrap template.
