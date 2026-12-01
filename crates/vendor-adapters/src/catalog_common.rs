//! Helpers that the vendor `Catalog` implementations share (#635, FerroHost phase 2): the
//! permission postures and permission presets a vendor's compiler accepts, effort labels, reading
//! vendor cache files under
//! [`CatalogContext::home`] (one file, or the JSON files of one directory), and logging what a
//! cache parser or the local live probe left out.

use std::collections::{BTreeMap, BinaryHeap};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fl_core::permissions::{
    AutoApproval, CODEX_HOSTED_WRITABLE_ROOTS_NOTE, Capability, CompileRefusal, CompiledPlan,
    Effect, Origin, PermissionPolicy, Posture, Preset as RulePreset, PresetPolicy, ReceiptClass,
    ReceiptSubject, SandboxChoice, Transport, UnenforcedDefaults, Vendor, VendorFacts, compile,
    compile_axes, compile_posture,
};
use fl_core::vendor_adapter::{
    CatalogContext, CatalogSource, EffortOption, MAX_JSON_SAFE_INTEGER, PermissionModeOption,
    PermissionPreset, Provenance, VendorAdapterError,
};

use crate::catalog_parse::ParseReport;

/// The largest vendor cache file a catalog reads: 1 MiB, the Hub discovery's
/// `MODEL_FILE_MAX_BYTES` (`crates/hub/src/discovery.rs`), so a cache that discovery cannot read
/// is not served by the catalog either. A bigger file is an error, so a damaged or hostile file
/// cannot make the Hub hold a large buffer.
pub(crate) const MAX_CACHE_FILE_BYTES: u64 = 1024 * 1024;

/// Postures in the order FerroDeck's spin-up dialog lists them today.
const POSTURES_IN_DISPLAY_ORDER: [Posture; 5] = [
    Posture::Ask,
    Posture::AcceptEdits,
    Posture::Auto,
    Posture::Plan,
    Posture::Bypass,
];

/// The postures that `vendor`'s permission compiler accepts at launch, in display order, with
/// [`Posture::default`] marked as the default when the compiler accepts it.
///
/// Each posture is compiled as a launch compiles it (`compile_posture` with a PTY transport, no
/// proven facts and the vendor's default automatic approval), so the list never offers a posture
/// that a launch then refuses. Pure: no I/O.
pub(crate) fn permission_modes_for(vendor: Vendor) -> Vec<PermissionModeOption> {
    let facts = catalog_facts(vendor);
    POSTURES_IN_DISPLAY_ORDER
        .into_iter()
        .filter(|&posture| {
            compile_posture(vendor, &facts, posture, vendor.default_auto_approval()).is_ok()
        })
        .map(|posture| PermissionModeOption {
            posture,
            is_default: posture == Posture::default(),
        })
        .collect()
}

/// The facts every catalog compile uses: a PTY transport and nothing proven, and for Codex a
/// hosted launch ([`VendorFacts::remote_app_server`]): a `codex --remote unix://` client of the
/// shared app-server, the Hub's normal launch form (remote control is on unless
/// `FL_WIRE_REMOTE_CONTROL` turns it off). The catalog has no view of that switch, so the Codex
/// texts describe the hosted launch, and its hosted-only sentences say "hosted" (#697). The
/// launch argv differs between the two forms only by the empty `writable_roots` list; the
/// posture list and the unenforced-defaults choice are the same.
pub(crate) fn catalog_facts(vendor: Vendor) -> VendorFacts {
    VendorFacts::new(Transport::Pty).with_remote_app_server(vendor == Vendor::Codex)
}

/// Display labels for the effort ids that vendors share (owner choice A, 2026-11-29). An id not
/// listed here gets no label, and FerroDeck shows the id. The default effort is marked by
/// `default_effort`, never in a label. No vendor offers `none` or `ultra`, so they have none.
const EFFORT_LABELS: [(&str, &str); 6] = [
    ("minimal", "Minimal"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "Extra high"),
    ("max", "Maximum"),
];

/// The display label of effort `id` ([`EFFORT_LABELS`]), or `None` for an id not listed there.
/// Ids are compared exactly, as the launch passes them.
pub(crate) fn effort_label(id: &str) -> Option<String> {
    EFFORT_LABELS
        .iter()
        .find(|(known, _)| *known == id)
        .map(|(_, label)| (*label).to_owned())
}

/// The effort option for `id`, labelled from [`EFFORT_LABELS`].
pub(crate) fn effort(id: &str) -> EffortOption {
    EffortOption {
        id: id.to_owned(),
        label: effort_label(id),
    }
}

/// Effort options for `ids`, in order, labelled from [`EFFORT_LABELS`].
pub(crate) fn efforts(ids: &[&str]) -> Vec<EffortOption> {
    ids.iter().map(|&id| effort(id)).collect()
}

/// One of the owner's four permission presets (2026-11-29), before the vendor's posture list and
/// permission compiler filter it. A preset sets the posture, the sandbox and a rule set (owner
/// decision on #668): the three everyday presets keep the vendor's sandbox on; "Read only" and
/// "Work in the project" carry a [`RulePreset`]. "Ask before changes" has no rule set ("Really
/// ask", owner decision 2026-11-29), so it compiles no workspace allow that could skip the
/// prompt (documented for Claude's `permissions.allow`; inferred for Grok's `--allow`, see
/// docs/vendor-runtimes.md), and "Full access" turns the sandbox off and has none either; for
/// both the vendor's own default rules apply.
struct PresetSpec {
    id: &'static str,
    label: &'static str,
    /// The fixed description, or `None` when the text comes from the compiled plan
    /// ([`auto_description`], the `auto` preset).
    description: Option<&'static str>,
    posture: Posture,
    sandbox: SandboxChoice,
    rules: Option<RulePreset>,
    requires_confirmation: bool,
    is_default: bool,
}

/// The owner's presets in display order. "Work in the project" allows the web, as the default
/// spin-up does (owner decision, 2026-11-29); "Ask before changes" grants nothing, so edits,
/// commands and the web all ask first.
const PRESETS: [PresetSpec; 4] = [
    PresetSpec {
        id: "read-only",
        label: "Read only",
        description: Some("Reads and plans. Makes no changes."),
        posture: Posture::Plan,
        sandbox: SandboxChoice::VendorDefault,
        rules: Some(RulePreset::ReadOnly),
        requires_confirmation: false,
        is_default: false,
    },
    PresetSpec {
        id: "ask",
        label: "Ask before changes",
        description: Some("Asks before each change or command."),
        posture: Posture::Ask,
        sandbox: SandboxChoice::VendorDefault,
        rules: None,
        requires_confirmation: false,
        is_default: false,
    },
    PresetSpec {
        id: "workspace",
        label: "Work in the project",
        description: None,
        posture: Posture::Auto,
        sandbox: SandboxChoice::VendorDefault,
        rules: Some(RulePreset::WorkspaceWeb),
        requires_confirmation: false,
        is_default: true,
    },
    PresetSpec {
        id: "full-access",
        label: "Full access",
        description: Some("No limits. Can change any file and run any command."),
        posture: Posture::Bypass,
        sandbox: SandboxChoice::Off,
        rules: None,
        requires_confirmation: true,
        is_default: false,
    },
];

/// The description of a preset with the `auto` posture, from who approves each action there:
/// nobody ([`AutoApproval::Native`]), the vendor's automatic reviewer, or the user, and from
/// what the compiled plan grants exactly ([`Grants`]). It says that the preset makes changes in
/// the project only when the plan grants the workspace-write allow (else the vendor's own
/// settings decide which changes it can make), and that it can use the web only when the plan
/// grants the web allow.
fn auto_description(auto_approval: AutoApproval, grants: Grants) -> String {
    let subject = if grants.writes {
        "Edits the project"
    } else {
        "Works in the project"
    };
    let web = if grants.web { " and uses the web" } else { "" };
    let approval = match auto_approval {
        AutoApproval::Native if grants.writes => " without asking.",
        AutoApproval::Native => ".",
        AutoApproval::VendorReviewer => "; an automatic reviewer approves each action.",
        AutoApproval::AskHuman => "; asks you when the vendor wants approval.",
    };
    // Fail-safe: an open sandbox network is disclosed even when the web allow is not granted
    // exactly (another of its lines is downgraded).
    let network = match (grants.open_network, grants.server_network) {
        (true, true) => SERVER_NETWORK_SENTENCE,
        (true, false) => OPEN_NETWORK_SENTENCE,
        (false, _) => "",
    };
    let settings = match (grants.writes, auto_approval) {
        (true, _) => "",
        (false, AutoApproval::Native) => {
            " The vendor's own settings decide which changes it can make without asking."
        }
        (false, _) => " The vendor's own settings decide which changes it can make.",
    };
    format!("{subject}{web}{approval}{network}{settings}")
}

/// What the `auto` description adds when any exact line of the plan's web allow opens the
/// sandbox network ([`opens_sandbox_network`]) rather than web tools only ("Open the network",
/// owner decision 2026-11-29), whether or not the whole web allow is granted exactly.
const OPEN_NETWORK_SENTENCE: &str = " Commands can reach any host on the network.";

/// [`OPEN_NETWORK_SENTENCE`] when the open network is Codex's `network_access=true`
/// ([`SERVER_NETWORK_FORM`]). A hosted Codex seat is a `--remote` client of the shared
/// app-server, which runs the sandbox, and it is not yet runtime-proven that the server applies
/// the key (#697). The sentence still says that commands can reach any host (the safe side) and
/// marks only the hosted case unproven; it never reads as a closed network. It is terse so that
/// the hosted Codex `workspace` text stays within the 256 bytes that deployed FerroDeck clients
/// accept (#699).
const SERVER_NETWORK_SENTENCE: &str = " Commands can reach any host (unproven if hosted).";

/// The native form of a web allow that a hosted Codex seat passes to the shared app-server
/// rather than to a sandbox of its own ([`SERVER_NETWORK_SENTENCE`]).
const SERVER_NETWORK_FORM: &str = "network_access=true";

/// The native forms of a web allow that open the sandbox network to every host for commands,
/// as the compiler records them on the allow's receipt lines: Codex's workspace-write sandbox
/// setting and Muse's network mode. The plan has no typed field for this (a receipt line
/// keeps no surface), so the native form is the narrowest signal the plan carries; a web allow
/// whose native forms are tool rules (`WebFetch`, `WebSearch`) is scoped to those tools.
const SANDBOX_NETWORK_FORMS: [&str; 2] = ["network_access=true", "--sandbox-network enabled"];

/// Whether any exact receipt line of a rule allow of `network_web` in `plan` opens the sandbox
/// network: its native form is one of [`SANDBOX_NETWORK_FORMS`]. Other lines of the same allow
/// may be downgraded; the network is still open.
fn opens_sandbox_network(plan: &CompiledPlan) -> bool {
    web_allow_has_exact_form(plan, |form| SANDBOX_NETWORK_FORMS.contains(&form))
}

/// Whether any exact receipt line of a rule allow of `network_web` in `plan` has a native form
/// that `matches`.
fn web_allow_has_exact_form(plan: &CompiledPlan, matches: impl Fn(&str) -> bool) -> bool {
    plan.receipts.iter().any(|line| {
        line.subject == ReceiptSubject::Capability(Capability::NetworkWeb)
            && line.origin == Origin::Rule
            && line.effect == Some(Effect::Allow)
            && line.class == ReceiptClass::Exact
            && line.native.iter().any(|form| matches(form))
    })
}

/// What a compiled plan grants exactly ([`grants_exactly`]) of the allows that the preset
/// descriptions claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Grants {
    /// The rule allow of `fs_write_workspace`.
    writes: bool,
    /// The rule allow of `network_web`.
    web: bool,
    /// An exact line of the web allow opens the sandbox network for commands
    /// ([`opens_sandbox_network`]), even when the whole allow is not granted exactly.
    open_network: bool,
    /// That open network is Codex's `network_access=true` ([`SERVER_NETWORK_FORM`]), which a
    /// hosted seat passes to the shared app-server, unproven to apply there.
    server_network: bool,
}

/// Whether a vendor can launch a preset's posture, sandbox and rule set, and what the preset's
/// description then gains.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PresetFit {
    /// The vendor refuses the preset: it is left out.
    Refused,
    /// The vendor accepts the preset.
    Offered {
        /// The sentences the description gains, in order.
        notes: Vec<&'static str>,
        /// [`UnenforcedDefaults::Acknowledge`] when the preset compiles only by acknowledging
        /// canonical defaults that the vendor cannot enforce.
        unenforced_defaults: UnenforcedDefaults,
        /// Which of the rule set's workspace-write and web allows the compiled plan grants
        /// exactly; the `auto` description claims only those.
        grants: Grants,
    },
}

/// The owner's presets whose posture is in `modes` and that `fit` does not refuse, in display
/// order ([`finish_presets`]). `auto_approval` is who approves actions at the `auto` posture; it
/// sets that preset's description ([`auto_description`]). `fit` gives, from a preset's posture,
/// sandbox choice and rule set, whether the preset is kept, the sentences its description gains
/// and its unenforced-defaults choice. Tests use it to drive [`finish_presets`] with a fake fit.
#[cfg(test)]
fn presets_from(
    modes: &[PermissionModeOption],
    auto_approval: AutoApproval,
    fit: impl Fn(Posture, SandboxChoice, Option<RulePreset>) -> PresetFit,
) -> Vec<PermissionPreset> {
    finish_presets(shared_presets(modes, auto_approval, fit), modes)
}

/// The owner's presets ([`PRESETS`]) whose posture is in `modes` and that `fit` does not refuse,
/// in [`PRESETS`] order, before [`finish_presets`].
fn shared_presets(
    modes: &[PermissionModeOption],
    auto_approval: AutoApproval,
    fit: impl Fn(Posture, SandboxChoice, Option<RulePreset>) -> PresetFit,
) -> Vec<PermissionPreset> {
    PRESETS
        .iter()
        .filter(|spec| modes.iter().any(|mode| mode.posture == spec.posture))
        .filter_map(|spec| {
            let PresetFit::Offered {
                notes,
                unenforced_defaults,
                grants,
            } = fit(spec.posture, spec.sandbox, spec.rules)
            else {
                return None;
            };
            let (description, notes) = match spec.description {
                Some(text) => (text.to_owned(), notes),
                None => {
                    // When the plan does not grant workspace writes, the base text already says
                    // the vendor's settings decide the changes: the workspace-write note would
                    // repeat it.
                    let repeated = ungranted_allow_note(Capability::FsWriteWorkspace);
                    let notes = notes
                        .into_iter()
                        .filter(|note| grants.writes || *note != repeated)
                        .collect();
                    (auto_description(auto_approval, grants), notes)
                }
            };
            Some(PermissionPreset {
                id: spec.id.to_owned(),
                label: spec.label.to_owned(),
                description: Some(with_notes(&description, notes)),
                posture: spec.posture,
                sandbox: spec.sandbox,
                auto_approval: None,
                rules: spec.rules,
                unenforced_defaults,
                requires_confirmation: spec.requires_confirmation,
                is_default: spec.is_default,
            })
        })
        .collect()
}

/// `description` followed by `notes`, joined by spaces.
fn with_notes(description: &str, notes: Vec<&str>) -> String {
    std::iter::once(description)
        .chain(notes)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The order presets are listed in, by posture: from the posture that changes least on its own
/// to the one that changes most. The owner's presets ([`PRESETS`]) are already in this order, so
/// a tailored preset ([`TailoredPreset`]) lands between them by its posture, after any owner
/// preset with the same posture.
const PRESET_POSTURE_ORDER: [Posture; 5] = [
    Posture::Plan,
    Posture::Ask,
    Posture::AcceptEdits,
    Posture::Auto,
    Posture::Bypass,
];

/// The kept presets in display order ([`PRESET_POSTURE_ORDER`]; a stable sort, so the order
/// within one posture is kept), with the default and the advanced-only rule applied.
///
/// The default is "Work in the project". When that preset is left out, the first owner preset
/// whose posture is the default of `modes` is the default; else there is none. A preset that
/// asks for confirmation (full access) and a tailored preset (an id not in
/// [`SHARED_PRESET_IDS`]) are never made the default.
///
/// Advanced only (owner decision on #668): when every kept preset asks for confirmation, that
/// is, full access would be the only preset, no preset is offered, so the client shows the
/// advanced permission controls directly.
fn finish_presets(
    mut presets: Vec<PermissionPreset>,
    modes: &[PermissionModeOption],
) -> Vec<PermissionPreset> {
    presets.sort_by_key(|preset| {
        PRESET_POSTURE_ORDER
            .iter()
            .position(|&posture| posture == preset.posture)
    });
    if presets.iter().all(|preset| preset.requires_confirmation) {
        return Vec::new();
    }
    if !presets.iter().any(|preset| preset.is_default) {
        let default_posture = modes.iter().find(|mode| mode.is_default).map(|m| m.posture);
        if let Some(preset) = presets.iter_mut().find(|preset| {
            Some(preset.posture) == default_posture
                && !preset.requires_confirmation
                && SHARED_PRESET_IDS.contains(&preset.id.as_str())
        }) {
            preset.is_default = true;
        }
    }
    presets
}

/// The ids of the owner's presets ([`PRESETS`]). They keep their meaning on every vendor, so a
/// tailored preset never uses one.
pub(crate) const SHARED_PRESET_IDS: [&str; 4] = ["read-only", "ask", "workspace", "full-access"];

/// A permission preset that one adapter adds to the owner's presets (owner decision
/// 2026-11-30, P6 slice E): a vendor working mode under a plain name, such as Antigravity's
/// plan mode. It sets the posture and sandbox and can pin the reviewer for auto. The vendor's
/// default rules apply and a launch compiles only the axes (`LaunchPermission::Axes`). It is never
/// the default and never acknowledges unenforced defaults.
///
/// A working mode is not a permission boundary: the user or the agent can leave it in the chat.
/// The description says what the compiled plan emits and never claims that something is
/// blocked. The preset is offered only when its posture is listed, its axes compile, `describes`
/// is not empty, and the plan has an exact receipt line for each native form in `describes`, so
/// the fixed description always matches what a launch emits.
///
/// A preset promises no more than the plan enforces. An axes-only plan has no rule set, so it
/// records none of the default receipt lines that carry the shared presets' notes (such as MCP
/// tool calls the vendor never gates); `notes` restates each of those that applies, with the
/// same sentence the shared presets use.
#[derive(Clone, Copy, Debug)]
pub(crate) struct TailoredPreset {
    /// A vendor-specific id, prefixed with the vendor id; never one of [`SHARED_PRESET_IDS`].
    pub(crate) id: &'static str,
    pub(crate) label: &'static str,
    /// The description, derived from the receipts named in `describes`. `notes`, then the
    /// compiled plan's notes ([`fit_from`]) that `notes` does not already have, follow it.
    pub(crate) description: &'static str,
    /// The fixed notes for what the plan does not enforce, in order: the same sentences the
    /// shared presets use (such as [`MCP_UNGATED_NOTE`] and [`VENDOR_DECIDES_REST_NOTE`]).
    pub(crate) notes: &'static [&'static str],
    pub(crate) posture: Posture,
    pub(crate) sandbox: SandboxChoice,
    pub(crate) auto_approval: Option<AutoApproval>,
    /// The receipt lines that the description describes: for each, the subject and the native
    /// forms of a line that must be in the compiled plan and exact.
    pub(crate) describes: &'static [(ReceiptSubject, &'static [&'static str])],
}

/// Whether `plan` has an exact receipt line about `subject` whose native forms are `native`.
fn has_exact_line(plan: &CompiledPlan, subject: ReceiptSubject, native: &[&str]) -> bool {
    plan.receipts.iter().any(|line| {
        line.subject == subject
            && line.class == ReceiptClass::Exact
            && line
                .native
                .iter()
                .map(String::as_str)
                .eq(native.iter().copied())
    })
}

/// `spec` as `vendor` offers it, or `None` when it is not offered: its id is a shared one, its
/// posture is not in `modes`, it describes no receipt line (an empty `describes` would pass the
/// check vacuously), its axes do not compile ([`compile_preset`] with no rule set), or the plan
/// lacks an exact receipt line that the description describes.
fn tailored_preset(
    vendor: Vendor,
    modes: &[PermissionModeOption],
    spec: &TailoredPreset,
) -> Option<PermissionPreset> {
    if SHARED_PRESET_IDS.contains(&spec.id)
        || spec.describes.is_empty()
        || !modes.iter().any(|mode| mode.posture == spec.posture)
    {
        return None;
    }
    let compiled =
        compile_preset(vendor, spec.posture, spec.sandbox, None, spec.auto_approval).ok()?;
    if !spec
        .describes
        .iter()
        .all(|(subject, native)| has_exact_line(&compiled.0, *subject, native))
    {
        return None;
    }
    let PresetFit::Offered {
        notes,
        unenforced_defaults,
        ..
    } = fit_from(Ok(compiled), spec.posture, spec.sandbox)
    else {
        return None;
    };
    Some(PermissionPreset {
        id: spec.id.to_owned(),
        label: spec.label.to_owned(),
        description: Some(with_notes(
            spec.description,
            spec.notes
                .iter()
                .copied()
                .chain(notes.into_iter().filter(|note| !spec.notes.contains(note)))
                .collect(),
        )),
        posture: spec.posture,
        sandbox: spec.sandbox,
        auto_approval: spec.auto_approval,
        rules: None,
        unenforced_defaults,
        requires_confirmation: spec.posture == Posture::Bypass
            || spec.sandbox == SandboxChoice::Off,
        is_default: false,
    })
}

/// The plan a launch of `posture`, `sandbox` and `rules` would compile for `vendor`, with the
/// catalog facts ([`catalog_facts`]) and either the chosen reviewer or the vendor's default
/// automatic approval, plus the unenforced-defaults choice that the plan needs.
///
/// With a rule set the full permission compiler ([`compile`]) runs on the rule set's rules under
/// the preset's posture and sandbox, first with [`UnenforcedDefaults::Refuse`]. Only when that
/// is refused does it compile again with [`UnenforcedDefaults::Acknowledge`] ("accept the gap",
/// owner decision on #668), and the plan is kept only when each deny it leaves unenforced is a
/// canonical default (a capability that no rule of the rule set names); otherwise the first
/// refusal stands. With no rule set, only the posture and sandbox axes compile
/// ([`compile_axes`]) and the vendor's default rules stand.
fn compile_preset(
    vendor: Vendor,
    posture: Posture,
    sandbox: SandboxChoice,
    rules: Option<RulePreset>,
    auto_approval: Option<AutoApproval>,
) -> Result<(CompiledPlan, UnenforcedDefaults), CompileRefusal> {
    let facts = catalog_facts(vendor);
    let auto_approval = auto_approval.unwrap_or_else(|| vendor.default_auto_approval());
    let Some(rules) = rules else {
        return compile_axes(vendor, &facts, posture, sandbox, auto_approval)
            .map(|plan| (plan, UnenforcedDefaults::Refuse));
    };
    let mut policy = rules.policy().with_auto_approval(auto_approval);
    policy.posture = posture;
    policy.sandbox = sandbox;
    policy.unenforced_defaults = UnenforcedDefaults::Refuse;
    let refused = compile(vendor, &facts, &policy);
    settle_preset_compile(refused, &policy, |policy| {
        let mut policy = policy.clone();
        policy.unenforced_defaults = UnenforcedDefaults::Acknowledge;
        compile(vendor, &facts, &policy)
    })
}

/// The decision of [`compile_preset`] for a rule set, from the compile with
/// [`UnenforcedDefaults::Refuse`] (`refused`) and, only when that is refused, the compile with
/// [`UnenforcedDefaults::Acknowledge`] (`acknowledge`, given `policy`). A plan under `refuse` is
/// kept as is. An acknowledged plan is kept only when every deny it leaves unenforced is a
/// canonical default of `policy` ([`acknowledges_only_canonical_defaults`]); otherwise, or when
/// the second compile is refused too, the first refusal stands and the preset is hidden. The
/// compiler's acknowledge mode also accepts named denies, so this check is the only thing that
/// keeps a named deny from being acknowledged.
fn settle_preset_compile(
    refused: Result<CompiledPlan, CompileRefusal>,
    policy: &PermissionPolicy,
    acknowledge: impl FnOnce(&PermissionPolicy) -> Result<CompiledPlan, CompileRefusal>,
) -> Result<(CompiledPlan, UnenforcedDefaults), CompileRefusal> {
    let refusal = match refused {
        Ok(plan) => return Ok((plan, UnenforcedDefaults::Refuse)),
        Err(refusal) => refusal,
    };
    match acknowledge(policy) {
        Ok(plan) if acknowledges_only_canonical_defaults(&plan, policy) => {
            Ok((plan, UnenforcedDefaults::Acknowledge))
        }
        _ => Err(refusal),
    }
}

/// Whether every deny that `plan` leaves unenforced is a canonical default of `policy`: a
/// capability that no rule of `policy` names. A named deny the vendor cannot enforce is never
/// acknowledged for a preset.
fn acknowledges_only_canonical_defaults(plan: &CompiledPlan, policy: &PermissionPolicy) -> bool {
    acknowledged_denies(plan).all(|capability| policy.rules_for(capability).next().is_none())
}

/// The capabilities whose deny `plan` leaves unenforced, in order.
fn acknowledged_denies(plan: &CompiledPlan) -> impl Iterator<Item = Capability> + '_ {
    plan.unenforced
        .iter()
        .filter(|item| item.kind == Effect::Deny)
        .map(|item| item.capability)
}

/// The capabilities whose canonical ask `plan` leaves ungated: the vendor runs them without
/// asking. The compiler lists them whatever the unenforced-defaults choice.
fn ungated_asks(plan: &CompiledPlan) -> impl Iterator<Item = Capability> + '_ {
    plan.unenforced
        .iter()
        .filter(|item| item.kind == Effect::Ask)
        .map(|item| item.capability)
}

/// The note for MCP tool calls that the vendor does not gate ([`ungated_ask_note`]). A tailored
/// preset whose vendor never gates MCP tool calls carries it as a fixed note
/// ([`TailoredPreset::notes`]), as its axes-only plan records no ask to leave ungated.
pub(crate) const MCP_UNGATED_NOTE: &str = "Does not ask before MCP tool calls.";

/// The note of a tailored preset whose vendor settings that FerroLoop does not pin (such as
/// Codex's `~/.codex` sandbox and command rules) still decide what the text does not describe.
pub(crate) const VENDOR_DECIDES_REST_NOTE: &str = "The vendor's own settings decide the rest.";

/// The fixed sentence a preset's description gains for an ask on `capability` that the vendor
/// does not gate.
fn ungated_ask_note(capability: Capability) -> &'static str {
    match capability {
        Capability::FsReadWorkspace => "Does not ask before reading project files.",
        Capability::FsReadExternal => "Does not ask before reading files outside the project.",
        Capability::FsWriteWorkspace => "Does not ask before changing project files.",
        Capability::FsWriteExternal => "Does not ask before changing files outside the project.",
        Capability::FsWriteProtected => {
            "Does not ask before changing protected paths such as .git."
        }
        Capability::ShellExec => "Does not ask before shell commands.",
        Capability::NetworkWeb => "Does not ask before web access.",
        Capability::McpToolCall => MCP_UNGATED_NOTE,
    }
}

/// The sentence a preset's description gains, instead of [`ungated_ask_note`], for an
/// external-write ask that a hosted Codex plan leaves ungated because the shared app-server sets
/// the extra writable roots ([`CODEX_HOSTED_WRITABLE_ROOTS_NOTE`], #697). Codex still asks before
/// writes outside the workspace and those roots, so the generic sentence would overstate it.
/// Terse, as [`SERVER_NETWORK_SENTENCE`], for the 256-byte limit of deployed clients (#699).
pub(crate) const HOSTED_CODEX_ROOTS_SENTENCE: &str = "Hosted: server adds writable folders.";

/// The sentence for each ask that `plan` leaves ungated ([`ungated_asks`]): the
/// [`HOSTED_CODEX_ROOTS_SENTENCE`] for an external-write default whose receipt line carries
/// [`CODEX_HOSTED_WRITABLE_ROOTS_NOTE`], else [`ungated_ask_note`].
fn ungated_ask_notes(plan: &CompiledPlan) -> impl Iterator<Item = &'static str> + '_ {
    let hosted_roots = plan.receipts.iter().any(|line| {
        line.subject == ReceiptSubject::Capability(Capability::FsWriteExternal)
            && line.class == ReceiptClass::Unsupported
            && line.note == CODEX_HOSTED_WRITABLE_ROOTS_NOTE
    });
    ungated_asks(plan).map(move |capability| {
        if hosted_roots && capability == Capability::FsWriteExternal {
            HOSTED_CODEX_ROOTS_SENTENCE
        } else {
            ungated_ask_note(capability)
        }
    })
}

/// The capabilities whose rule allow `plan` does not grant (a receipt line for the allow is a
/// stricter downgrade or unsupported: the vendor has no native form for it, or withdrew it), in
/// order, each once.
fn ungranted_allows(plan: &CompiledPlan) -> Vec<Capability> {
    let mut capabilities = Vec::new();
    for line in &plan.receipts {
        let ReceiptSubject::Capability(capability) = line.subject else {
            continue;
        };
        if line.origin == Origin::Rule
            && line.effect == Some(Effect::Allow)
            && matches!(
                line.class,
                ReceiptClass::StricterDowngrade | ReceiptClass::Unsupported
            )
            && !capabilities.contains(&capability)
        {
            capabilities.push(capability);
        }
    }
    capabilities
}

/// Whether `plan` grants an allow of `capability` exactly: it has a rule allow on `capability`
/// and every receipt line of that allow is exact.
fn grants_exactly(plan: &CompiledPlan, capability: Capability) -> bool {
    let mut lines = plan
        .receipts
        .iter()
        .filter(|line| {
            line.subject == ReceiptSubject::Capability(capability)
                && line.origin == Origin::Rule
                && line.effect == Some(Effect::Allow)
        })
        .peekable();
    lines.peek().is_some() && lines.all(|line| line.class == ReceiptClass::Exact)
}

/// What `plan` grants exactly of the allows that the preset descriptions claim.
fn grants_of(plan: &CompiledPlan) -> Grants {
    Grants {
        writes: grants_exactly(plan, Capability::FsWriteWorkspace),
        web: grants_exactly(plan, Capability::NetworkWeb),
        open_network: opens_sandbox_network(plan),
        server_network: web_allow_has_exact_form(plan, |form| form == SERVER_NETWORK_FORM),
    }
}

/// The fixed sentence a preset's description gains for an allow on `capability` that the
/// vendor does not grant: its own setting or prompt decides instead.
fn ungranted_allow_note(capability: Capability) -> &'static str {
    match capability {
        Capability::FsReadWorkspace => {
            "This vendor cannot be told to allow reads in the project; its own setting or prompt \
             decides."
        }
        Capability::FsReadExternal => {
            "This vendor cannot be told to allow reads outside the project; its own setting or \
             prompt decides."
        }
        Capability::FsWriteWorkspace => {
            "This vendor cannot be told to allow changes in the project; its own setting or \
             prompt decides."
        }
        Capability::FsWriteExternal => {
            "This vendor cannot be told to allow changes outside the project; its own setting or \
             prompt decides."
        }
        Capability::FsWriteProtected => {
            "This vendor cannot be told to allow changes to protected paths, such as .git; its \
             own setting or prompt decides."
        }
        Capability::ShellExec => {
            "This vendor cannot be told to allow shell commands; its own setting or prompt \
             decides."
        }
        Capability::NetworkWeb => {
            "This vendor cannot be told to allow the web; its own setting or prompt decides."
        }
        Capability::McpToolCall => {
            "This vendor cannot be told to allow MCP tool calls; its own setting or prompt \
             decides."
        }
    }
}

/// The fixed sentence an acknowledged preset's description gains for a deny on `capability`
/// that the vendor cannot enforce.
fn unenforced_note(capability: Capability) -> &'static str {
    match capability {
        Capability::FsWriteProtected => "Cannot block writes to protected paths like .git.",
        Capability::FsReadWorkspace => "Cannot block reads in the project.",
        Capability::FsReadExternal => "Cannot block reads outside the project.",
        Capability::FsWriteWorkspace => "Cannot block writes in the project.",
        Capability::FsWriteExternal => "Cannot block writes outside the project.",
        Capability::ShellExec => "Cannot block shell commands.",
        Capability::NetworkWeb => "Cannot block web access.",
        Capability::McpToolCall => "Cannot block MCP tool calls.",
    }
}

/// The sentence an `ask` preset's description gains when the plan's posture receipts are not
/// all exact: the vendor does not pin what it asks before, so its own settings may let some
/// actions through.
const ASK_NOT_EXACT_NOTE: &str =
    "The vendor's own settings may let some actions run without asking.";

/// Whether every receipt line of the `subject` axis in `plan` is exact.
fn axis_exact(plan: &CompiledPlan, subject: ReceiptSubject) -> bool {
    plan.receipts
        .iter()
        .filter(|line| line.subject == subject)
        .all(|line| line.class == ReceiptClass::Exact)
}

/// Whether `vendor` can launch a preset's posture, sandbox and rule set ([`compile_preset`]),
/// and what its description gains ([`fit_from`]).
fn compiler_fit(
    vendor: Vendor,
    posture: Posture,
    sandbox: SandboxChoice,
    rules: Option<RulePreset>,
) -> PresetFit {
    fit_from(
        compile_preset(vendor, posture, sandbox, rules, None),
        posture,
        sandbox,
    )
}

/// The [`PresetFit`] of a preset compile: [`PresetFit::Refused`] when it was refused. Otherwise
/// the description gains, in order, a fixed sentence for each acknowledged deny
/// ([`unenforced_note`]), one for each rule allow the plan does not grant
/// ([`ungranted_allow_note`]), one for each ask the vendor does not gate ([`ungated_ask_notes`],
/// whatever the acknowledgement), for an `ask` preset whose posture receipts are not all exact,
/// that the vendor's own settings may let some actions run without asking, and, for a
/// sandbox-off preset whose sandbox receipt is not exact, that the vendor's own sandbox can stay
/// on. The fit also carries which of the
/// workspace-write and web allows the plan grants exactly ([`grants_of`]), which sets the
/// `auto` description.
fn fit_from(
    compiled: Result<(CompiledPlan, UnenforcedDefaults), CompileRefusal>,
    posture: Posture,
    sandbox: SandboxChoice,
) -> PresetFit {
    let Ok((plan, unenforced_defaults)) = compiled else {
        return PresetFit::Refused;
    };
    let mut notes = Vec::new();
    if unenforced_defaults == UnenforcedDefaults::Acknowledge {
        notes.extend(acknowledged_denies(&plan).map(unenforced_note));
    }
    notes.extend(
        ungranted_allows(&plan)
            .into_iter()
            .map(ungranted_allow_note),
    );
    notes.extend(ungated_ask_notes(&plan));
    if posture == Posture::Ask && !axis_exact(&plan, ReceiptSubject::Posture) {
        notes.push(ASK_NOT_EXACT_NOTE);
    }
    if !axis_exact(&plan, ReceiptSubject::Sandbox) && sandbox == SandboxChoice::Off {
        notes.push("The vendor's own sandbox, if any, stays on.");
    }
    PresetFit::Offered {
        notes,
        unenforced_defaults,
        grants: grants_of(&plan),
    }
}

/// The owner's permission presets that `vendor` can launch, in display order: those whose
/// posture [`permission_modes_for`] lists and whose posture, sandbox and rule set compile
/// ([`compile_preset`], acknowledging canonical defaults the vendor cannot enforce only when
/// needed). A preset that does not compile is left out, never offered without its rule set, and
/// when only full access is left, no preset is offered ([`finish_presets`]). Pure: no I/O.
pub(crate) fn default_presets(vendor: Vendor) -> Vec<PermissionPreset> {
    presets_for(vendor, &[])
}

/// [`default_presets`] with the adapter's `tailored` presets added ([`tailored_preset`]), in
/// display order ([`finish_presets`]). Pure: no I/O.
pub(crate) fn presets_for(vendor: Vendor, tailored: &[TailoredPreset]) -> Vec<PermissionPreset> {
    let modes = permission_modes_for(vendor);
    let mut presets = shared_presets(
        &modes,
        vendor.default_auto_approval(),
        |posture, sandbox, rules| compiler_fit(vendor, posture, sandbox, rules),
    );
    presets.extend(
        tailored
            .iter()
            .filter_map(|spec| tailored_preset(vendor, &modes, spec)),
    );
    finish_presets(presets, &modes)
}

/// Provenance of a list read from a vendor cache file: observed at the file's modification
/// time. A modification time that the catalog JSON cannot carry (before the Unix epoch, or past
/// the JSON millisecond limit) is left out, so the Hub ages the answer from its own call.
pub(crate) fn file_provenance(meta: &Metadata, max_age: Option<Duration>) -> Provenance {
    cache_provenance(meta.modified().ok(), max_age)
}

/// Provenance of a list read from vendor cache files, observed at `observed_at`. A time that the
/// catalog JSON cannot carry (before the Unix epoch, or past the JSON millisecond limit) is left
/// out, as in [`file_provenance`].
pub(crate) fn cache_provenance(
    observed_at: Option<SystemTime>,
    max_age: Option<Duration>,
) -> Provenance {
    let observed_at = observed_at.filter(|time| {
        time.duration_since(UNIX_EPOCH)
            .is_ok_and(|since| since.as_millis() <= u128::from(MAX_JSON_SAFE_INTEGER))
    });
    Provenance {
        source: CatalogSource::Cache,
        observed_at,
        max_age,
    }
}

/// Where a [`ParseReport`] came from. It sets the subject of the log line and how the counts are
/// worded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReportSource {
    /// A parser of vendor cache files (Codex, Grok, Muse). The line says "the cache parser" and
    /// keeps its plural count nouns for every count ("1 skipped rows"), as it did before.
    CacheFile,
    /// The live probe of the local engines (`local`). The line says "the live probe" and uses
    /// the singular for a count of 1 ("1 engine", "2 engines").
    LiveProbe,
}

impl ReportSource {
    /// The subject of the line that counts what was left out or changed.
    fn subject(self) -> &'static str {
        match self {
            Self::CacheFile => "the cache parser",
            Self::LiveProbe => "the live probe",
        }
    }

    /// The line that says the source is clean again.
    fn clean_again(self) -> &'static str {
        match self {
            Self::CacheFile => "the cache parse is clean again",
            Self::LiveProbe => "the live probe is clean again",
        }
    }
}

/// [`report_summary_from`] for a cache parser ([`ReportSource::CacheFile`]).
#[cfg(test)]
pub(crate) fn report_summary(report: &ParseReport) -> Option<String> {
    report_summary_from(report, ReportSource::CacheFile)
}

/// One line for the Hub log that counts what a parser or probe left out or changed, or `None`
/// for a clean result. Only counts: never a model id, a file name or file content. Rows that the
/// vendor or an owner rule hides ([`ParseReport::hidden_rows`]) are intended and are not counted.
/// `source` sets the wording of the count nouns (see [`ReportSource`]).
pub(crate) fn report_summary_from(report: &ParseReport, source: ReportSource) -> Option<String> {
    let counts = [
        (
            report.skipped_files.len() + report.unread_files,
            "skipped file",
            "skipped files",
        ),
        (
            report.refused_files,
            "refused link or special file",
            "refused links or special files",
        ),
        (report.skipped_rows.len(), "skipped row", "skipped rows"),
        (report.skipped_efforts, "skipped effort", "skipped efforts"),
        (
            report.unlisted_default_efforts,
            "unlisted default effort",
            "unlisted default efforts",
        ),
        (
            report.invalid_context_windows,
            "invalid context window",
            "invalid context windows",
        ),
        (
            report.extra_default_models,
            "extra default model",
            "extra default models",
        ),
        (
            report.truncated_labels,
            "truncated label",
            "truncated labels",
        ),
        (
            report.control_character_labels,
            "label with control characters",
            "labels with control characters",
        ),
        (
            report.truncated_windows,
            "truncated context window",
            "truncated context windows",
        ),
        (
            report.truncated_models,
            "truncated model",
            "truncated models",
        ),
        (
            usize::from(report.invalid_fetched_at),
            "invalid fetch time",
            "invalid fetch times",
        ),
        (
            report.failed_engines,
            "engine without a usable answer",
            "engines without a usable answer",
        ),
    ];
    let parts: Vec<String> = counts
        .iter()
        .filter(|(count, _, _)| *count > 0)
        .map(|&(count, one, many)| {
            let what = if count == 1 && source == ReportSource::LiveProbe {
                one
            } else {
                many
            };
            format!("{count} {what}")
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// Write [`report_summary_from`] to standard error (the Hub log, as the Hub's own catalog
/// messages) when it differs from the last summary logged for `vendor`. The adapter calls this
/// once for each `catalog()` call, and the Hub calls `catalog()` again about every 30 s, so a
/// fault that stays in the cache (or in the engines' answers) is logged once, not on each read.
/// When a vendor's result is clean again after a logged fault, one line says so. A first clean
/// result logs nothing. `source` sets the subject of the line (see [`ReportSource`]).
pub(crate) fn log_parse_report(vendor: &str, report: &ParseReport, source: ReportSource) {
    /// The last summary logged for each vendor whose last parse was not clean. A vendor with a
    /// clean last parse has no entry.
    static LAST_LOGGED: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());
    let summary = report_summary_from(report, source);
    #[cfg(test)]
    REPORTS_LOGGED.with_borrow_mut(|calls| {
        calls.push((vendor.to_owned(), source, summary.clone()));
    });
    if let Some(line) = parse_report_log_line_from(&LAST_LOGGED, vendor, source, summary) {
        eprintln!("{line}");
    }
}

#[cfg(test)]
thread_local! {
    /// Each [`log_parse_report`] call on this thread: the vendor, the source and the summary.
    /// Tests read it with [`take_reports_logged`] to see that an adapter logs its report, without
    /// reading standard error. Each test runs on its own thread, so tests do not share it.
    static REPORTS_LOGGED: std::cell::RefCell<Vec<(String, ReportSource, Option<String>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The [`log_parse_report`] calls on this thread since the last call of this function.
#[cfg(test)]
pub(crate) fn take_reports_logged() -> Vec<(String, ReportSource, Option<String>)> {
    REPORTS_LOGGED.take()
}

/// [`parse_report_log_line_from`] for a cache parser ([`ReportSource::CacheFile`]).
#[cfg(test)]
pub(crate) fn parse_report_log_line(
    last: &Mutex<BTreeMap<String, String>>,
    vendor: &str,
    summary: Option<String>,
) -> Option<String> {
    parse_report_log_line_from(last, vendor, ReportSource::CacheFile, summary)
}

/// The log line for `summary` (see [`report_summary_from`]) of `vendor` from `source`, or `None`
/// when it repeats what `last` says was logged before. Updates `last`. A poisoned lock is used as
/// it is: the map holds only strings, so a panic while it was held cannot leave it half-written.
pub(crate) fn parse_report_log_line_from(
    last: &Mutex<BTreeMap<String, String>>,
    vendor: &str,
    source: ReportSource,
    summary: Option<String>,
) -> Option<String> {
    let mut last = last.lock().unwrap_or_else(PoisonError::into_inner);
    match summary {
        Some(summary) => {
            if last.get(vendor) == Some(&summary) {
                return None;
            }
            let line = format!(
                "fl-vendor-adapters: catalog of vendor `{vendor}`: {} left out or changed \
                 entries: {summary}",
                source.subject()
            );
            last.insert(vendor.to_owned(), summary);
            Some(line)
        }
        None => last.remove(vendor).map(|_| {
            format!(
                "fl-vendor-adapters: catalog of vendor `{vendor}`: {}",
                source.clean_again()
            )
        }),
    }
}

/// Read the vendor cache file at `rel_path` under [`CatalogContext::home`].
///
/// * `Ok(None)` when the context has no home, the home directory, the file or a directory on its
///   path does not exist, or a parent of the file is not a directory (for example `~/.grok` is a regular file),
///   as the Hub's discovery falls back to its default list in those cases.
/// * `Err(Transport)` when the deadline has passed or the file cannot be read.
/// * `Err(InvalidConfig)` when the path is refused by the link policy below, is not a regular
///   file, or is larger than [`MAX_CACHE_FILE_BYTES`].
///
/// **Link policy** (the Doctor's for user-owned files, `FinalLink::Refuse` in `doctor.rs`):
///
/// * A symbolic link as the FINAL path component is never followed, whatever it points at (a
///   file, a directory, a device, a FIFO or nothing). The open uses `O_NOFOLLOW`, so a link
///   swapped in after the `lstat` check is refused too (`ELOOP`).
/// * Directories on the path may be links, but the directory that holds the file must resolve
///   (canonically) to a place under the canonical home directory. So `~/.grok` linked to another
///   directory in the home is read, and `~/.grok` linked outside the home is refused.
///
/// **Check, then open.** The directory is checked by canonicalization, and the file is then opened
/// by its full path (the resolved directory joined with the file name) with `O_NOFOLLOW`. The two
/// steps are not atomic: a process running as the same user can swap a directory on that path
/// between them. This is accepted (no `openat` on the checked directory handle), because that user
/// can already write the cache file itself.
///
/// The file is opened with `O_NONBLOCK` and checked twice (by `lstat` before the open, and by
/// `fstat` on the open handle), so a FIFO or device is never waited on or read; at most
/// [`MAX_CACHE_FILE_BYTES`] + 1 bytes are read.
///
/// `rel_path` must be lexically under the home directory: relative, with no `..` and no root
/// or prefix components; the caller passes a constant. Error messages are fixed text that names
/// `rel_path` and an I/O error kind, never the home directory or file contents.
pub(crate) fn read_cache_file(
    cx: &CatalogContext<'_>,
    vendor: &str,
    rel_path: &str,
) -> Result<Option<(Vec<u8>, Metadata)>, VendorAdapterError> {
    let rel = Path::new(rel_path);
    let invalid = |reason: String| VendorAdapterError::InvalidConfig {
        vendor: vendor.to_owned(),
        reason,
    };
    let transport = |reason: String| VendorAdapterError::Transport {
        vendor: vendor.to_owned(),
        reason,
    };
    if !rel
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(invalid(format!(
            "cache path `{rel_path}` is not inside the home directory"
        )));
    }
    let Some(home) = cx.home else {
        return Ok(None);
    };
    if cx.remaining().is_zero() {
        return Err(transport(format!(
            "the catalog deadline passed before reading `~/{rel_path}`"
        )));
    }
    let result = resolve_under_home(home, rel).and_then(|path| match path {
        Some(path) => read_regular_capped(&path, MAX_CACHE_FILE_BYTES, open_nofollow_nonblocking),
        None => Ok(None),
    });
    match result {
        Ok(found) => Ok(found),
        Err(CacheFileProblem::FinalLink) => Err(invalid(format!(
            "`~/{rel_path}` is a symbolic link; vendor cache links are not followed"
        ))),
        Err(CacheFileProblem::OutsideHome) => Err(invalid(format!(
            "the directory of `~/{rel_path}` resolves outside the home directory"
        ))),
        Err(CacheFileProblem::NotRegular | CacheFileProblem::Directory) => {
            Err(invalid(format!("`~/{rel_path}` is not a regular file")))
        }
        // One file has no budget apart from its own cap, so `OverBudget` does not occur here.
        Err(CacheFileProblem::TooLarge | CacheFileProblem::OverBudget) => Err(invalid(format!(
            "`~/{rel_path}` is larger than {MAX_CACHE_FILE_BYTES} bytes"
        ))),
        Err(CacheFileProblem::Io(kind)) => {
            Err(transport(format!("cannot read `~/{rel_path}`: {kind}")))
        }
    }
}

/// Where a vendor cache path starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CacheRoot<'a> {
    /// [`CatalogContext::home`]. Messages show it as `~`.
    Home,
    /// An absolute directory that the user named in a vendor setting, such as
    /// `$XDG_DATA_HOME`. The cache must resolve under this directory, which can be outside the
    /// home directory. Messages show it as `name`, never as its value.
    Setting { name: &'static str, path: &'a Path },
}

impl CacheRoot<'_> {
    fn shown(&self) -> &'static str {
        match self {
            Self::Home => "~",
            Self::Setting { name, .. } => name,
        }
    }

    fn described(&self) -> String {
        match self {
            Self::Home => "the home directory".to_owned(),
            Self::Setting { name, .. } => format!("`{name}`"),
        }
    }
}

/// One file that [`read_cache_dir`] read.
#[derive(Debug)]
pub(crate) struct CacheFile {
    /// The file name (UTF-8, ends in `.json`).
    pub(crate) name: String,
    pub(crate) bytes: Vec<u8>,
    /// The file's modification time, if the platform gives one.
    pub(crate) modified: Option<SystemTime>,
}

/// What [`read_cache_dir`] read from a vendor cache directory. The two counts are counts only:
/// no name of a left-out entry is kept.
#[derive(Debug, Default)]
pub(crate) struct CacheDir {
    /// The JSON files read, sorted by name.
    pub(crate) files: Vec<CacheFile>,
    /// JSON entries left out unread: a directory (such as `old.json/`), a file larger than
    /// [`MAX_CACHE_FILE_BYTES`], a file larger than the bytes left in the budget, and every
    /// entry after the first `max_files` by name.
    pub(crate) unread: usize,
    /// JSON entries refused because they are not regular files: a symbolic link (to anything),
    /// a FIFO, a device or a socket. They are never read.
    pub(crate) refused: usize,
}

/// Read every `*.json` file in the vendor cache directory `rel_dir` under `root`, sorted by
/// name.
///
/// * `Ok(None)` when the context has no home ([`CatalogContext::home`] is `None` reads no cache,
///   whatever the root), or the root, the directory or a directory on its path does not exist
///   or is not a directory.
/// * `Ok(Some(dir))` otherwise; `dir.files` is empty when the directory holds no readable JSON
///   file (for example when every JSON entry was skipped).
/// * `Err(Transport)` when the deadline passes or the directory or a file cannot be read (an
///   I/O error).
/// * `Err(InvalidConfig)` when the directory itself resolves outside the root.
///
/// A JSON file is an entry whose name has the extension `json` (as the Hub's discovery selects
/// them: `Path::extension`, case-sensitive). Other entries, and names that are not UTF-8, are
/// ignored. A file removed between the listing and the read is ignored too.
///
/// **Skipped entries.** An unusable JSON entry is skipped and counted; it never makes the whole
/// directory an error, and the other files are still read:
///
/// * [`CacheDir::refused`]: a symbolic link (whatever it points at), a FIFO, a device or a
///   socket. These are refused at `lstat`, before any open; a path swapped after that check is
///   refused on the open (`O_NOFOLLOW`) or on the handle (`fstat`). Nothing is read through a
///   link or from a non-regular file.
/// * [`CacheDir::unread`]: a directory (by `lstat`, so not a link to one), a file larger than
///   [`MAX_CACHE_FILE_BYTES`], a file larger than the bytes left in the `max_total_bytes` budget
///   (a later, smaller file can still fit), and every JSON entry after the first `max_files`
///   names in byte order. Such files are not read.
///
/// **Link policy**: the same as [`read_cache_file`] for each file, except that a refused entry
/// is skipped instead of failing the read. Directories on the path may be links, but the
/// directory must resolve (canonically) under the canonical root. The same check-then-open
/// window as [`read_cache_file`] is accepted.
///
/// **Bounds.** At most `max_files` names (the smallest by byte order) are held while listing,
/// and at most `max_total_bytes` bytes plus one are read: each file is read with a limit of the
/// smaller of [`MAX_CACHE_FILE_BYTES`] and the bytes left in the budget. The deadline is checked
/// before each directory entry.
///
/// `rel_dir` must be relative with no `..`; the caller passes a constant. Error messages are
/// fixed text that names the root (`~` or the setting name), `rel_dir` and an I/O error kind.
/// They never name the home directory, the setting's value, a file name or file contents.
pub(crate) fn read_cache_dir(
    cx: &CatalogContext<'_>,
    vendor: &str,
    root: CacheRoot<'_>,
    rel_dir: &str,
    max_files: usize,
    max_total_bytes: u64,
) -> Result<Option<CacheDir>, VendorAdapterError> {
    let shown = format!("{}/{rel_dir}", root.shown());
    let invalid = |reason: String| VendorAdapterError::InvalidConfig {
        vendor: vendor.to_owned(),
        reason,
    };
    let transport = |reason: String| VendorAdapterError::Transport {
        vendor: vendor.to_owned(),
        reason,
    };
    let rel = Path::new(rel_dir);
    if rel.as_os_str().is_empty()
        || !rel
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(invalid(format!(
            "cache directory `{shown}` is not inside {}",
            root.described()
        )));
    }
    let Some(home) = cx.home else {
        return Ok(None);
    };
    let base = match root {
        CacheRoot::Home => home,
        CacheRoot::Setting { path, .. } if path.is_absolute() => path,
        CacheRoot::Setting { name, .. } => {
            return Err(invalid(format!("`{name}` is not an absolute path")));
        }
    };
    let problem = match read_json_files(cx, base, rel, max_files, max_total_bytes) {
        Ok(found) => return Ok(found),
        Err(problem) => problem,
    };
    Err(match problem {
        DirProblem::Deadline => transport(format!(
            "the catalog deadline passed while reading `{shown}`"
        )),
        DirProblem::OutsideRoot => {
            invalid(format!("`{shown}` resolves outside {}", root.described()))
        }
        DirProblem::Io(kind) => transport(format!("cannot read `{shown}`: {kind}")),
    })
}

/// Why [`read_cache_dir`] read no files. Carries no path, file name or file content. An
/// unusable entry is not a problem of the directory: it is skipped and counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirProblem {
    Deadline,
    OutsideRoot,
    Io(ErrorKind),
}

fn read_json_files(
    cx: &CatalogContext<'_>,
    base: &Path,
    rel: &Path,
    max_files: usize,
    max_total_bytes: u64,
) -> Result<Option<CacheDir>, DirProblem> {
    let io = |error: std::io::Error| DirProblem::Io(error.kind());
    if cx.remaining().is_zero() {
        return Err(DirProblem::Deadline);
    }
    let base = match base.canonicalize() {
        Ok(base) => base,
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) => return Err(io(error)),
    };
    let dir = match base.join(rel).canonicalize() {
        Ok(dir) => dir,
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) => return Err(io(error)),
    };
    if !dir.starts_with(&base) {
        return Err(DirProblem::OutsideRoot);
    }
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) => return Err(io(error)),
    };
    // The smallest `max_files` names (byte order) seen so far; a max-heap, so the largest is
    // dropped (and counted) when one more is pushed. The listing order does not matter.
    let mut names = BinaryHeap::new();
    let mut over_cap = 0;
    for entry in entries {
        if cx.remaining().is_zero() {
            return Err(DirProblem::Deadline);
        }
        let entry = entry.map_err(io)?;
        let name = entry.file_name();
        let path = Path::new(&name);
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Some(name) = name.to_str() else {
            continue;
        };
        names.push(name.to_owned());
        if names.len() > max_files {
            names.pop();
            over_cap += 1;
        }
    }
    let names = names.into_sorted_vec();
    let mut left = max_total_bytes;
    let mut found = CacheDir {
        files: Vec::with_capacity(names.len()),
        unread: over_cap,
        refused: 0,
    };
    for name in names {
        if cx.remaining().is_zero() {
            return Err(DirProblem::Deadline);
        }
        match read_regular_within(
            &dir.join(&name),
            MAX_CACHE_FILE_BYTES,
            left,
            open_nofollow_nonblocking,
        ) {
            Ok(Some((bytes, meta))) => {
                left -= bytes.len() as u64;
                found.files.push(CacheFile {
                    name,
                    bytes,
                    modified: meta.modified().ok(),
                });
            }
            // Removed after the listing.
            Ok(None) => {}
            // A directory named `*.json`, a file past the per-file cap (the Hub's discovery
            // leaves both out too), or a file past what is left of the budget: not read.
            Err(
                CacheFileProblem::Directory
                | CacheFileProblem::TooLarge
                | CacheFileProblem::OverBudget,
            ) => found.unread += 1,
            // A link or a FIFO, device or socket: refused before anything is read.
            // `read_regular_within` does not resolve directories, so `OutsideHome` does not
            // occur here; it is refused with the rest for a complete match.
            Err(
                CacheFileProblem::FinalLink
                | CacheFileProblem::NotRegular
                | CacheFileProblem::OutsideHome,
            ) => found.refused += 1,
            Err(CacheFileProblem::Io(kind)) => return Err(DirProblem::Io(kind)),
        }
    }
    Ok(Some(found))
}

/// Why a cache file was not read. Carries no path and no file content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheFileProblem {
    /// The final path component is a symbolic link.
    FinalLink,
    /// The directory that holds the file resolves outside the home directory.
    OutsideHome,
    /// Not a regular file (a FIFO, device or socket; or a directory seen only on the open
    /// handle, which means the path changed after the `lstat` check).
    NotRegular,
    /// A directory, by `lstat`.
    Directory,
    /// Larger than the per-file cap.
    TooLarge,
    /// Within the per-file cap, but larger than the bytes left in a shared budget.
    OverBudget,
    Io(ErrorKind),
}

/// A missing path, or a parent that is not a directory: the cache is absent. ENOTDIR counts as
/// missing; Windows reports that case as ERROR_PATH_NOT_FOUND, which is already `NotFound`.
fn is_missing(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// `home/rel` with its parent directory resolved, or `None` when the home directory or the parent
/// does not exist. The parent must resolve under the canonical `home`. The returned path is only
/// checked here: the caller opens it by path later, so a same-user swap in between is possible
/// (see [`read_cache_file`]).
fn resolve_under_home(home: &Path, rel: &Path) -> Result<Option<PathBuf>, CacheFileProblem> {
    let (Some(parent), Some(name)) = (rel.parent(), rel.file_name()) else {
        return Err(CacheFileProblem::NotRegular);
    };
    let home = match home.canonicalize() {
        Ok(home) => home,
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) => return Err(CacheFileProblem::Io(error.kind())),
    };
    let dir = match home.join(parent).canonicalize() {
        Ok(dir) => dir,
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) => return Err(CacheFileProblem::Io(error.kind())),
    };
    if !dir.starts_with(&home) {
        return Err(CacheFileProblem::OutsideHome);
    }
    Ok(Some(dir.join(name)))
}

/// Read the regular file at `path`, at most `max` bytes, without following a final link.
///
/// The `lstat` pre-check runs before `open` is called, so a FIFO, device, directory, link or
/// oversized file is refused without opening it. `open` is the real opener in production
/// ([`open_nofollow_nonblocking`]); tests pass others to check this step on its own.
fn read_regular_capped(
    path: &Path,
    max: u64,
    open: impl FnOnce(&Path) -> std::io::Result<File>,
) -> Result<Option<(Vec<u8>, Metadata)>, CacheFileProblem> {
    read_regular_within(path, max, max, open)
}

/// [`read_regular_capped`] with a per-file `cap` and the bytes `left` in a shared budget. The
/// cap is checked first, so a file past the cap is [`CacheFileProblem::TooLarge`] whatever the
/// budget; a file within the cap but past `left` is [`CacheFileProblem::OverBudget`]. At most
/// the smaller of the two, plus one byte, is read.
fn read_regular_within(
    path: &Path,
    cap: u64,
    left: u64,
    open: impl FnOnce(&Path) -> std::io::Result<File>,
) -> Result<Option<(Vec<u8>, Metadata)>, CacheFileProblem> {
    let listed = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) => return Err(CacheFileProblem::Io(error.kind())),
    };
    if listed.file_type().is_symlink() {
        return Err(CacheFileProblem::FinalLink);
    }
    if listed.is_dir() {
        return Err(CacheFileProblem::Directory);
    }
    if !listed.is_file() {
        return Err(CacheFileProblem::NotRegular);
    }
    size_check(listed.len(), cap, left)?;
    let file = match open(path) {
        Ok(file) => file,
        // Removed between the check and the open.
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) if is_link_refusal(&error) => return Err(CacheFileProblem::FinalLink),
        Err(error) => return Err(CacheFileProblem::Io(error.kind())),
    };
    let meta = check_opened(&file, cap, left)?;
    let max = cap.min(left);
    let bytes = read_capped(file, max).map_err(|problem| match problem {
        // The file grew after the size checks; past the cap is still the cap's error.
        CacheFileProblem::TooLarge if max < cap => CacheFileProblem::OverBudget,
        problem => problem,
    })?;
    Ok(Some((bytes, meta)))
}

/// `len` against the per-file `cap` first, then against the bytes `left` in the budget.
fn size_check(len: u64, cap: u64, left: u64) -> Result<(), CacheFileProblem> {
    if len > cap {
        Err(CacheFileProblem::TooLarge)
    } else if len > left {
        Err(CacheFileProblem::OverBudget)
    } else {
        Ok(())
    }
}

/// `open(2)` with `O_NOFOLLOW` reports a final symbolic link as `ELOOP`.
fn is_link_refusal(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ELOOP)
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

/// The open handle's own metadata (`fstat`), which closes the race with a path swapped after
/// the `lstat` pre-check: the handle must be a regular file within the per-file `cap` and the
/// bytes `left` in the budget ([`size_check`]).
fn check_opened(file: &File, cap: u64, left: u64) -> Result<Metadata, CacheFileProblem> {
    let meta = file
        .metadata()
        .map_err(|error| CacheFileProblem::Io(error.kind()))?;
    if !meta.is_file() {
        return Err(CacheFileProblem::NotRegular);
    }
    size_check(meta.len(), cap, left)?;
    Ok(meta)
}

/// Read at most `max + 1` bytes from `reader`; more than `max` is [`CacheFileProblem::TooLarge`].
/// The bound holds even when the file grows after the size checks.
fn read_capped(reader: impl Read, max: u64) -> Result<Vec<u8>, CacheFileProblem> {
    let mut bytes = Vec::new();
    reader
        .take(max.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| CacheFileProblem::Io(error.kind()))?;
    if bytes.len() as u64 > max {
        return Err(CacheFileProblem::TooLarge);
    }
    Ok(bytes)
}

/// Open for reading without waiting on a FIFO (`O_NONBLOCK`) and without following a final
/// symbolic link (`O_NOFOLLOW`), in case the path changed after the `lstat` check.
fn open_nofollow_nonblocking(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::time::Instant;

    fn modes(vendor: Vendor) -> Vec<(&'static str, bool)> {
        permission_modes_for(vendor)
            .into_iter()
            .map(|mode| (mode.posture.as_str(), mode.is_default))
            .collect()
    }

    /// FerroDeck offers ask, accept-edits, auto (default), plan and bypass to every vendor
    /// today; the catalog drops the postures each vendor's compiler refuses at launch.
    #[test]
    fn permission_modes_are_the_ui_postures_that_compile() {
        let all = vec![
            ("ask", false),
            ("accept-edits", false),
            ("auto", true),
            ("plan", false),
            ("bypass", false),
        ];
        assert_eq!(modes(Vendor::Claude), all);
        assert_eq!(modes(Vendor::Grok), all);
        assert_eq!(
            modes(Vendor::Antigravity),
            [
                ("accept-edits", false),
                ("auto", true),
                ("plan", false),
                ("bypass", false)
            ]
        );
        assert_eq!(
            modes(Vendor::Codex),
            [
                ("accept-edits", false),
                ("auto", true),
                ("plan", false),
                ("bypass", false)
            ]
        );
        assert_eq!(
            modes(Vendor::Muse),
            [
                ("ask", false),
                ("accept-edits", false),
                ("auto", true),
                ("bypass", false)
            ]
        );
    }

    #[test]
    fn efforts_get_the_shared_labels() {
        let labelled: Vec<_> = efforts(&[
            "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "none", "High",
        ])
        .into_iter()
        .map(|e| (e.id, e.label))
        .collect();
        let want = [
            ("minimal", Some("Minimal")),
            ("low", Some("Low")),
            ("medium", Some("Medium")),
            ("high", Some("High")),
            ("xhigh", Some("Extra high")),
            ("max", Some("Maximum")),
            ("ultra", None),
            ("none", None),
            ("High", None),
        ]
        .map(|(id, label)| (id.to_owned(), label.map(str::to_owned)));
        assert_eq!(labelled, want);
    }

    fn mode(posture: Posture, is_default: bool) -> PermissionModeOption {
        PermissionModeOption {
            posture,
            is_default,
        }
    }

    /// A plan that grants the workspace writes and the web exactly.
    const GRANTED: Grants = Grants {
        writes: true,
        web: true,
        open_network: false,
        server_network: false,
    };

    /// A kept preset with at most one note, no acknowledgement and every claimed allow granted.
    fn offered(note: Option<&'static str>) -> PresetFit {
        PresetFit::Offered {
            notes: note.into_iter().collect(),
            unenforced_defaults: UnenforcedDefaults::Refuse,
            grants: GRANTED,
        }
    }

    fn ids_and_defaults(presets: &[PermissionPreset]) -> Vec<(&str, bool)> {
        presets
            .iter()
            .map(|p| (p.id.as_str(), p.is_default))
            .collect()
    }

    /// The tailored presets that `vendor`'s adapter adds ([`presets_for`]).
    fn tailored_of(vendor: Vendor) -> &'static [TailoredPreset] {
        match vendor {
            Vendor::Antigravity => &crate::antigravity::AGY_TAILORED_PRESETS,
            Vendor::Codex => &crate::codex_catalog::CODEX_TAILORED_PRESETS,
            _ => &[],
        }
    }

    /// The presets `vendor`'s adapter offers: the owner's and its tailored ones.
    fn offered_presets(vendor: Vendor) -> Vec<PermissionPreset> {
        presets_for(vendor, tailored_of(vendor))
    }

    #[test]
    fn presets_follow_the_listed_postures_and_move_the_default() {
        let all = [
            mode(Posture::Ask, false),
            mode(Posture::Auto, true),
            mode(Posture::Plan, false),
            mode(Posture::Bypass, false),
        ];
        let no_note = |_: Posture, _: SandboxChoice, _: Option<RulePreset>| offered(None);
        let presets = presets_from(&all, AutoApproval::Native, no_note);
        assert_eq!(
            ids_and_defaults(&presets),
            [
                ("read-only", false),
                ("ask", false),
                ("workspace", true),
                ("full-access", false)
            ]
        );
        // The owner's rule sets (#668): the everyday presets keep the vendor's sandbox and carry
        // a rule set, except `ask`, which keeps the vendor's default rules so that everything
        // asks; full access turns the sandbox off, keeps the vendor's default rules and asks for
        // confirmation.
        assert_eq!(
            presets
                .iter()
                .map(|p| (p.posture, p.sandbox, p.rules, p.requires_confirmation))
                .collect::<Vec<_>>(),
            [
                (
                    Posture::Plan,
                    SandboxChoice::VendorDefault,
                    Some(RulePreset::ReadOnly),
                    false
                ),
                (Posture::Ask, SandboxChoice::VendorDefault, None, false),
                (
                    Posture::Auto,
                    SandboxChoice::VendorDefault,
                    Some(RulePreset::WorkspaceWeb),
                    false
                ),
                (Posture::Bypass, SandboxChoice::Off, None, true),
            ]
        );
        // No `auto` posture: the first preset with the default posture becomes the default.
        let ask_default = [mode(Posture::Ask, true), mode(Posture::Bypass, false)];
        assert_eq!(
            ids_and_defaults(&presets_from(&ask_default, AutoApproval::Native, no_note)),
            [("ask", true), ("full-access", false)]
        );
        // No preset has the default posture: no default.
        let no_default = [mode(Posture::Plan, false), mode(Posture::AcceptEdits, true)];
        assert_eq!(
            ids_and_defaults(&presets_from(&no_default, AutoApproval::Native, no_note)),
            [("read-only", false)]
        );
        // A preset that asks for confirmation is never made the default, even when its posture
        // is the default posture.
        let bypass_default = [mode(Posture::Plan, false), mode(Posture::Bypass, true)];
        assert_eq!(
            ids_and_defaults(&presets_from(
                &bypass_default,
                AutoApproval::Native,
                no_note
            )),
            [("read-only", false), ("full-access", false)]
        );
        assert!(presets_from(&[], AutoApproval::Native, no_note).is_empty());
    }

    #[test]
    fn presets_leave_out_a_refused_preset() {
        let all = [
            mode(Posture::Ask, false),
            mode(Posture::Auto, true),
            mode(Posture::Plan, false),
            mode(Posture::Bypass, false),
        ];
        // The posture is listed, but the vendor refuses the sandbox choice of the preset.
        let refuse_off = |_: Posture, sandbox: SandboxChoice, _: Option<RulePreset>| match sandbox {
            SandboxChoice::Off => PresetFit::Refused,
            SandboxChoice::VendorDefault => offered(None),
        };
        assert_eq!(
            ids_and_defaults(&presets_from(&all, AutoApproval::Native, refuse_off)),
            [("read-only", false), ("ask", false), ("workspace", true)]
        );
        // The vendor refuses a rule set: every preset that carries it is left out.
        let refuse_rules = |refused: RulePreset| {
            move |_: Posture, _: SandboxChoice, rules: Option<RulePreset>| {
                if rules == Some(refused) {
                    PresetFit::Refused
                } else {
                    offered(None)
                }
            }
        };
        assert_eq!(
            ids_and_defaults(&presets_from(
                &all,
                AutoApproval::Native,
                refuse_rules(RulePreset::ReadOnly)
            )),
            [("ask", false), ("workspace", true), ("full-access", false)]
        );
        assert_eq!(
            ids_and_defaults(&presets_from(
                &all,
                AutoApproval::Native,
                refuse_rules(RulePreset::WorkspaceWeb)
            )),
            [("read-only", false), ("ask", false), ("full-access", false)]
        );
        // A refused default preset moves the default to the first kept preset with the default
        // posture of the modes.
        let ask_default = [
            mode(Posture::Ask, true),
            mode(Posture::Auto, false),
            mode(Posture::Bypass, false),
        ];
        let refuse_auto = |posture: Posture, _: SandboxChoice, _: Option<RulePreset>| {
            if posture == Posture::Auto {
                PresetFit::Refused
            } else {
                offered(None)
            }
        };
        assert_eq!(
            ids_and_defaults(&presets_from(
                &ask_default,
                AutoApproval::Native,
                refuse_auto
            )),
            [("ask", true), ("full-access", false)]
        );
    }

    #[test]
    fn preset_descriptions_note_what_the_vendor_cannot_give() {
        let modes = [mode(Posture::Auto, true), mode(Posture::Bypass, false)];
        let descriptions: Vec<_> = presets_from(&modes, AutoApproval::Native, |_, sandbox, _| {
            offered(Some(match sandbox {
                SandboxChoice::VendorDefault => "Note A.",
                SandboxChoice::Off => "Note B.",
            }))
        })
        .into_iter()
        .map(|p| p.description.unwrap())
        .collect();
        assert_eq!(
            descriptions,
            [
                "Edits the project and uses the web without asking. Note A.",
                "No limits. Can change any file and run any command. Note B."
            ]
        );
    }

    /// The `auto` preset says who approves each action, from the auto-approval value.
    #[test]
    fn the_auto_preset_description_follows_the_auto_approval() {
        let modes = [mode(Posture::Auto, true)];
        let describe = |auto_approval, writes, web| {
            let fit = |_: Posture, _: SandboxChoice, _: Option<RulePreset>| PresetFit::Offered {
                notes: vec![ungranted_allow_note(Capability::FsWriteWorkspace)],
                unenforced_defaults: UnenforcedDefaults::Refuse,
                grants: Grants {
                    writes,
                    web,
                    open_network: false,
                    server_network: false,
                },
            };
            presets_from(&modes, auto_approval, fit)[0]
                .description
                .clone()
                .unwrap()
        };
        let write_note = ungranted_allow_note(Capability::FsWriteWorkspace);
        assert_eq!(
            describe(AutoApproval::Native, true, true),
            format!("Edits the project and uses the web without asking. {write_note}")
        );
        assert_eq!(
            describe(AutoApproval::VendorReviewer, true, true),
            format!(
                "Edits the project and uses the web; an automatic reviewer \
                 approves each action. {write_note}"
            )
        );
        assert_eq!(
            describe(AutoApproval::AskHuman, true, true),
            format!(
                "Edits the project and uses the web; asks you when the vendor \
                 wants approval. {write_note}"
            )
        );
        // A plan that does not grant the web: the description does not claim it.
        assert_eq!(
            describe(AutoApproval::Native, true, false),
            format!("Edits the project without asking. {write_note}")
        );
        assert_eq!(
            describe(AutoApproval::VendorReviewer, true, false),
            format!(
                "Edits the project; an automatic reviewer approves each action. \
                 {write_note}"
            )
        );
        assert_eq!(
            describe(AutoApproval::AskHuman, true, false),
            format!("Edits the project; asks you when the vendor wants approval. {write_note}")
        );
        // A plan that does not grant workspace writes: no claim of changes, the vendor's
        // settings decide, and the workspace-write note, which would repeat that, is left out.
        assert_eq!(
            describe(AutoApproval::Native, false, true),
            "Works in the project and uses the web. The vendor's own settings decide which \
             changes it can make without asking."
        );
        assert_eq!(
            describe(AutoApproval::VendorReviewer, false, true),
            "Works in the project and uses the web; an automatic reviewer approves each \
             action. The vendor's own settings decide which changes it can make."
        );
        assert_eq!(
            describe(AutoApproval::AskHuman, false, false),
            "Works in the project; asks you when the vendor wants approval. The vendor's own \
             settings decide which changes it can make."
        );
        // A web allow that opens the sandbox network: commands can reach any host. Without the
        // web grant the sentence is never added.
        let describe_network = |auto_approval, writes, web, server_network| {
            let fit = |_: Posture, _: SandboxChoice, _: Option<RulePreset>| PresetFit::Offered {
                notes: Vec::new(),
                unenforced_defaults: UnenforcedDefaults::Refuse,
                grants: Grants {
                    writes,
                    web,
                    open_network: true,
                    server_network,
                },
            };
            presets_from(&modes, auto_approval, fit)[0]
                .description
                .clone()
                .unwrap()
        };
        let describe_open =
            |auto_approval, writes, web| describe_network(auto_approval, writes, web, false);
        assert_eq!(
            describe_open(AutoApproval::Native, true, true),
            "Edits the project and uses the web without asking. Commands can reach \
             any host on the network."
        );
        assert_eq!(
            describe_open(AutoApproval::VendorReviewer, false, true),
            "Works in the project and uses the web; an automatic reviewer approves each \
             action. Commands can reach any host on the network. The vendor's own settings \
             decide which changes it can make."
        );
        // Fail-safe: an open network is disclosed even without the web claim.
        assert_eq!(
            describe_open(AutoApproval::AskHuman, true, false),
            "Edits the project; asks you when the vendor wants approval. Commands can \
             reach any host on the network."
        );
        // Codex's `network_access=true` reaches the shared app-server on a hosted seat, unproven
        // to apply there (#697): the open network is still disclosed, marked unproven when hosted.
        assert_eq!(
            describe_network(AutoApproval::VendorReviewer, true, true, true),
            "Edits the project and uses the web; an automatic reviewer approves each action. \
             Commands can reach any host (unproven if hosted)."
        );
        // Both network sentences state the open network; the hosted one never reads as closed.
        for sentence in [OPEN_NETWORK_SENTENCE, SERVER_NETWORK_SENTENCE] {
            assert!(
                sentence.starts_with(" Commands can reach any host"),
                "{sentence}"
            );
        }
        // Each vendor's `auto` preset, when offered, starts with its default auto-approval's
        // text for what its plan grants (notes follow it).
        for vendor in Vendor::ALL {
            if let Some(preset) = default_presets(vendor)
                .into_iter()
                .find(|p| p.posture == Posture::Auto)
            {
                let (plan, _) = compile_preset(
                    vendor,
                    preset.posture,
                    preset.sandbox,
                    preset.rules,
                    preset.auto_approval,
                )
                .unwrap();
                let description = preset.description.unwrap();
                assert!(
                    description.starts_with(&auto_description(
                        vendor.default_auto_approval(),
                        grants_of(&plan)
                    )),
                    "{vendor:?}: {description}"
                );
            }
        }
    }

    /// "Work in the project" allows workspace writes and the web: every vendor that offers it
    /// either compiles each allow exactly and claims it, or does not grant it and makes no such
    /// claim. A web allow not granted has a note; a workspace-write allow not granted is said by
    /// the base text, with no repeated note. Derived from each vendor's plan, not a vendor list.
    #[test]
    fn the_workspace_preset_claims_only_what_the_plan_grants() {
        let web_claim = "uses the web";
        let web_note = ungranted_allow_note(Capability::NetworkWeb);
        let write_claim = "Edits the project";
        let write_note = ungranted_allow_note(Capability::FsWriteWorkspace);
        // Either network sentence: the open one, or Codex's server-side one on a hosted seat.
        let network_claims = [
            OPEN_NETWORK_SENTENCE.trim_start(),
            SERVER_NETWORK_SENTENCE.trim_start(),
        ];
        let network_claim = |description: &str| {
            network_claims
                .iter()
                .any(|claim| description.contains(claim))
        };
        let (mut web, mut writes, mut network) = ((0, 0), (0, 0), (0, 0));
        for vendor in Vendor::ALL {
            let Some(preset) = default_presets(vendor)
                .into_iter()
                .find(|p| p.id == "workspace")
            else {
                continue;
            };
            assert_eq!(preset.rules, Some(RulePreset::WorkspaceWeb), "{vendor:?}");
            let (plan, _) = compile_preset(
                vendor,
                preset.posture,
                preset.sandbox,
                preset.rules,
                preset.auto_approval,
            )
            .unwrap();
            let description = preset.description.unwrap();
            let ungranted = ungranted_allows(&plan);
            // A web grant that opens the sandbox network says that commands can reach any
            // host; one scoped to web tools (or no web grant) does not.
            if grants_exactly(&plan, Capability::NetworkWeb) {
                if opens_sandbox_network(&plan) {
                    network.0 += 1;
                    assert!(network_claim(&description), "{vendor:?}: {description}");
                } else {
                    network.1 += 1;
                    assert!(!network_claim(&description), "{vendor:?}: {description}");
                }
            } else {
                assert!(!network_claim(&description), "{vendor:?}: {description}");
            }
            if grants_exactly(&plan, Capability::NetworkWeb) {
                web.0 += 1;
                assert!(description.contains(web_claim), "{vendor:?}: {description}");
                assert!(!description.contains(web_note), "{vendor:?}: {description}");
                assert!(!ungranted.contains(&Capability::NetworkWeb), "{vendor:?}");
            } else {
                web.1 += 1;
                assert!(
                    !description.contains(web_claim),
                    "{vendor:?}: {description}"
                );
                assert!(description.contains(web_note), "{vendor:?}: {description}");
            }
            assert!(
                !description.contains(write_note),
                "{vendor:?}: {description}"
            );
            if grants_exactly(&plan, Capability::FsWriteWorkspace) {
                writes.0 += 1;
                assert!(
                    description.starts_with(write_claim),
                    "{vendor:?}: {description}"
                );
                assert!(
                    !ungranted.contains(&Capability::FsWriteWorkspace),
                    "{vendor:?}"
                );
            } else {
                writes.1 += 1;
                assert!(
                    !description.contains(write_claim),
                    "{vendor:?}: {description}"
                );
                assert!(
                    description.starts_with("Works in the project"),
                    "{vendor:?}: {description}"
                );
                assert!(
                    description.contains("The vendor's own settings decide which changes"),
                    "{vendor:?}: {description}"
                );
            }
        }
        // Both cases occur today. The web: Claude, Grok, Codex and Muse grant it; Antigravity
        // has no web grammar. Workspace writes: all but Muse, which has no verified workspace
        // profile, grant them. Of the web grants, Codex and Muse open the sandbox network and
        // Claude and Grok scope it to their web tools.
        assert_eq!(web, (4, 1));
        assert_eq!(writes, (4, 1));
        assert_eq!(network, (2, 2));
    }

    /// "Really ask" (owner decision, 2026-11-29): the `ask` preset carries no rule set, and its
    /// plan on every vendor that offers it grants no workspace-write allow (nor any other
    /// allow), so edits, commands and the web all ask first. When the plan does not pin the ask
    /// posture exactly, the description says the vendor's settings may let actions through.
    #[test]
    fn the_ask_preset_grants_no_workspace_write_allow() {
        let mut offered = Vec::new();
        for vendor in Vendor::ALL {
            let Some(preset) = default_presets(vendor).into_iter().find(|p| p.id == "ask") else {
                continue;
            };
            offered.push(vendor);
            assert_eq!(preset.rules, None, "{vendor:?}");
            assert_eq!(preset.posture, Posture::Ask, "{vendor:?}");
            assert_eq!(preset.sandbox, SandboxChoice::VendorDefault, "{vendor:?}");
            assert_eq!(
                preset.unenforced_defaults,
                UnenforcedDefaults::Refuse,
                "{vendor:?}"
            );
            let (plan, _) = compile_preset(
                vendor,
                preset.posture,
                preset.sandbox,
                preset.rules,
                preset.auto_approval,
            )
            .unwrap();
            assert!(
                !plan
                    .receipts
                    .iter()
                    .any(|line| line.effect == Some(Effect::Allow)),
                "{vendor:?}: {:?}",
                plan.receipts
            );
            assert!(
                !grants_exactly(&plan, Capability::FsWriteWorkspace),
                "{vendor:?}"
            );
            let description = preset.description.unwrap();
            assert!(
                description.starts_with("Asks before each change or command."),
                "{vendor:?}: {description}"
            );
            assert_eq!(
                description.contains(ASK_NOT_EXACT_NOTE),
                !axis_exact(&plan, ReceiptSubject::Posture),
                "{vendor:?}: {description}"
            );
        }
        assert_eq!(offered, [Vendor::Claude, Vendor::Muse, Vendor::Grok]);
    }

    /// Every vendor's presets validate in a catalog with its permission modes (each preset's
    /// posture is listed, ids are unique, at most one is the default, and a bypass or
    /// sandbox-off preset asks for confirmation and is not the default), and each preset's
    /// posture, sandbox and rule set compile with the full permission compiler: the rule set's
    /// rules under the preset's posture and sandbox, with the vendor's default auto-approval and
    /// the preset's unenforced-defaults choice.
    #[test]
    fn offered_presets_validate_for_every_vendor() {
        use fl_core::vendor_adapter::VendorCatalog;
        for vendor in Vendor::ALL {
            let catalog = VendorCatalog {
                models: Vec::new(),
                models_source: Provenance::built_in(),
                permission_modes: permission_modes_for(vendor),
                permission_presets: offered_presets(vendor),
                permission_source: Provenance::built_in(),
            };
            catalog
                .validate()
                .unwrap_or_else(|e| panic!("{vendor:?}: {e}"));
            // Both launch forms: the catalog's (hosted for Codex) and a local process.
            for facts in [catalog_facts(vendor), VendorFacts::new(Transport::Pty)] {
                for preset in &catalog.permission_presets {
                    let auto_approval = preset
                        .auto_approval
                        .unwrap_or_else(|| vendor.default_auto_approval());
                    let compiled = match preset.rules {
                        Some(rules) => {
                            let mut policy = rules.policy().with_auto_approval(auto_approval);
                            policy.posture = preset.posture;
                            policy.sandbox = preset.sandbox;
                            policy.unenforced_defaults = preset.unenforced_defaults;
                            compile(vendor, &facts, &policy)
                        }
                        None => compile_axes(
                            vendor,
                            &facts,
                            preset.posture,
                            preset.sandbox,
                            auto_approval,
                        ),
                    };
                    assert!(compiled.is_ok(), "{vendor:?} {}: {compiled:?}", preset.id);
                }
            }
        }
    }

    /// Every preset the catalog offers launches with per-session arguments only
    /// (`compile_launch` of `LaunchPermission::from_preset`): the launch compiles the same
    /// rules and receipts the catalog compiled ([`compile_preset`]), and no native file is left
    /// for anyone to write.
    #[test]
    fn offered_presets_launch_with_per_session_arguments() {
        use fl_core::permissions::{LaunchPermission, compile_launch};
        for vendor in Vendor::ALL {
            let facts = catalog_facts(vendor);
            for preset in offered_presets(vendor) {
                let (catalog, _) = compile_preset(
                    vendor,
                    preset.posture,
                    preset.sandbox,
                    preset.rules,
                    preset.auto_approval,
                )
                .unwrap_or_else(|e| panic!("{vendor:?} {}: {e}", preset.id));
                let permission =
                    LaunchPermission::from_preset(&preset, Some(vendor.default_auto_approval()));
                let launch = compile_launch(vendor, &facts, &permission)
                    .unwrap_or_else(|e| panic!("{vendor:?} {}: {e}", preset.id));
                assert!(
                    launch.plan.config_files.is_empty(),
                    "{vendor:?} {}",
                    preset.id
                );
                assert_eq!(
                    launch.plan.receipts, catalog.receipts,
                    "{vendor:?} {}",
                    preset.id
                );
                assert_eq!(launch.plan.unenforced, catalog.unenforced);
                // The axes arguments come first and are kept; only converted files are added.
                assert!(
                    launch.args().starts_with(&catalog.launch_args),
                    "{vendor:?} {}: {:?}",
                    preset.id,
                    launch.args()
                );
                assert_eq!(
                    launch.args().len() > catalog.launch_args.len(),
                    !catalog.config_files.is_empty(),
                    "{vendor:?} {}",
                    preset.id
                );
            }
        }
    }

    /// A preset whose rule set the compiler refuses is left out, not offered without its rules:
    /// every owner preset that `default_presets` drops fails [`compile_preset`] or falls to the
    /// advanced-only rule, and every one it keeps carries the spec's rule set and the
    /// unenforced-defaults choice that [`compile_preset`] needed.
    #[test]
    fn default_presets_hide_a_preset_that_does_not_compile() {
        for vendor in Vendor::ALL {
            let offered = default_presets(vendor);
            let modes = permission_modes_for(vendor);
            let compiling: Vec<_> = PRESETS
                .iter()
                .filter(|spec| modes.iter().any(|m| m.posture == spec.posture))
                .filter(|spec| {
                    compile_preset(vendor, spec.posture, spec.sandbox, spec.rules, None).is_ok()
                })
                .collect();
            let advanced_only = compiling.iter().all(|spec| spec.requires_confirmation);
            for spec in &PRESETS {
                let kept = offered.iter().find(|p| p.id == spec.id);
                let compiles = compiling.iter().any(|c| c.id == spec.id);
                assert_eq!(
                    kept.is_some(),
                    compiles && !advanced_only,
                    "{vendor:?} {}",
                    spec.id
                );
                if let Some(kept) = kept {
                    assert_eq!(kept.rules, spec.rules, "{vendor:?} {}", spec.id);
                    assert_eq!(kept.sandbox, spec.sandbox, "{vendor:?} {}", spec.id);
                    let (_, needed) =
                        compile_preset(vendor, spec.posture, spec.sandbox, spec.rules, None)
                            .unwrap();
                    assert_eq!(kept.unenforced_defaults, needed, "{vendor:?} {}", spec.id);
                }
            }
        }
    }

    /// Refuse first, acknowledge only when refused: a preset that compiles under
    /// `UnenforcedDefaults::Refuse` never carries an acknowledgement, and an acknowledged
    /// preset's only unenforced denies are canonical defaults, named in its description.
    #[test]
    fn compile_preset_acknowledges_only_when_refuse_is_refused() {
        for vendor in Vendor::ALL {
            let facts = catalog_facts(vendor);
            for spec in &PRESETS {
                let Ok((plan, choice)) =
                    compile_preset(vendor, spec.posture, spec.sandbox, spec.rules, None)
                else {
                    continue;
                };
                let compiles_under_refuse = match spec.rules {
                    Some(rules) => {
                        let mut policy = rules
                            .policy()
                            .with_auto_approval(vendor.default_auto_approval());
                        policy.posture = spec.posture;
                        policy.sandbox = spec.sandbox;
                        compile(vendor, &facts, &policy).is_ok()
                    }
                    None => true,
                };
                assert_eq!(
                    choice == UnenforcedDefaults::Acknowledge,
                    !compiles_under_refuse,
                    "{vendor:?} {}",
                    spec.id
                );
                if choice == UnenforcedDefaults::Acknowledge {
                    let policy = spec.rules.unwrap().policy();
                    let denies: Vec<_> = acknowledged_denies(&plan).collect();
                    assert!(!denies.is_empty(), "{vendor:?} {}", spec.id);
                    for capability in denies {
                        assert!(policy.rules_for(capability).next().is_none());
                    }
                }
            }
        }
        // The cases the owner named: Claude needs no acknowledgement for `workspace`; Codex,
        // Muse and Antigravity accept the protected-path gap (`workspace` allows the web, so
        // Antigravity's missing web deny does not matter there); Antigravity's missing native
        // denies (the web deny of the `Workspace` rule set, the write deny of `ReadOnly`) and
        // Muse's `plan` posture stay refused even with the acknowledgement.
        let compiled = |vendor, posture, rules| {
            compile_preset(
                vendor,
                posture,
                SandboxChoice::VendorDefault,
                Some(rules),
                None,
            )
            .map(|(plan, choice)| (acknowledged_denies(&plan).collect::<Vec<_>>(), choice))
        };
        let workspace = |vendor| compiled(vendor, Posture::Auto, RulePreset::WorkspaceWeb);
        assert_eq!(
            workspace(Vendor::Claude).unwrap(),
            (vec![], UnenforcedDefaults::Refuse)
        );
        for vendor in [Vendor::Codex, Vendor::Muse, Vendor::Antigravity] {
            assert_eq!(
                workspace(vendor).unwrap(),
                (
                    vec![Capability::FsWriteProtected],
                    UnenforcedDefaults::Acknowledge
                ),
                "{vendor:?}"
            );
        }
        assert!(compiled(Vendor::Antigravity, Posture::Auto, RulePreset::Workspace).is_err());
        assert!(compiled(Vendor::Antigravity, Posture::Plan, RulePreset::ReadOnly).is_err());
        assert!(
            compile_preset(
                Vendor::Muse,
                Posture::Plan,
                SandboxChoice::VendorDefault,
                Some(RulePreset::ReadOnly),
                None,
            )
            .is_err()
        );
        assert_eq!(
            unenforced_note(Capability::FsWriteProtected),
            "Cannot block writes to protected paths like .git."
        );
    }

    /// The guard behind "accept the gap": an unenforced deny on a capability the rule set names
    /// hides the preset; unenforced canonical defaults alone (and ask items) are accepted. No
    /// real vendor emits a named unenforced deny today, so the plan is edited here.
    #[test]
    fn only_canonical_default_denies_are_acknowledged() {
        let (plan, choice) = compile_preset(
            Vendor::Codex,
            Posture::Auto,
            SandboxChoice::VendorDefault,
            Some(RulePreset::Workspace),
            None,
        )
        .unwrap();
        assert_eq!(choice, UnenforcedDefaults::Acknowledge);
        let policy = RulePreset::Workspace.policy();
        // `fs_write_protected` is not named by the `workspace` rules: a canonical default.
        assert!(
            policy
                .rules_for(Capability::FsWriteProtected)
                .next()
                .is_none()
        );
        assert!(acknowledges_only_canonical_defaults(&plan, &policy));
        let with = |capability, kind| {
            let mut plan = plan.clone();
            plan.unenforced.push(fl_core::permissions::UnenforcedItem {
                capability,
                vendor: Vendor::Codex,
                kind,
            });
            plan
        };
        // `network_web` is named (denied) by the `workspace` rules: never acknowledged.
        assert!(policy.rules_for(Capability::NetworkWeb).next().is_some());
        assert!(!acknowledges_only_canonical_defaults(
            &with(Capability::NetworkWeb, Effect::Deny),
            &policy
        ));
        // An ungated ask on a named capability is not an acknowledged deny.
        assert!(acknowledges_only_canonical_defaults(
            &with(Capability::NetworkWeb, Effect::Ask),
            &policy
        ));
        // No unenforced deny at all: accepted.
        let mut clean = plan.clone();
        clean.unenforced.clear();
        assert!(acknowledges_only_canonical_defaults(&clean, &policy));
    }

    /// A Codex plan acknowledged for the `workspace` rule set, with an extra unenforced deny on
    /// `network_web`, which the `workspace` rules name. No real vendor emits such a plan today.
    fn plan_with_a_named_unenforced_deny() -> (CompiledPlan, PermissionPolicy, CompiledPlan) {
        let (plan, choice) = compile_preset(
            Vendor::Codex,
            Posture::Auto,
            SandboxChoice::VendorDefault,
            Some(RulePreset::Workspace),
            None,
        )
        .unwrap();
        assert_eq!(choice, UnenforcedDefaults::Acknowledge);
        let mut named = plan.clone();
        named.unenforced.push(fl_core::permissions::UnenforcedItem {
            capability: Capability::NetworkWeb,
            vendor: Vendor::Codex,
            kind: Effect::Deny,
        });
        (plan, RulePreset::Workspace.policy(), named)
    }

    /// The whole decision of `compile_preset`: a plan under `refuse` is kept with no
    /// acknowledgement and the acknowledge compile does not run; an acknowledged plan with only
    /// canonical-default denies is kept; one with a named deny, or a refused acknowledge compile,
    /// leaves the first refusal standing.
    #[test]
    fn settle_preset_compile_keeps_the_refusal_for_a_named_deny() {
        let (canonical, policy, named) = plan_with_a_named_unenforced_deny();
        let refusal = CompileRefusal::InvalidFacts("first refusal".into());
        assert_eq!(
            settle_preset_compile(Ok(canonical.clone()), &policy, |_| panic!("not called")),
            Ok((canonical.clone(), UnenforcedDefaults::Refuse))
        );
        assert_eq!(
            settle_preset_compile(Err(refusal.clone()), &policy, |_| Ok(canonical.clone())),
            Ok((canonical.clone(), UnenforcedDefaults::Acknowledge))
        );
        assert_eq!(
            settle_preset_compile(Err(refusal.clone()), &policy, |_| Ok(named.clone())),
            Err(refusal.clone())
        );
        assert_eq!(
            settle_preset_compile(Err(refusal.clone()), &policy, |_| Err(
                CompileRefusal::InvalidFacts("second refusal".into())
            )),
            Err(refusal.clone())
        );
        // Through the preset builder: the preset whose acknowledged plan has a named deny is
        // hidden; the one with only canonical-default denies is offered with the acknowledgement.
        let modes = [mode(Posture::Auto, true), mode(Posture::Ask, false)];
        let presets = presets_from(&modes, AutoApproval::Native, |posture, sandbox, _| {
            let plan = if posture == Posture::Auto {
                named.clone()
            } else {
                canonical.clone()
            };
            fit_from(
                settle_preset_compile(Err(refusal.clone()), &policy, |_| Ok(plan)),
                posture,
                sandbox,
            )
        });
        assert_eq!(ids_and_defaults(&presets), [("ask", false)]);
        assert_eq!(
            presets[0].unenforced_defaults,
            UnenforcedDefaults::Acknowledge
        );
    }

    /// Every ask the vendor does not gate adds a fixed note, with or without the
    /// acknowledgement, after the acknowledged-deny notes. The catalog compiles Codex as a
    /// hosted launch, so its external-write default is ungated and gets the hosted sentence
    /// ([`HOSTED_CODEX_ROOTS_SENTENCE`], #697), not the generic one.
    #[test]
    fn ungated_asks_add_a_note_whatever_the_acknowledgement() {
        let (canonical, _, _) = plan_with_a_named_unenforced_deny();
        let notes = |choice| match fit_from(
            Ok((canonical.clone(), choice)),
            Posture::Auto,
            SandboxChoice::VendorDefault,
        ) {
            PresetFit::Offered { notes, .. } => notes,
            PresetFit::Refused => panic!("refused"),
        };
        assert_eq!(
            notes(UnenforcedDefaults::Acknowledge),
            [
                "Cannot block writes to protected paths like .git.",
                HOSTED_CODEX_ROOTS_SENTENCE,
                "Does not ask before MCP tool calls."
            ]
        );
        assert_eq!(
            notes(UnenforcedDefaults::Refuse),
            [
                HOSTED_CODEX_ROOTS_SENTENCE,
                "Does not ask before MCP tool calls."
            ]
        );
        // A local Codex plan enforces the external-write default: no sentence for it.
        let mut local = canonical.clone();
        local
            .unenforced
            .retain(|item| item.capability != Capability::FsWriteExternal);
        for line in &mut local.receipts {
            if line.note == CODEX_HOSTED_WRITABLE_ROOTS_NOTE {
                line.class = ReceiptClass::Exact;
            }
        }
        assert_eq!(
            ungated_ask_notes(&local).collect::<Vec<_>>(),
            ["Does not ask before MCP tool calls."]
        );
        // The hosted sentence needs the hosted receipt line: an ungated external-write ask
        // without it keeps the generic sentence.
        let mut generic = canonical.clone();
        generic
            .receipts
            .retain(|line| line.note != CODEX_HOSTED_WRITABLE_ROOTS_NOTE);
        assert_eq!(
            ungated_ask_notes(&generic).collect::<Vec<_>>(),
            [
                ungated_ask_note(Capability::FsWriteExternal),
                "Does not ask before MCP tool calls."
            ]
        );
        assert_eq!(
            fit_from(
                Err(CompileRefusal::InvalidFacts(String::new())),
                Posture::Bypass,
                SandboxChoice::Off
            ),
            PresetFit::Refused
        );
    }

    /// Every rule allow the plan does not grant adds its note: a stricter downgrade (the vendor
    /// withdrew or dropped it) and an unsupported line (the vendor has no native form) alike. An
    /// allow with such a line is not granted exactly. No current vendor emits an unsupported
    /// rule-allow line for these rule sets, so the plan is edited here.
    #[test]
    fn an_unsupported_or_downgraded_allow_adds_the_not_granted_note() {
        let (plan, _) = compile_preset(
            Vendor::Claude,
            Posture::Auto,
            SandboxChoice::VendorDefault,
            Some(RulePreset::WorkspaceWeb),
            None,
        )
        .unwrap();
        assert!(grants_exactly(&plan, Capability::NetworkWeb));
        assert!(ungranted_allows(&plan).is_empty());
        let with = |capability, class| {
            let mut plan = plan.clone();
            plan.receipts.push(fl_core::permissions::ReceiptLine {
                subject: ReceiptSubject::Capability(capability),
                origin: Origin::Rule,
                effect: Some(Effect::Allow),
                requested: String::new(),
                native: Vec::new(),
                class,
                evidence: fl_core::permissions::EvidenceClass::Documented,
                note: String::new(),
            });
            plan
        };
        let notes = |plan: CompiledPlan| match fit_from(
            Ok((plan, UnenforcedDefaults::Refuse)),
            Posture::Auto,
            SandboxChoice::VendorDefault,
        ) {
            PresetFit::Offered { notes, grants, .. } => (notes, grants),
            PresetFit::Refused => panic!("refused"),
        };
        for class in [ReceiptClass::Unsupported, ReceiptClass::StricterDowngrade] {
            let edited = with(Capability::NetworkWeb, class);
            assert_eq!(
                ungranted_allows(&edited),
                [Capability::NetworkWeb],
                "{class:?}"
            );
            assert_eq!(
                notes(edited),
                (
                    vec![ungranted_allow_note(Capability::NetworkWeb)],
                    Grants {
                        writes: true,
                        web: false,
                        open_network: false,
                        server_network: false,
                    }
                ),
                "{class:?}"
            );
        }
        // A tool-scoped allow is granted (within its tools), so it adds no note.
        assert!(
            ungranted_allows(&with(
                Capability::NetworkWeb,
                ReceiptClass::ToolScopedEmulation
            ))
            .is_empty()
        );
    }

    /// A web allow that is only partly granted (one receipt line downgraded) but whose exact
    /// sandbox-network line opens the network: the description makes no web claim, has the
    /// not-granted note, and still says that commands can reach any host. No vendor emits such
    /// a plan today, so Codex's plan is edited here.
    #[test]
    fn a_partly_granted_web_allow_with_an_open_network_still_discloses_it() {
        let (mut plan, choice) = compile_preset(
            Vendor::Codex,
            Posture::Auto,
            SandboxChoice::VendorDefault,
            Some(RulePreset::WorkspaceWeb),
            None,
        )
        .unwrap();
        assert!(grants_exactly(&plan, Capability::NetworkWeb));
        assert!(opens_sandbox_network(&plan));
        // Downgrade the web allow's search-tool line; its sandbox network line stays exact.
        let search = plan
            .receipts
            .iter_mut()
            .find(|line| {
                line.subject == ReceiptSubject::Capability(Capability::NetworkWeb)
                    && line.effect == Some(Effect::Allow)
                    && line
                        .native
                        .iter()
                        .all(|form| !SANDBOX_NETWORK_FORMS.contains(&form.as_str()))
                    && !line.native.is_empty()
            })
            .unwrap();
        search.class = ReceiptClass::StricterDowngrade;
        assert!(!grants_exactly(&plan, Capability::NetworkWeb));
        assert!(opens_sandbox_network(&plan));
        let modes = [mode(Posture::Auto, true)];
        let fit = |posture, sandbox, _: Option<RulePreset>| {
            fit_from(Ok((plan.clone(), choice)), posture, sandbox)
        };
        let description = presets_from(&modes, AutoApproval::VendorReviewer, fit)[0]
            .description
            .clone()
            .unwrap();
        assert!(!description.contains("uses the web"), "{description}");
        assert!(
            description.contains(SERVER_NETWORK_SENTENCE.trim_start()),
            "{description}"
        );
        assert!(
            description.contains(ungranted_allow_note(Capability::NetworkWeb)),
            "{description}"
        );
    }

    /// No dead preset text: a preset has a fixed description exactly when its text does not
    /// come from the compiled plan (the `auto` preset), and every fixed text reaches the preset.
    #[test]
    fn a_fixed_description_is_used_and_only_the_auto_preset_has_none() {
        let all = [
            mode(Posture::Ask, false),
            mode(Posture::Auto, true),
            mode(Posture::Plan, false),
            mode(Posture::Bypass, false),
        ];
        let no_note = |_: Posture, _: SandboxChoice, _: Option<RulePreset>| offered(None);
        let presets = presets_from(&all, AutoApproval::Native, no_note);
        for spec in &PRESETS {
            assert_eq!(
                spec.description.is_none(),
                spec.posture == Posture::Auto,
                "{}",
                spec.id
            );
            let preset = presets.iter().find(|p| p.id == spec.id).unwrap();
            let want = spec
                .description
                .map(str::to_owned)
                .unwrap_or_else(|| auto_description(AutoApproval::Native, GRANTED));
            assert_eq!(
                preset.description.as_deref(),
                Some(want.as_str()),
                "{}",
                spec.id
            );
        }
    }

    /// A tailored preset is listed by its posture between the owner's presets (after an owner
    /// preset with the same posture), is never the default and has no rule set: Antigravity
    /// lists Plan first, Accept edits, Work in the project (default), Full access; Codex lists
    /// Read only, Use Codex approval settings, Work in the project (default), the two native
    /// reviewer choices, and Full access.
    #[test]
    fn tailored_presets_are_listed_by_posture_and_never_the_default() {
        assert_eq!(
            ids_and_defaults(&offered_presets(Vendor::Antigravity)),
            [
                ("antigravity-plan-first", false),
                ("antigravity-accept-edits", false),
                ("workspace", true),
                ("full-access", false)
            ]
        );
        assert_eq!(
            ids_and_defaults(&offered_presets(Vendor::Codex)),
            [
                ("read-only", false),
                ("codex-accept-edits", false),
                ("workspace", true),
                ("codex-ask-for-approval", false),
                ("codex-approve-for-me", false),
                ("full-access", false)
            ]
        );
        // Every other vendor adds none: its list is the owner's presets, unchanged.
        for vendor in Vendor::ALL {
            if tailored_of(vendor).is_empty() {
                assert_eq!(
                    offered_presets(vendor),
                    default_presets(vendor),
                    "{vendor:?}"
                );
            }
        }
        for vendor in [Vendor::Antigravity, Vendor::Codex] {
            for spec in tailored_of(vendor) {
                assert!(!SHARED_PRESET_IDS.contains(&spec.id), "{}", spec.id);
                let preset = offered_presets(vendor)
                    .into_iter()
                    .find(|p| p.id == spec.id)
                    .unwrap_or_else(|| panic!("{vendor:?} {} is not offered", spec.id));
                assert_eq!(preset.rules, None);
                assert_eq!(preset.auto_approval, spec.auto_approval);
                assert!(!preset.is_default);
                // The fixed text and notes are the whole description: the axes plan adds no note.
                assert!(!spec.notes.is_empty(), "{}", spec.id);
                assert_eq!(
                    preset.description,
                    Some(with_notes(spec.description, spec.notes.to_vec()))
                );
            }
        }
        // Stable within one posture: an owner preset stays before a tailored one, which
        // `presets_for` appends after the owner's presets.
        let modes = [mode(Posture::Plan, false), mode(Posture::Auto, true)];
        let tailored = |id: &str, posture| PermissionPreset {
            id: id.to_owned(),
            label: id.to_owned(),
            description: None,
            posture,
            sandbox: SandboxChoice::VendorDefault,
            auto_approval: None,
            rules: None,
            unenforced_defaults: UnenforcedDefaults::Refuse,
            requires_confirmation: false,
            is_default: false,
        };
        let mut presets = shared_presets(&modes, AutoApproval::Native, |_, _, _| offered(None));
        presets.push(tailored("x-auto", Posture::Auto));
        presets.push(tailored("x-plan", Posture::Plan));
        assert_eq!(
            ids_and_defaults(&finish_presets(presets, &modes)),
            [
                ("read-only", false),
                ("x-plan", false),
                ("workspace", true),
                ("x-auto", false)
            ]
        );
        // The fallback default never picks a tailored preset, even one with the vendor's default
        // posture: with "Work in the project" left out, only an owner preset can be the default.
        let fallback_only_tailored = vec![tailored("x-auto", Posture::Auto)];
        assert_eq!(
            ids_and_defaults(&finish_presets(fallback_only_tailored, &modes)),
            [("x-auto", false)]
        );
        let plan_default = [mode(Posture::Plan, true), mode(Posture::Auto, false)];
        let read_only =
            shared_presets(&plan_default, AutoApproval::Native, |_, _, _| offered(None))
                .into_iter()
                .filter(|preset| preset.id == "read-only")
                .map(|preset| PermissionPreset {
                    is_default: false,
                    ..preset
                });
        let tailored_first = std::iter::once(tailored("x-plan", Posture::Plan))
            .chain(read_only)
            .collect();
        assert_eq!(
            ids_and_defaults(&finish_presets(tailored_first, &plan_default)),
            [("x-plan", false), ("read-only", true)]
        );
    }

    /// Every tailored preset of every adapter describes at least one receipt line, so its
    /// receipt check is never vacuous ([`tailored_preset`] refuses an empty `describes`).
    #[test]
    fn every_tailored_preset_describes_a_receipt_line() {
        for vendor in Vendor::ALL {
            for spec in tailored_of(vendor) {
                assert!(!spec.describes.is_empty(), "{vendor:?} {}", spec.id);
            }
        }
        assert_eq!(
            Vendor::ALL
                .iter()
                .map(|&v| tailored_of(v).len())
                .sum::<usize>(),
            5
        );
    }

    /// A tailored preset is offered only when its id is not a shared one, its posture is listed,
    /// its axes compile and the plan has an exact receipt line for each native form its text
    /// describes; otherwise it is left out, so its fixed text never describes a launch that
    /// emits something else.
    #[test]
    fn a_tailored_preset_is_offered_only_when_the_plan_has_what_it_describes() {
        let spec = TailoredPreset {
            id: "antigravity-plan-first",
            label: "Plan first",
            description: "Starts in plan mode.",
            notes: &[],
            posture: Posture::Plan,
            sandbox: SandboxChoice::VendorDefault,
            auto_approval: None,
            describes: &[(ReceiptSubject::Posture, &["--mode", "plan"])],
        };
        let modes = permission_modes_for(Vendor::Antigravity);
        assert!(tailored_preset(Vendor::Antigravity, &modes, &spec).is_some());
        // A shared id keeps its meaning: never reused by a tailored preset.
        let shared = TailoredPreset {
            id: "read-only",
            ..spec
        };
        assert!(tailored_preset(Vendor::Antigravity, &modes, &shared).is_none());
        // The text describes a native form the plan does not emit.
        let other_mode = TailoredPreset {
            describes: &[(ReceiptSubject::Posture, &["--mode", "auto"])],
            ..spec
        };
        assert!(tailored_preset(Vendor::Antigravity, &modes, &other_mode).is_none());
        // The text describes a line the plan has but not exactly: Antigravity's sandbox-off line
        // is unsupported (no flag), so an empty native form under sandbox off is not exact.
        let inexact = TailoredPreset {
            posture: Posture::Bypass,
            sandbox: SandboxChoice::Off,
            describes: &[(ReceiptSubject::Sandbox, &[])],
            ..spec
        };
        assert!(tailored_preset(Vendor::Antigravity, &modes, &inexact).is_none());
        // An empty `describes` would pass the receipt check vacuously: refused.
        let describes_nothing = TailoredPreset {
            describes: &[],
            ..spec
        };
        assert!(tailored_preset(Vendor::Antigravity, &modes, &describes_nothing).is_none());
        // A posture the vendor does not list: Codex has no `ask`.
        let ask = TailoredPreset {
            id: "codex-ask",
            posture: Posture::Ask,
            describes: &[(ReceiptSubject::Posture, &["-a", "untrusted"])],
            ..spec
        };
        assert!(
            tailored_preset(Vendor::Codex, &permission_modes_for(Vendor::Codex), &ask).is_none()
        );
        // The Codex preset needs both of the lines its text describes.
        let codex = crate::codex_catalog::CODEX_TAILORED_PRESETS[0];
        let codex_modes = permission_modes_for(Vendor::Codex);
        assert!(tailored_preset(Vendor::Codex, &codex_modes, &codex).is_some());
        let read_only_sandbox = TailoredPreset {
            describes: &[
                (ReceiptSubject::Posture, &["-a", "on-request"]),
                (ReceiptSubject::Sandbox, &["-s", "read-only"]),
            ],
            ..codex
        };
        assert!(tailored_preset(Vendor::Codex, &codex_modes, &read_only_sandbox).is_none());
    }

    /// Advanced only: when full access would be the only preset, none is offered.
    #[test]
    fn presets_are_left_out_when_only_full_access_survives() {
        let all = [
            mode(Posture::Ask, false),
            mode(Posture::Auto, true),
            mode(Posture::Plan, false),
            mode(Posture::Bypass, false),
        ];
        let only_off = |_: Posture, sandbox: SandboxChoice, _: Option<RulePreset>| match sandbox {
            SandboxChoice::Off => offered(None),
            SandboxChoice::VendorDefault => PresetFit::Refused,
        };
        assert!(presets_from(&all, AutoApproval::Native, only_off).is_empty());
        // Only the bypass posture is listed: the same.
        let bypass_only = [mode(Posture::Bypass, true)];
        let keep_all = |_: Posture, _: SandboxChoice, _: Option<RulePreset>| offered(None);
        assert!(presets_from(&bypass_only, AutoApproval::Native, keep_all).is_empty());
        // One preset without a confirm step keeps full access beside it.
        let plan_and_bypass = [mode(Posture::Plan, false), mode(Posture::Bypass, true)];
        assert_eq!(
            ids_and_defaults(&presets_from(
                &plan_and_bypass,
                AutoApproval::Native,
                keep_all
            )),
            [("read-only", false), ("full-access", false)]
        );
        // Antigravity keeps `workspace` (it allows the web) beside full access, so it offers both.
        assert_eq!(
            ids_and_defaults(&default_presets(Vendor::Antigravity)),
            [("workspace", true), ("full-access", false)]
        );
    }

    /// An acknowledged preset carries the choice and its description names the gap after the
    /// base text.
    #[test]
    fn an_acknowledged_preset_names_the_gap() {
        let modes = [mode(Posture::Auto, true)];
        let presets = presets_from(&modes, AutoApproval::VendorReviewer, |_, _, _| {
            PresetFit::Offered {
                notes: vec![unenforced_note(Capability::FsWriteProtected)],
                unenforced_defaults: UnenforcedDefaults::Acknowledge,
                grants: GRANTED,
            }
        });
        assert_eq!(presets.len(), 1);
        assert_eq!(
            presets[0].unenforced_defaults,
            UnenforcedDefaults::Acknowledge
        );
        assert_eq!(
            presets[0].description.as_deref(),
            Some(
                "Edits the project and uses the web; an automatic reviewer approves \
                 each action. Cannot block writes to protected paths like .git."
            )
        );
    }

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    #[test]
    fn read_cache_file_stays_under_home_and_reports_missing_files_as_none() {
        let home = tempfile::tempdir().unwrap();
        let far = Instant::now() + Duration::from_secs(60);
        let cx = CatalogContext::new(Some(home.path()), &no_env, far);
        assert!(
            read_cache_file(&cx, "x", ".x/cache.json")
                .unwrap()
                .is_none()
        );
        for escaping in ["../cache.json", "/etc/passwd", ".x/../../cache.json"] {
            assert!(matches!(
                read_cache_file(&cx, "x", escaping),
                Err(VendorAdapterError::InvalidConfig { .. })
            ));
        }
        let no_home = CatalogContext::new(None, &no_env, far);
        assert!(
            read_cache_file(&no_home, "x", ".x/cache.json")
                .unwrap()
                .is_none()
        );

        std::fs::create_dir_all(home.path().join(".x/cache.json")).unwrap();
        assert!(matches!(
            read_cache_file(&cx, "x", ".x/cache.json"),
            Err(VendorAdapterError::InvalidConfig { .. })
        ));
    }

    /// A parent that is a regular file (`~/.y` is a file, not a directory) reads as a missing
    /// cache, as the Hub's discovery treats it.
    #[test]
    fn read_cache_file_under_a_regular_file_is_none() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(".y"), b"not a directory").unwrap();
        let far = Instant::now() + Duration::from_secs(60);
        let cx = CatalogContext::new(Some(home.path()), &no_env, far);
        assert!(
            read_cache_file(&cx, "y", ".y/cache.json")
                .unwrap()
                .is_none()
        );
    }

    /// A home directory that does not exist reads as no cache (the built-in list), as it did
    /// before the home was canonicalized, not as a transport error.
    #[test]
    fn read_cache_file_with_a_missing_home_is_none() {
        let root = tempfile::tempdir().unwrap();
        let far = Instant::now() + Duration::from_secs(60);
        for home in [root.path().join("gone"), root.path().join("gone/deeper")] {
            let cx = CatalogContext::new(Some(&home), &no_env, far);
            assert!(
                read_cache_file(&cx, "x", ".x/cache.json")
                    .unwrap()
                    .is_none(),
                "{home:?}"
            );
        }
        // A home path whose parent is a regular file is missing too (ENOTDIR).
        let file = root.path().join("plain");
        std::fs::write(&file, b"").unwrap();
        let home = file.join("home");
        let cx = CatalogContext::new(Some(&home), &no_env, far);
        assert!(
            read_cache_file(&cx, "x", ".x/cache.json")
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
    fn cx_in(home: &Path) -> CatalogContext<'_> {
        CatalogContext::new(
            Some(home),
            &no_env,
            Instant::now() + Duration::from_secs(60),
        )
    }

    #[cfg(unix)]
    fn reason(error: VendorAdapterError) -> String {
        match error {
            VendorAdapterError::InvalidConfig { reason, .. }
            | VendorAdapterError::Transport { reason, .. } => reason,
            other => panic!("unexpected error {other:?}"),
        }
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` is a valid NUL-terminated C string for the duration of the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }

    /// Run `call` on a thread and fail (not hang) when it does not return in 5 seconds. On a
    /// timeout, `fifo` is opened for writing first, so a reader blocked on it can exit.
    #[cfg(unix)]
    fn returns_promptly<T: Send + 'static>(
        fifo: &Path,
        call: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        use std::sync::mpsc;
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(call());
        });
        match receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => result,
            Err(_) => {
                let _ = OpenOptions::new().write(true).open(fifo);
                panic!("reading the cache path waited on a FIFO");
            }
        }
    }

    /// A FIFO at the cache path is refused at once, not waited on.
    #[cfg(unix)]
    #[test]
    fn read_cache_file_refuses_a_fifo_without_waiting() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".x")).unwrap();
        let fifo = home.path().join(".x/cache.json");
        make_fifo(&fifo);
        let root = home.path().to_owned();
        let result = returns_promptly(&fifo, move || {
            read_cache_file(&cx_in(&root), "x", ".x/cache.json").map_err(reason)
        });
        assert_eq!(
            result.unwrap_err(),
            "`~/.x/cache.json` is not a regular file"
        );
    }

    /// The open step on its own (past the `lstat` pre-check, as when a FIFO is swapped in after
    /// it): `O_NONBLOCK` keeps the open from waiting for a writer, and the `fstat` check refuses
    /// the handle. Without `O_NONBLOCK` this times out; without the `fstat` type check it reads
    /// the FIFO as an empty file.
    #[cfg(unix)]
    #[test]
    fn open_and_fstat_refuse_a_fifo_without_waiting() {
        let root = tempfile::tempdir().unwrap();
        let fifo = root.path().join("cache.json");
        make_fifo(&fifo);
        let opened = fifo.clone();
        let result = returns_promptly(&fifo, move || {
            let file =
                open_nofollow_nonblocking(&opened).map_err(|e| CacheFileProblem::Io(e.kind()))?;
            check_opened(&file, MAX_CACHE_FILE_BYTES, MAX_CACHE_FILE_BYTES).map(|_| ())
        });
        assert_eq!(result, Err(CacheFileProblem::NotRegular));

        // The same check runs in the reader: an opener that hands back the FIFO in place of the
        // checked regular file is refused.
        let regular = root.path().join("regular.json");
        std::fs::write(&regular, b"{}").unwrap();
        let swapped = fifo.clone();
        let result = returns_promptly(&fifo, move || {
            read_regular_capped(&regular, MAX_CACHE_FILE_BYTES, |_| {
                open_nofollow_nonblocking(&swapped)
            })
            .map(|found| found.is_some())
        });
        assert_eq!(result, Err(CacheFileProblem::NotRegular));
    }

    /// The `lstat` pre-check on its own: a FIFO, a directory or an oversized file is refused
    /// before the opener is ever called (here an opener that would fail the test).
    #[cfg(unix)]
    #[test]
    fn precheck_refuses_before_opening() {
        let root = tempfile::tempdir().unwrap();
        let fifo = root.path().join("fifo");
        make_fifo(&fifo);
        let never = |_: &Path| -> std::io::Result<File> { panic!("the pre-check let this open") };
        assert_eq!(
            read_regular_capped(&fifo, 16, never).map(|f| f.is_some()),
            Err(CacheFileProblem::NotRegular)
        );
        assert_eq!(
            read_regular_capped(root.path(), 16, never).map(|f| f.is_some()),
            Err(CacheFileProblem::Directory)
        );
        let big = root.path().join("big");
        std::fs::write(&big, [b' '; 17]).unwrap();
        assert_eq!(
            read_regular_capped(&big, 16, never).map(|f| f.is_some()),
            Err(CacheFileProblem::TooLarge)
        );
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&big, &link).unwrap();
        assert_eq!(
            read_regular_capped(&link, 16, never).map(|f| f.is_some()),
            Err(CacheFileProblem::FinalLink)
        );
        // At the limit, the file is opened and read.
        std::fs::write(&big, [b' '; 16]).unwrap();
        let (bytes, _) = read_regular_capped(&big, 16, open_nofollow_nonblocking)
            .unwrap()
            .unwrap();
        assert_eq!(bytes.len(), 16);
    }

    /// The `fstat` size check on its own, and in the reader when the opened handle is not the
    /// file that the pre-check saw.
    #[test]
    fn fstat_refuses_an_oversized_handle() {
        let root = tempfile::tempdir().unwrap();
        let small = root.path().join("small");
        std::fs::write(&small, [b' '; 4]).unwrap();
        let big = root.path().join("big");
        std::fs::write(&big, [b' '; 17]).unwrap();
        let handle = File::open(&big).unwrap();
        assert_eq!(
            check_opened(&handle, 16, 16).err(),
            Some(CacheFileProblem::TooLarge)
        );
        assert!(check_opened(&handle, 17, 17).is_ok());
        assert_eq!(
            read_regular_capped(&small, 16, |_| File::open(&big)).map(|f| f.is_some()),
            Err(CacheFileProblem::TooLarge)
        );
    }

    /// A reader that counts the bytes it serves.
    struct Counting {
        left: usize,
        served: usize,
    }

    impl Read for Counting {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.left);
            buf[..n].fill(b' ');
            self.left -= n;
            self.served += n;
            Ok(n)
        }
    }

    /// The read itself takes at most `max + 1` bytes, so a file that grows after the size
    /// checks is not read whole; more than `max` bytes is too large.
    #[test]
    fn read_capped_reads_at_most_one_byte_past_the_limit() {
        let mut source = Counting {
            left: 10_000,
            served: 0,
        };
        assert_eq!(
            read_capped(&mut source, 16),
            Err(CacheFileProblem::TooLarge)
        );
        assert!(source.served <= 17, "read {} bytes", source.served);
        let mut exact = Counting {
            left: 16,
            served: 0,
        };
        assert_eq!(read_capped(&mut exact, 16).unwrap().len(), 16);
        let mut over = Counting {
            left: 17,
            served: 0,
        };
        assert_eq!(read_capped(&mut over, 16), Err(CacheFileProblem::TooLarge));
    }

    /// The final path component is never followed: a link to a regular file, a directory, a
    /// device or nothing is refused with fixed text, and the open itself refuses a link that
    /// replaces a checked file (`O_NOFOLLOW`, `ELOOP`).
    #[cfg(unix)]
    #[test]
    fn read_cache_file_refuses_a_final_symlink() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".x");
        std::fs::create_dir(&dir).unwrap();
        let target = dir.join("real.json");
        std::fs::write(&target, b"{}").unwrap();
        let link = dir.join("cache.json");
        let refused = "`~/.x/cache.json` is a symbolic link; vendor cache links are not followed";
        for pointee in [
            target.clone(),
            dir.clone(),
            "/dev/null".into(),
            "/dev/zero".into(),
            dir.join("missing.json"),
        ] {
            let _ = std::fs::remove_file(&link);
            symlink(&pointee, &link).unwrap();
            let error = read_cache_file(&cx_in(home.path()), "x", ".x/cache.json").unwrap_err();
            assert!(
                matches!(error, VendorAdapterError::InvalidConfig { .. }),
                "{pointee:?}: {error:?}"
            );
            assert_eq!(reason(error), refused, "{pointee:?}");
        }
        assert_eq!(
            read_regular_capped(&target, 16, |_| open_nofollow_nonblocking(&link))
                .map(|f| f.is_some()),
            Err(CacheFileProblem::FinalLink)
        );
    }

    /// A linked directory on the path is read when it resolves inside the home directory and
    /// refused when it resolves outside it.
    #[cfg(unix)]
    #[test]
    fn read_cache_file_follows_directory_links_only_inside_home() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let inside = home.path().join("vendor-data");
        std::fs::create_dir(&inside).unwrap();
        std::fs::write(inside.join("cache.json"), b"{\"inside\":1}").unwrap();
        symlink(&inside, home.path().join(".x")).unwrap();
        let (bytes, _) = read_cache_file(&cx_in(home.path()), "x", ".x/cache.json")
            .unwrap()
            .unwrap();
        assert_eq!(bytes, b"{\"inside\":1}");

        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("cache.json"), b"{\"outside\":1}").unwrap();
        symlink(outside.path(), home.path().join(".y")).unwrap();
        let error = read_cache_file(&cx_in(home.path()), "y", ".y/cache.json").unwrap_err();
        assert!(
            matches!(error, VendorAdapterError::InvalidConfig { .. }),
            "{error:?}"
        );
        assert_eq!(
            reason(error),
            "the directory of `~/.y/cache.json` resolves outside the home directory"
        );

        // A directory link whose target is missing reads as no cache.
        symlink(home.path().join("gone"), home.path().join(".z")).unwrap();
        assert!(
            read_cache_file(&cx_in(home.path()), "z", ".z/cache.json")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn file_provenance_uses_the_modification_time() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("f");
        let file = File::create(&path).unwrap();
        let at = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        file.set_modified(at).unwrap();
        let provenance = file_provenance(&file.metadata().unwrap(), None);
        assert_eq!(provenance.source, CatalogSource::Cache);
        assert_eq!(provenance.observed_at, Some(at));
        assert_eq!(provenance.max_age, None);
    }

    fn names(found: &CacheDir) -> Vec<&str> {
        found.files.iter().map(|f| f.name.as_str()).collect()
    }

    fn dir_in(
        home: &Path,
        root: CacheRoot<'_>,
        max_files: usize,
        max_bytes: u64,
    ) -> Result<Option<CacheDir>, VendorAdapterError> {
        let far = Instant::now() + Duration::from_secs(60);
        let cx = CatalogContext::new(Some(home), &no_env, far);
        read_cache_dir(&cx, "x", root, ".x/cat", max_files, max_bytes)
    }

    fn dir_reason(error: VendorAdapterError) -> String {
        match error {
            VendorAdapterError::InvalidConfig { reason, .. }
            | VendorAdapterError::Transport { reason, .. } => reason,
            other => panic!("unexpected error {other:?}"),
        }
    }

    /// JSON files are read in name order; other names (and a dot file named `.json`) are
    /// ignored; a missing directory, home or root is `None`, and an empty directory is no files.
    #[test]
    fn read_cache_dir_reads_json_files_in_name_order() {
        let home = tempfile::tempdir().unwrap();
        assert!(
            dir_in(home.path(), CacheRoot::Home, 8, 1024)
                .unwrap()
                .is_none()
        );
        let dir = home.path().join(".x/cat");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(
            dir_in(home.path(), CacheRoot::Home, 8, 1024)
                .unwrap()
                .unwrap()
                .files
                .is_empty()
        );
        for (name, body) in [
            ("20-b.json", "{\"b\":1}"),
            ("10-a.json", "{\"a\":1}"),
            ("notes.txt", "not read"),
            ("upper.JSON", "not read"),
            (".json", "not read"),
            ("30-c.json.bak", "not read"),
        ] {
            std::fs::write(dir.join(name), body).unwrap();
        }
        // A subdirectory without the extension is ignored, too.
        std::fs::create_dir(dir.join("sub")).unwrap();
        let files = dir_in(home.path(), CacheRoot::Home, 8, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&files), ["10-a.json", "20-b.json"]);
        assert_eq!((files.unread, files.refused), (0, 0));
        assert_eq!(files.files[0].bytes, b"{\"a\":1}");
        assert!(files.files[0].modified.is_some());

        let far = Instant::now() + Duration::from_secs(60);
        let no_home = CatalogContext::new(None, &no_env, far);
        assert!(
            read_cache_dir(&no_home, "x", CacheRoot::Home, ".x/cat", 8, 1024)
                .unwrap()
                .is_none()
        );
        let missing = home.path().join("gone");
        let root = CacheRoot::Setting {
            name: "$X",
            path: &missing,
        };
        assert!(dir_in(home.path(), root, 8, 1024).unwrap().is_none());
        // A regular file where the directory should be is a missing cache.
        std::fs::write(home.path().join(".y"), b"").unwrap();
        let cx = CatalogContext::new(Some(home.path()), &no_env, far);
        assert!(
            read_cache_dir(&cx, "x", CacheRoot::Home, ".y/cat", 8, 1024)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn read_cache_dir_refuses_escaping_paths_and_a_relative_root() {
        let home = tempfile::tempdir().unwrap();
        let far = Instant::now() + Duration::from_secs(60);
        let cx = CatalogContext::new(Some(home.path()), &no_env, far);
        for escaping in ["", "../cat", "/etc", ".x/../../cat"] {
            assert!(matches!(
                read_cache_dir(&cx, "x", CacheRoot::Home, escaping, 8, 1024),
                Err(VendorAdapterError::InvalidConfig { .. })
            ));
        }
        let relative = Path::new("relative/dir");
        let error = read_cache_dir(
            &cx,
            "x",
            CacheRoot::Setting {
                name: "$X",
                path: relative,
            },
            "cat",
            8,
            1024,
        )
        .unwrap_err();
        assert_eq!(dir_reason(error), "`$X` is not an absolute path");
    }

    /// Past the file limit, the first names in byte order are read and the rest are counted as
    /// unread; other names do not count.
    #[test]
    fn read_cache_dir_keeps_the_first_names_past_the_file_count() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".x/cat");
        std::fs::create_dir_all(&dir).unwrap();
        for n in [2, 10, 0, 1] {
            std::fs::write(dir.join(format!("{n}.json")), b"{}").unwrap();
            std::fs::write(dir.join(format!("{n}.txt")), b"{}").unwrap();
        }
        let all = dir_in(home.path(), CacheRoot::Home, 4, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&all), ["0.json", "1.json", "10.json", "2.json"]);
        assert_eq!(all.unread, 0);
        // Byte order, not numeric order: `2.json` sorts last and is the one left out.
        let capped = dir_in(home.path(), CacheRoot::Home, 3, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&capped), ["0.json", "1.json", "10.json"]);
        assert_eq!((capped.unread, capped.refused), (1, 0));
        let none = dir_in(home.path(), CacheRoot::Home, 0, 1024)
            .unwrap()
            .unwrap();
        assert!(none.files.is_empty());
        assert_eq!(none.unread, 4);
    }

    /// The files together may hold at most the byte budget; exactly the budget is read. A file
    /// past what is left is not read and is counted; a later, smaller file can still fit.
    #[test]
    fn read_cache_dir_skips_files_past_the_total_bytes() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".x/cat");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.json"), [b' '; 6]).unwrap();
        std::fs::write(dir.join("b.json"), [b' '; 4]).unwrap();
        let exact = dir_in(home.path(), CacheRoot::Home, 8, 10)
            .unwrap()
            .unwrap();
        assert_eq!(names(&exact), ["a.json", "b.json"]);
        assert_eq!(exact.unread, 0);
        std::fs::write(dir.join("c.json"), [b' '; 3]).unwrap();
        let found = dir_in(home.path(), CacheRoot::Home, 8, 9).unwrap().unwrap();
        assert_eq!(names(&found), ["a.json", "c.json"]);
        assert_eq!((found.unread, found.refused), (1, 0));
    }

    /// One file past `MAX_CACHE_FILE_BYTES` is skipped and counted; the other files are read.
    #[test]
    fn read_cache_dir_skips_a_file_past_the_per_file_cap() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".x/cat");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.json"), b"{}").unwrap();
        let big = vec![b' '; usize::try_from(MAX_CACHE_FILE_BYTES).unwrap() + 1];
        std::fs::write(dir.join("b.json"), big).unwrap();
        std::fs::write(dir.join("c.json"), b"{}").unwrap();
        let found = dir_in(home.path(), CacheRoot::Home, 8, 4 * MAX_CACHE_FILE_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(names(&found), ["a.json", "c.json"]);
        assert_eq!(found.unread, 1);
    }

    /// With less than `MAX_CACHE_FILE_BYTES` left in the budget, a file past the per-file cap
    /// and a file within the cap but past what is left are both left out unread.
    #[test]
    fn read_cache_dir_skips_past_the_cap_and_past_the_budget() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".x/cat");
        std::fs::create_dir_all(&dir).unwrap();
        let cap = usize::try_from(MAX_CACHE_FILE_BYTES).unwrap();
        // `a.json` uses most of the budget, so less than the cap is left for `b.json`.
        std::fs::write(dir.join("a.json"), vec![b' '; cap]).unwrap();
        std::fs::write(dir.join("b.json"), vec![b' '; cap + 1]).unwrap();
        let budget = MAX_CACHE_FILE_BYTES + MAX_CACHE_FILE_BYTES / 2;
        let found = dir_in(home.path(), CacheRoot::Home, 8, budget)
            .unwrap()
            .unwrap();
        assert_eq!(names(&found), ["a.json"]);
        assert_eq!(found.unread, 1);

        std::fs::write(dir.join("b.json"), vec![b' '; cap]).unwrap();
        let found = dir_in(home.path(), CacheRoot::Home, 8, budget)
            .unwrap()
            .unwrap();
        assert_eq!(names(&found), ["a.json"]);
        assert_eq!(found.unread, 1);
    }

    /// A directory whose name ends in `.json` is skipped and counted as unread (the Hub's
    /// discovery skips it too); a link to a directory is counted as refused.
    #[cfg(unix)]
    #[test]
    fn read_cache_dir_skips_a_directory_named_json() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".x/cat");
        std::fs::create_dir_all(dir.join("old.json")).unwrap();
        std::fs::write(dir.join("a.json"), b"{}").unwrap();
        let found = dir_in(home.path(), CacheRoot::Home, 8, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&found), ["a.json"]);
        assert_eq!((found.unread, found.refused), (1, 0));

        std::os::unix::fs::symlink(dir.join("old.json"), dir.join("link.json")).unwrap();
        let found = dir_in(home.path(), CacheRoot::Home, 8, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&found), ["a.json"]);
        assert_eq!((found.unread, found.refused), (1, 1));
    }

    /// The size checks take the per-file cap first, then the budget.
    #[test]
    fn size_check_orders_the_cap_before_the_budget() {
        assert_eq!(size_check(16, 16, 16), Ok(()));
        assert_eq!(size_check(17, 16, 4), Err(CacheFileProblem::TooLarge));
        assert_eq!(size_check(5, 16, 4), Err(CacheFileProblem::OverBudget));
    }

    /// A linked JSON file is refused and counted (whatever it points at) and nothing is read
    /// through it; a FIFO is refused without waiting; a linked directory on the path is read only
    /// when it resolves under the root.
    #[cfg(unix)]
    #[test]
    fn read_cache_dir_link_policy() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".x/cat");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(home.path().join("real.json"), b"{\"linked\":1}").unwrap();
        std::fs::write(dir.join("a.json"), b"{}").unwrap();
        symlink(home.path().join("real.json"), dir.join("TOPSECRET-b.json")).unwrap();
        symlink(home.path().join("gone.json"), dir.join("c.json")).unwrap();
        let found = dir_in(home.path(), CacheRoot::Home, 8, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&found), ["a.json"]);
        assert_eq!((found.unread, found.refused), (0, 2));
        assert!(found.files.iter().all(|f| f.bytes == b"{}"));
        std::fs::remove_file(dir.join("TOPSECRET-b.json")).unwrap();
        std::fs::remove_file(dir.join("c.json")).unwrap();

        // A FIFO is not waited on.
        make_fifo(&dir.join("fifo.json"));
        let root = home.path().to_owned();
        let fifo = dir.join("fifo.json");
        let found = returns_promptly(&fifo, move || {
            dir_in(&root, CacheRoot::Home, 8, 1024).map_err(dir_reason)
        })
        .unwrap()
        .unwrap();
        assert_eq!(names(&found), ["a.json"]);
        assert_eq!((found.unread, found.refused), (0, 1));
        std::fs::remove_file(dir.join("fifo.json")).unwrap();

        // `~/.y` links to `~/.x`: inside the home, read.
        symlink(home.path().join(".x"), home.path().join(".y")).unwrap();
        let far = Instant::now() + Duration::from_secs(60);
        let cx = CatalogContext::new(Some(home.path()), &no_env, far);
        let files = read_cache_dir(&cx, "x", CacheRoot::Home, ".y/cat", 8, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&files), ["a.json"]);

        // `~/.z` links outside the home: refused.
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("cat")).unwrap();
        symlink(outside.path(), home.path().join(".z")).unwrap();
        let error = read_cache_dir(&cx, "x", CacheRoot::Home, ".z/cat", 8, 1024).unwrap_err();
        assert_eq!(
            dir_reason(error),
            "`~/.z/cat` resolves outside the home directory"
        );
    }

    /// A setting root outside the home directory is read; a directory under it that links out of
    /// it is refused, and messages name the setting, never its value.
    #[cfg(unix)]
    #[test]
    fn read_cache_dir_under_a_setting_root_outside_home() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(data.path().join("v/cat")).unwrap();
        std::fs::write(data.path().join("v/cat/a.json"), b"{}").unwrap();
        let far = Instant::now() + Duration::from_secs(60);
        let cx = CatalogContext::new(Some(home.path()), &no_env, far);
        let root = CacheRoot::Setting {
            name: "$DATA",
            path: data.path(),
        };
        let files = read_cache_dir(&cx, "x", root, "v/cat", 8, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&files), ["a.json"]);

        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::create_dir(elsewhere.path().join("cat")).unwrap();
        symlink(elsewhere.path(), data.path().join("w")).unwrap();
        let error = read_cache_dir(&cx, "x", root, "w/cat", 8, 1024).unwrap_err();
        let text = dir_reason(error);
        assert_eq!(text, "`$DATA/w/cat` resolves outside `$DATA`");
        assert!(!text.contains(&*data.path().to_string_lossy()));
    }

    #[test]
    fn read_cache_dir_past_its_deadline_is_a_transport_error() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".x/cat")).unwrap();
        let cx = CatalogContext::new(Some(home.path()), &no_env, Instant::now());
        let error = read_cache_dir(&cx, "x", CacheRoot::Home, ".x/cat", 8, 1024).unwrap_err();
        assert!(
            matches!(error, VendorAdapterError::Transport { .. }),
            "{error:?}"
        );
    }

    /// The log line counts what the parser left out, and never names an id or a file.
    #[test]
    fn report_summary_counts_only() {
        use crate::catalog_parse::{ParseError, ParseReport, SkipReason, SkippedFile, SkippedRow};
        assert_eq!(report_summary(&ParseReport::default()), None);
        let hidden_only = ParseReport {
            hidden_rows: 7,
            ..ParseReport::default()
        };
        assert_eq!(report_summary(&hidden_only), None);
        let report = ParseReport {
            hidden_rows: 3,
            skipped_rows: vec![SkippedRow {
                file: Some("TOPSECRET-file.json".into()),
                index: 4,
                reason: SkipReason::DuplicateId("TOPSECRET-model".into()),
            }],
            skipped_files: vec![SkippedFile {
                name: "TOPSECRET-other.json".into(),
                error: ParseError::WrongShape("x"),
            }],
            truncated_models: 2,
            invalid_fetched_at: true,
            ..ParseReport::default()
        };
        let line = report_summary(&report).unwrap();
        assert_eq!(
            line,
            "1 skipped files, 1 skipped rows, 2 truncated models, 1 invalid fetch times"
        );
        assert!(!line.contains("TOPSECRET"));
        // Entries the reader left out count as skipped files.
        let unread = ParseReport {
            unread_files: 2,
            ..report
        };
        assert_eq!(
            report_summary(&unread).unwrap(),
            "3 skipped files, 1 skipped rows, 2 truncated models, 1 invalid fetch times"
        );
        // Entries the reader refused have their own count.
        let refused = ParseReport {
            refused_files: 2,
            ..ParseReport::default()
        };
        assert_eq!(
            report_summary(&refused).unwrap(),
            "2 refused links or special files"
        );
    }

    /// A summary is logged once while it stays the same, again when it changes, and once more
    /// when the parse is clean again; a first clean parse logs nothing. Vendors are separate.
    #[test]
    fn parse_report_log_line_logs_only_changes() {
        let last = Mutex::new(BTreeMap::new());
        let two = || Some("2 skipped rows".to_owned());
        assert_eq!(parse_report_log_line(&last, "v", None), None);
        let first = parse_report_log_line(&last, "v", two()).unwrap();
        assert_eq!(
            first,
            "fl-vendor-adapters: catalog of vendor `v`: the cache parser left out or changed \
             entries: 2 skipped rows"
        );
        assert_eq!(parse_report_log_line(&last, "v", two()), None);
        // Another vendor with the same counts has its own line.
        assert!(parse_report_log_line(&last, "w", two()).is_some());
        let changed = parse_report_log_line(&last, "v", Some("3 skipped rows".to_owned()));
        assert!(changed.unwrap().ends_with("entries: 3 skipped rows"));
        assert_eq!(
            parse_report_log_line(&last, "v", None).unwrap(),
            "fl-vendor-adapters: catalog of vendor `v`: the cache parse is clean again"
        );
        assert_eq!(parse_report_log_line(&last, "v", None), None);
        // The same fault after a clean parse is logged again.
        assert!(parse_report_log_line(&last, "v", two()).is_some());
    }

    /// The live probe's line names the probe, not the cache parser, and its counts use the
    /// singular for 1. A cache parser keeps its plural nouns.
    #[test]
    fn live_probe_lines_name_the_probe_and_use_the_singular() {
        use crate::catalog_parse::ParseReport;
        let one = ParseReport {
            failed_engines: 1,
            ..ParseReport::default()
        };
        let two = ParseReport {
            failed_engines: 2,
            ..ParseReport::default()
        };
        let live = |report: &ParseReport| report_summary_from(report, ReportSource::LiveProbe);
        assert_eq!(
            live(&one).as_deref(),
            Some("1 engine without a usable answer")
        );
        assert_eq!(
            live(&two).as_deref(),
            Some("2 engines without a usable answer")
        );
        assert_eq!(
            report_summary(&one).as_deref(),
            Some("1 engines without a usable answer")
        );
        // Every count noun has a singular for the live probe.
        let all_one = ParseReport {
            unread_files: 1,
            refused_files: 1,
            skipped_efforts: 1,
            unlisted_default_efforts: 1,
            invalid_context_windows: 1,
            extra_default_models: 1,
            truncated_labels: 1,
            control_character_labels: 1,
            truncated_windows: 1,
            truncated_models: 1,
            invalid_fetched_at: true,
            failed_engines: 1,
            ..ParseReport::default()
        };
        assert_eq!(
            live(&all_one).unwrap(),
            "1 skipped file, 1 refused link or special file, 1 skipped effort, \
             1 unlisted default effort, 1 invalid context window, 1 extra default model, \
             1 truncated label, 1 label with control characters, 1 truncated context window, \
             1 truncated model, 1 invalid fetch time, 1 engine without a usable answer"
        );
        let all_two = ParseReport {
            unread_files: 2,
            refused_files: 2,
            skipped_efforts: 2,
            unlisted_default_efforts: 2,
            invalid_context_windows: 2,
            extra_default_models: 2,
            truncated_labels: 2,
            control_character_labels: 2,
            truncated_windows: 2,
            truncated_models: 2,
            failed_engines: 2,
            ..ParseReport::default()
        };
        assert_eq!(live(&all_two), report_summary(&all_two));

        let last = Mutex::new(BTreeMap::new());
        let line =
            |summary| parse_report_log_line_from(&last, "local", ReportSource::LiveProbe, summary);
        assert_eq!(
            line(live(&one)).unwrap(),
            "fl-vendor-adapters: catalog of vendor `local`: the live probe left out or changed \
             entries: 1 engine without a usable answer"
        );
        assert_eq!(line(live(&one)), None);
        assert_eq!(
            line(None).unwrap(),
            "fl-vendor-adapters: catalog of vendor `local`: the live probe is clean again"
        );
        assert_eq!(line(None), None);
    }

    /// A lock poisoned by a panic elsewhere is still used.
    #[test]
    fn parse_report_log_line_tolerates_a_poisoned_lock() {
        let last = Mutex::new(BTreeMap::new());
        let _ = std::panic::catch_unwind(|| {
            let _guard = last.lock().unwrap();
            panic!("poison the lock");
        });
        assert!(last.is_poisoned());
        assert!(parse_report_log_line(&last, "v", Some("1 skipped rows".to_owned())).is_some());
        assert_eq!(
            parse_report_log_line(&last, "v", Some("1 skipped rows".to_owned())),
            None
        );
    }
}
