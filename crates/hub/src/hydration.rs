//! Filesystem-backed startup guidance. Logical project names are never read paths.
use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};

use fl_core::agent::AreaRecord;
use fl_core::authority::{MAX_AREA_DEPTH, complete_parent_chain};
use fl_core::store::{AgentRegistry, Catalog};
use fl_mcp::project_paths::{GitProjectLayout, resolve_git_project};

use crate::project_init::{
    ConfigEntry, binding_config_entries, read_config, resolve_bound_project, user_config_path,
};

const PROJECT_FILES: [&str; 3] = ["AGENTS.md", "WORKFLOW.md", "PERSONA.md"];
// Leave space for the existing prompt and other launch arguments.
const MAX_ANCESTOR_GUIDANCE_BYTES: usize = 8 * 1024;
// Keep room for every diagnostic a chain at the legacy depth limit could produce.
const MAX_ANCESTOR_WARNING_DETAILS: usize = MAX_AREA_DEPTH * PROJECT_FILES.len();
const ANCESTOR_HEADING: &str =
    "Read inherited project guidance in this order, then read the current project guidance.\n";
pub(crate) const ANCESTOR_BUDGET_WARNING: &str =
    "some ancestor guidance paths were omitted to fit the launch prompt";

pub(crate) struct HydrationPrompt {
    pub text: String,
    pub warnings: Vec<String>,
    ancestor_range: Option<Range<usize>>,
}

impl HydrationPrompt {
    pub(crate) fn has_ancestor_instructions(&self) -> bool {
        self.ancestor_range.is_some()
    }

    pub(crate) fn fit_launch_argv(&mut self, argv: &mut [String], windows: bool) -> bool {
        let Some(range) = self.ancestor_range.clone() else {
            return false;
        };
        let bytes: usize = argv.iter().map(String::len).sum();
        if bytes <= fl_host_proto::MAX_ARGV_AGGREGATE
            && (!windows || fl_host_proto::windows_command_line(argv).is_ok())
        {
            return false;
        }
        // Hosted adapters pass this startup prompt as an argument. Preserve the original
        // prompt if the rest of the argv leaves insufficient space for inherited guidance.
        let Some(argument) = argv.iter_mut().find(|arg| **arg == self.text) else {
            return false;
        };
        self.text.replace_range(range, "");
        argument.clone_from(&self.text);
        self.ancestor_range = None;
        true
    }
}

#[derive(Default)]
pub(crate) struct Context {
    workspace: Option<PathBuf>,
    project: Option<PathBuf>,
    ancestor_instructions: String,
    warnings: Vec<String>,
}

pub(crate) enum RoleGuidance<'a> {
    File,
    Catalog(&'a str),
    StructuralCustom,
}

fn canonical_dir(path: &Path) -> Option<PathBuf> {
    path.canonicalize().ok().filter(|p| p.is_dir())
}

fn registered_dir(path: &Path) -> Option<PathBuf> {
    // A binding has no specified base for relative paths. Do not let the hub's
    // process cwd accidentally authorize another repository's instructions.
    path.is_absolute().then(|| canonical_dir(path)).flatten()
}

pub(crate) fn anchored_registered_dir(path: &Path) -> Option<PathBuf> {
    let canonical = registered_dir(path)?;
    same_registered_path(path, &canonical).then_some(canonical)
}

#[cfg(not(windows))]
pub(crate) fn same_registered_path(path: &Path, canonical: &Path) -> bool {
    path == canonical
}

#[cfg(windows)]
pub(crate) fn same_registered_path(path: &Path, canonical: &Path) -> bool {
    path == canonical || same_windows_path_spelling(path, canonical)
}

#[cfg(windows)]
fn same_windows_path_spelling(path: &Path, canonical: &Path) -> bool {
    use std::path::{Component, Prefix};

    let (mut path, mut canonical) = (path.components(), canonical.components());
    let (Some(Component::Prefix(left)), Some(Component::Prefix(right))) =
        (path.next(), canonical.next())
    else {
        return false;
    };
    // canonicalize adds the extended-length prefix. Compare the prefix payload
    // and require all path components to retain their spelling.
    let same_prefix = match (left.kind(), right.kind()) {
        (Prefix::Disk(a) | Prefix::VerbatimDisk(a), Prefix::Disk(b) | Prefix::VerbatimDisk(b)) => {
            a == b
        }
        (
            Prefix::UNC(a, b) | Prefix::VerbatimUNC(a, b),
            Prefix::UNC(c, d) | Prefix::VerbatimUNC(c, d),
        ) => a == c && b == d,
        _ => false,
    };
    same_prefix && path.eq(canonical)
}

fn matching_dirs(parent: &Path, name: &str) -> Vec<PathBuf> {
    std::fs::read_dir(parent)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(name)
        })
        .filter_map(|entry| canonical_dir(&entry.path()))
        .collect()
}

fn unique(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    paths.dedup();
    paths
}

pub(crate) type ProjectRoots = Result<Vec<String>, ()>;
pub(crate) type AncestorAreas = Result<Vec<AreaRecord>, ()>;

pub(crate) fn project_roots(store: &impl Catalog) -> ProjectRoots {
    store
        .list_projects()
        .map(|projects| projects.into_iter().map(|project| project.root).collect())
        .map_err(|_| ())
}

pub(crate) fn ancestor_areas(store: &impl AgentRegistry, name: &str) -> AncestorAreas {
    let Some(area) = store.get_area(name).map_err(|_| ())? else {
        return Ok(Vec::new());
    };
    if area.parent.is_none() {
        return Ok(Vec::new());
    }
    let areas: BTreeMap<_, _> = store
        .list_areas()
        .map_err(|_| ())?
        .into_iter()
        .map(|area| (area.area_key.clone(), area))
        .collect();
    let start = areas.get(&area.area_key).ok_or(())?;
    let chain = complete_parent_chain(&areas, start).map_err(|_| ())?;
    Ok(chain
        .into_iter()
        .rev()
        .map(|key| areas[key].clone())
        .collect())
}

fn catalog_ancestor_root(projects: &[String], key: &str) -> Option<PathBuf> {
    let candidates = projects
        .iter()
        .map(|project| Path::new(project.trim()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(key))
        })
        .map(registered_dir)
        .collect::<Option<Vec<_>>>()?;
    let mut roots = unique(candidates);
    if roots.len() == 1 { roots.pop() } else { None }
}

fn trusted_ancestor_root(
    area: &AreaRecord,
    bindings: Option<&[ConfigEntry]>,
    projects: Option<&[String]>,
    workspace: Option<&Path>,
) -> Option<PathBuf> {
    let key = fl_core::state::validate_slug(&area.area_key).ok()?;
    if let Some(path) = area.path.as_deref() {
        // Both records may store the same canonical path. A redirect must not make
        // two re-resolved copies of that path authorize an unrelated directory.
        let registered = anchored_registered_dir(Path::new(path))?;
        let trusted = match resolve_bound_project(bindings?, &key).ok()? {
            Some((root, _)) => root,
            None => catalog_ancestor_root(projects?, &key)?,
        };
        return (registered == trusted).then_some(trusted);
    }
    let expected = workspace?.join(".agents/projects").join(key);
    canonical_dir(&expected).filter(|root| root == &expected)
}

fn corresponding_project(
    root: &Path,
    registered: &GitProjectLayout,
    current: &GitProjectLayout,
) -> Option<PathBuf> {
    if registered.common_dir != current.common_dir {
        return None;
    }
    let suffix = root.strip_prefix(&registered.worktree_root).ok()?;
    let candidate = current.worktree_root.join(suffix);
    let resolved = canonical_dir(&candidate)?;
    // A corresponding subproject must exist at the same relative location. Do not
    // let a worktree symlink redirect it to a different project or repository.
    if resolved != candidate || !resolved.starts_with(&current.worktree_root) {
        return None;
    }
    let layout = resolve_git_project(&resolved).ok()??;
    (layout.common_dir == current.common_dir && layout.worktree_root == current.worktree_root)
        .then_some(resolved)
}

impl Context {
    pub(crate) fn resolve<S: Catalog + AgentRegistry>(
        store: &S,
        home: Option<&Path>,
        workspace: Option<&Path>,
        cwd: Option<&Path>,
        name: &str,
    ) -> Self {
        Self::resolve_with_snapshot(
            project_roots(store),
            ancestor_areas(store, name),
            home,
            workspace,
            cwd,
            name,
        )
    }

    pub(crate) fn resolve_with_snapshot(
        projects: ProjectRoots,
        ancestors: AncestorAreas,
        home: Option<&Path>,
        workspace: Option<&Path>,
        cwd: Option<&Path>,
        name: &str,
    ) -> Self {
        #[cfg(test)]
        if let Some(hook) = RESOLVE_HOOK.with_borrow_mut(Option::take) {
            hook();
        }
        let mut context = Self {
            workspace: workspace.and_then(canonical_dir),
            ..Self::default()
        };
        let explicit_workspace = context.workspace.is_some();
        let mut roots = Vec::new();
        let mut bound = false;
        let mut invalid_binding = false;
        let mut registered_roots_anchored = true;
        let mut binding_policies = Vec::new();
        let bindings = user_config_path(home).map_or_else(
            || Ok(Vec::new()),
            |config| read_config(&config).and_then(|doc| binding_config_entries(&doc, &config)),
        );
        match &bindings {
            Ok(entries) => {
                if let Err(error) = resolve_bound_project(entries, name) {
                    invalid_binding = true;
                    context.warnings.push(error);
                }
                for entry in entries
                    .iter()
                    .filter(|e| e.slug().is_some_and(|slug| slug.eq_ignore_ascii_case(name)))
                {
                    bound = true;
                    match entry.exact_cwd() {
                        Ok(policy) => binding_policies.push(policy),
                        Err(error) => {
                            invalid_binding = true;
                            context.warnings.push(error);
                        }
                    }
                    let path = Path::new(&entry.root);
                    if let Some(root) = registered_dir(path) {
                        registered_roots_anchored &= same_registered_path(path, &root);
                        roots.push(root);
                    } else {
                        invalid_binding = true;
                        context
                            .warnings
                            .push(format!("registered project root unavailable for {name}"));
                    }
                }
            }
            Err(_) => {
                // TOML errors can echo credentials or other private config contents.
                context.warnings.push(
                    "project bindings unavailable: could not read or parse project configuration"
                        .into(),
                );
                bound = true;
            }
        }
        // Config names are authoritative; catalog roots have only their directory name.
        if !bound {
            match &projects {
                Ok(projects) => {
                    for project in projects {
                        let path = Path::new(project.trim());
                        if path
                            .file_name()
                            .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(name))
                        {
                            bound = true;
                            if let Some(root) = registered_dir(path) {
                                registered_roots_anchored &= same_registered_path(path, &root);
                                roots.push(root);
                            } else {
                                registered_roots_anchored = false;
                                context.warnings.push(format!(
                                    "registered project root unavailable for {name}"
                                ));
                            }
                        }
                    }
                }
                Err(_) => {
                    bound = true;
                    context.warnings.push("project catalog unavailable".into());
                }
            }
        }
        if context.workspace.is_none() {
            // Registered roots establish provenance. An unrelated cwd must never supply
            // workspace instructions for a bound project, nor may first-match ordering
            // choose among conflicting workspaces.
            let mut workspaces = unique(
                roots
                    .iter()
                    .filter_map(|root| fl_core::find_workspace_root(root))
                    .filter_map(|root| canonical_dir(&root))
                    .collect(),
            );
            if workspaces.len() == 1 {
                context.workspace = workspaces.pop();
            } else if workspaces.len() > 1 {
                context.warnings.push(format!(
                    "ambiguous workspace roots for {name}; workspace guidance unavailable"
                ));
            } else if !bound {
                context.workspace = cwd
                    .and_then(fl_core::find_workspace_root)
                    .and_then(|root| canonical_dir(&root));
            }
        }
        if !bound && let Some(workspace) = &context.workspace {
            roots = matching_dirs(workspace, name);
        }
        binding_policies.sort();
        binding_policies.dedup();
        if binding_policies.len() > 1 {
            invalid_binding = true;
            context.warnings.push(format!(
                "conflicting cwd policies for {name}; project guidance unavailable"
            ));
        }
        let roots = unique(roots);
        // Virtual ancestry needs an explicit workspace or a unique registered root.
        // Every matching registration must still point to its original directory.
        let trusted_workspace = explicit_workspace
            || (bound && !invalid_binding && registered_roots_anchored && roots.len() == 1);
        if roots.len() > 1 {
            context.warnings.push(format!(
                "ambiguous project roots for {name}; project guidance unavailable"
            ));
        } else if !invalid_binding {
            context.project = roots.into_iter().next();
        }
        if let (Some(root), Some(cwd)) = (&context.project, cwd) {
            let registered = resolve_git_project(root);
            let current = resolve_git_project(cwd);
            match (registered, current) {
                (Ok(Some(registered)), Ok(Some(current))) => {
                    if let Some(selected) = corresponding_project(root, &registered, &current) {
                        context.project = Some(selected);
                    } else {
                        context.warnings.push(format!("cwd is outside project {name} or its corresponding project directory is unavailable; using registered project guidance"));
                    }
                }
                (Ok(None), Ok(None)) if canonical_dir(cwd).is_some_and(|p| p.starts_with(root)) => {}
                // A project umbrella may host its router and sibling repositories. Only
                // the canonical non-Git direct child of the established workspace is trusted.
                (Ok(_), Ok(None)) if canonical_dir(cwd).is_some_and(|cwd| {
                    context.workspace.as_ref().is_some_and(|workspace| {
                        cwd.parent() == Some(workspace.as_path()) && root.starts_with(&cwd)
                    })
                }) => {}
                _ => context.warnings.push(format!("cwd is outside project {name} or its repository identity is unavailable; using registered project guidance")),
            }
        }
        context.resolve_ancestor_instructions(
            ancestors,
            bindings.as_deref().ok(),
            projects.as_deref().ok(),
            trusted_workspace,
        );
        context
    }

    fn resolve_ancestor_instructions(
        &mut self,
        ancestors: AncestorAreas,
        bindings: Option<&[ConfigEntry]>,
        projects: Option<&[String]>,
        trusted_workspace: bool,
    ) {
        let Ok(areas) = ancestors else {
            self.warnings
                .push("ancestor guidance unavailable: could not resolve project hierarchy".into());
            return;
        };
        let workspace = self.workspace.as_deref().filter(|_| trusted_workspace);
        let mut details = 0;
        let mut warn = |detail: std::fmt::Arguments<'_>| {
            if details < MAX_ANCESTOR_WARNING_DETAILS {
                self.warnings.push(detail.to_string());
            } else if details == MAX_ANCESTOR_WARNING_DETAILS {
                self.warnings
                    .push("some ancestor guidance diagnostics were omitted".into());
            }
            details += 1;
        };
        for area in areas {
            let Some(root) = trusted_ancestor_root(&area, bindings, projects, workspace) else {
                warn(format_args!(
                    "ancestor guidance unavailable for {}: no trusted instruction root",
                    area.area_key
                ));
                continue;
            };
            for file in PROJECT_FILES {
                let Some(path) = regular_file(&root.join(file)) else {
                    continue;
                };
                let Some(path) = path.to_str().filter(|text| {
                    path.starts_with(&root) && !text.chars().any(|c| c.is_control() || c == '`')
                }) else {
                    warn(format_args!(
                        "ancestor {file} unavailable for {}: unsafe instruction path",
                        area.area_key
                    ));
                    continue;
                };
                let line = format!("Read `{path}`.\n");
                if self.ancestor_instructions.len() + line.len() > MAX_ANCESTOR_GUIDANCE_BYTES {
                    self.warnings.push(ANCESTOR_BUDGET_WARNING.into());
                    return;
                }
                self.ancestor_instructions.push_str(&line);
            }
        }
    }

    fn required(&mut self, path: Option<PathBuf>, label: &str) -> String {
        if let Some(path) = path.as_deref().and_then(regular_file) {
            return format!("Read `{}`.", path.display());
        }
        let warning = match path {
            Some(path) => format!("{label} not found: {}", path.display()),
            None => format!("{label} unavailable: root could not be established"),
        };
        self.warnings.push(warning.clone());
        format!("Missing guidance: {warning}. Continue with available guidance.")
    }
}

fn regular_file(path: &Path) -> Option<PathBuf> {
    path.canonicalize().ok().filter(|p| p.is_file())
}

#[cfg(test)]
pub(crate) fn render(
    context: Context,
    name: &str,
    project: &str,
    role: &str,
    guidance: RoleGuidance<'_>,
) -> HydrationPrompt {
    render_with_generation(context, name, project, role, guidance, None)
}

pub(crate) fn render_with_generation(
    mut context: Context,
    name: &str,
    project: &str,
    role: &str,
    guidance: RoleGuidance<'_>,
    generation: Option<&str>,
) -> HydrationPrompt {
    let residence = context
        .project
        .as_ref()
        .map(|p| format!("`{}`", p.display()))
        .unwrap_or_else(|| "the unresolved project context".into());
    let workspace = context.required(
        context
            .workspace
            .as_ref()
            .map(|p| p.join(".agents/AGENTS.md")),
        "workspace AGENTS.md",
    );
    let role_guidance = match guidance {
        RoleGuidance::StructuralCustom => {
            "Retain your custom role identity; it grants no structural authority.".into()
        }
        RoleGuidance::Catalog(template) => {
            let base = context
                .workspace
                .as_ref()
                .map(|p| format!("`{}`", p.display()))
                .unwrap_or_else(|| "unavailable (workspace root could not be established)".into());
            format!(
                "Catalog guidance workspace-relative base: {base}.\nApply your current catalog role guidance: {template}"
            )
        }
        RoleGuidance::File => match fl_core::agent::normalize_role_slug(role) {
            Err(_) => {
                let warning = format!("role file not found: invalid role slug {role:?}");
                context.warnings.push(warning.clone());
                format!("Missing guidance: {warning}. Continue with available guidance.")
            }
            Ok(normalized) => {
                let file_role = match normalized.as_str() {
                    "web-developer" | "mobile-developer" => "ui-developer".to_string(),
                    _ => normalized,
                };
                let mut candidates = Vec::new();
                if let Some(ws) = &context.workspace {
                    let roles = ws.join(".agents/roles");
                    let dirs = unique(matching_dirs(&roles, project));
                    if dirs.len() > 1 {
                        context.warnings.push(format!("ambiguous project role directories for {project}; using global role guidance"));
                    } else if let Some(dir) = dirs.first() {
                        candidates.push(dir.join(format!("{file_role}.md")));
                    } else {
                        candidates.push(roles.join(project).join(format!("{file_role}.md")));
                    }
                    candidates.push(roles.join(format!("{file_role}.md")));
                }
                if let Some(path) = candidates.iter().find_map(|p| regular_file(p)) {
                    format!("Read your role file(s): `{}`.", path.display())
                } else {
                    let locations = if candidates.is_empty() {
                        "workspace unavailable".into()
                    } else {
                        candidates
                            .iter()
                            .map(|p| p.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let warning = format!("role file not found: looked in {locations}");
                    context.warnings.push(warning.clone());
                    format!("Missing guidance: {warning}. Continue with available guidance.")
                }
            }
        },
    };
    let instructions = PROJECT_FILES
        .map(|file| {
            context.required(
                context.project.as_ref().map(|p| p.join(file)),
                &format!("project {file}"),
            )
        })
        .join("\n");
    let legacy = context.workspace.as_ref().and_then(|ws| {
        let dirs = unique(matching_dirs(&ws.join("Notes"), project));
        (dirs.len() == 1).then(|| regular_file(&dirs[0].join("STATE.md"))).flatten()
    }).map(|path| format!("Optional legacy reference: skim `{}`; FerroState wins wherever the two disagree. Do not require it.\n", path.display())).unwrap_or_default();
    let name_lower = name.to_ascii_lowercase();
    let register_env = match generation.map(str::trim).filter(|g| !g.is_empty()) {
        Some(g) => format!("AGENT_PERSONA={name_lower} AGENT_HYDRATION_GENERATION={g}"),
        None => format!("AGENT_PERSONA={name_lower}"),
    };
    let scope = crate::api::project_state_scope(project);
    let render_scopes = if scope == "workspace" {
        "--scope workspace".into()
    } else {
        format!("--scope workspace --scope {scope}")
    };
    let mut text = format!(
        "Take the name of {name} and take up residence in {residence} as the {role}.\n\n\
         This session has just been reset (`/clear`) for clean-slate context hygiene. Perform your root startup hydration now:\n\
         1. {workspace} Check the active roster with `fl agent roster`.\n\
         2. {role_guidance}\n\
         3. "
    );
    let ancestor_start = text.len();
    text.push_str(&format!(
        "{instructions}\n\
         4. Read your working state from FerroState, the primary state source: run `fl state render {render_scopes}` for the startup summary, `fl state handoff get --scope {scope} --key {name_lower}` for your own latest handoff (if it reports none, `fl state handoff get --scope {scope}` reads the shared `current` handoff), and `fl state search \"<query>\"` to look up anything specific.\n\
         {legacy}\
         5. Re-register your active session route so FerroWire and FerroDeck track this fresh session:\n\
         ```bash\n{register_env} fl wire register {name} --project {project} --role {role} --replace\n```\n\
         6. Check and acknowledge any pending FerroWire messages:\n\
         ```bash\nAGENT_PERSONA={name_lower} fl wire read --ack\n```\n\n\
         Identity summary: `{name}` | Co-author trailer: `Co-authored-by: {name} <{name_lower}@artificialhumanity.io>`"
    ));
    let budget = fl_host_proto::MAX_ARG_BYTES
        .saturating_sub(text.len())
        .min(MAX_ANCESTOR_GUIDANCE_BYTES)
        .saturating_sub(ANCESTOR_HEADING.len());
    let mut included = 0;
    for line in context.ancestor_instructions.split_inclusive('\n') {
        if included + line.len() > budget {
            break;
        }
        included += line.len();
    }
    let ancestor_range = (included != 0).then(|| {
        let section = format!(
            "{ANCESTOR_HEADING}{}",
            &context.ancestor_instructions[..included]
        );
        text.insert_str(ancestor_start, &section);
        ancestor_start..ancestor_start + section.len()
    });
    if included < context.ancestor_instructions.len()
        && !context
            .warnings
            .iter()
            .any(|warning| warning == ANCESTOR_BUDGET_WARNING)
    {
        context.warnings.push(ANCESTOR_BUDGET_WARNING.into());
    }
    HydrationPrompt {
        text,
        warnings: context.warnings,
        ancestor_range,
    }
}

pub(crate) fn log_warnings(persona: &str, session_id: &str, warnings: &[String]) {
    for warning in warnings {
        let line = format!("hydration warning persona={persona} session={session_id}: {warning}");
        eprintln!("{line}");
        #[cfg(test)]
        WARNING_LOG.with_borrow_mut(|lines| lines.push(line));
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static RESOLVE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static WARNING_LOG: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use fl_core::MemStore;
    use tempfile::TempDir;

    #[test]
    fn malformed_named_roots_block_catalog_and_duplicate_guidance() {
        let f = Fixture::new();
        let config = f.home.path().join(".config/fl/config.toml");
        f.store.add_project(f.project.to_str().unwrap()).unwrap();
        for malformed in ["", "root = 123\n"] {
            for valid_duplicate in [false, true] {
                let valid = if valid_duplicate {
                    format!(
                        "[[project]]\nname='logical-name'\nroot={:?}\n",
                        f.project.to_str().unwrap()
                    )
                } else {
                    String::new()
                };
                std::fs::write(
                    &config,
                    format!("{valid}[[project]]\nname='logical-name'\n{malformed}cwd='exact'\n"),
                )
                .unwrap();
                let context = f.context(&f.project);
                assert!(
                    context.project.is_none(),
                    "{malformed:?}, duplicate={valid_duplicate}"
                );
                assert!(
                    context
                        .warnings
                        .iter()
                        .any(|w| w.contains("registered project root unavailable"))
                );
            }
        }
    }

    #[test]
    fn conflicting_cwd_policies_do_not_select_project_guidance() {
        let f = Fixture::new();
        let config = f.home.path().join(".config/fl/config.toml");
        let root = f.project.to_str().unwrap();
        std::fs::write(config, format!("[[project]]\nname='logical-name'\nroot={root:?}\ncwd='exact'\n[[project]]\nname='logical-name'\nroot={root:?}\ncwd='workspace'\n")).unwrap();
        let context = f.context(&f.project);
        assert!(context.project.is_none());
        assert!(
            context
                .warnings
                .iter()
                .any(|warning| warning.contains("conflicting cwd"))
        );
    }

    struct Fixture {
        home: TempDir,
        workspace: PathBuf,
        project: PathBuf,
        store: MemStore,
    }

    impl Fixture {
        fn new() -> Self {
            let home = TempDir::new().unwrap();
            let workspace = home.path().join("workspace");
            let project = workspace.join("Actual-Checkout");
            std::fs::create_dir_all(project.join("src")).unwrap();
            std::fs::create_dir_all(workspace.join(".agents/roles")).unwrap();
            std::fs::create_dir_all(workspace.join("Notes")).unwrap();
            for file in ["AGENTS.md", "WORKFLOW.md", "PERSONA.md"] {
                std::fs::write(project.join(file), "project").unwrap();
            }
            std::fs::write(workspace.join(".agents/AGENTS.md"), "workspace").unwrap();
            std::fs::write(workspace.join(".agents/roles/assistant.md"), "global").unwrap();
            let fixture = Self {
                home,
                workspace: workspace.canonicalize().unwrap(),
                project: project.canonicalize().unwrap(),
                store: MemStore::default(),
            };
            fixture.bind(std::slice::from_ref(&fixture.project));
            fixture
        }
        fn bind(&self, roots: &[PathBuf]) {
            let config = self.home.path().join(".config/fl");
            std::fs::create_dir_all(&config).unwrap();
            let entries: String = roots
                .iter()
                .map(|root| {
                    format!(
                        "[[project]]\nname = 'logical-name'\nroot = {:?}\n",
                        root.to_str().unwrap()
                    )
                })
                .collect();
            std::fs::write(config.join("config.toml"), entries).unwrap();
        }
        fn context(&self, cwd: &Path) -> Context {
            Context::resolve(
                &self.store,
                Some(self.home.path()),
                None,
                Some(cwd),
                "logical-name",
            )
        }
        fn prompt(&self, cwd: &Path, role: &str, guidance: RoleGuidance<'_>) -> HydrationPrompt {
            render(self.context(cwd), "Ada", "logical-name", role, guidance)
        }
    }

    fn set_area(f: &Fixture, key: &str, root: Option<&Path>, parent: Option<&str>) {
        use fl_core::store::AgentRegistry;
        let mut area = fl_core::agent::AreaRecord::new(
            key,
            root.map(|path| path.to_str().unwrap().to_owned()),
            "test project",
            crate::stamp::now(),
            "owner",
        )
        .unwrap();
        area.parent = parent.map(str::to_owned);
        f.store.upsert_area(area).unwrap();
    }

    fn project_instructions(root: &Path) -> PathBuf {
        std::fs::create_dir_all(root).unwrap();
        let file = root.join("AGENTS.md");
        std::fs::write(&file, "private ancestor text").unwrap();
        file.canonicalize().unwrap()
    }

    #[test]
    fn logical_ancestors_are_required_in_root_to_project_order() {
        let f = Fixture::new();
        let external = f
            .home
            .path()
            .canonicalize()
            .unwrap()
            .join("outside-workspace");
        let parent = project_instructions(&external);
        let grandparent = project_instructions(&f.workspace.join(".agents/projects/kaggle"));
        let unlinked = project_instructions(&f.workspace);
        let config = f.home.path().join(".config/fl/config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            config,
            format!(
                "{text}[[project]]\nname='portfolio'\nroot={:?}\n",
                external.to_str().unwrap()
            ),
        )
        .unwrap();
        set_area(&f, "kaggle", None, None);
        set_area(&f, "portfolio", Some(&external), Some("kaggle"));
        set_area(&f, "logical-name", Some(&f.project), Some("portfolio"));

        let prompt = f.prompt(f.home.path(), "assistant", RoleGuidance::File);
        let positions = [grandparent, parent, f.project.join("AGENTS.md")].map(|file| {
            prompt
                .text
                .find(&format!("Read `{}`.", file.display()))
                .unwrap()
        });
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(
            !prompt
                .text
                .contains(&format!("Read `{}`.", unlinked.display()))
        );
        assert!(!prompt.text.contains("private ancestor text"));
    }

    #[test]
    fn deep_ancestor_guidance_is_ordered_trusted_and_bounded() {
        let f = Fixture::new();
        let root_guide = project_instructions(&f.workspace.join(".agents/projects/layer-000"));
        let unbound = f.home.path().canonicalize().unwrap().join("layer-004");
        let unbound_guide = project_instructions(&unbound);
        let near = f.home.path().canonicalize().unwrap().join("near-leaf");
        let near_guide = project_instructions(&near);
        let config = f.home.path().join(".config/fl/config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            format!("{text}[[project]]\nname='near-leaf'\nroot={near:?}\n"),
        )
        .unwrap();

        // Seed linked rows directly to exercise the reader independently of write limits.
        set_area(&f, "layer-000", None, None);
        for layer in 1..=130 {
            set_area(
                &f,
                &format!("layer-{layer:03}"),
                (layer == 4).then_some(unbound.as_path()),
                Some(&format!("layer-{:03}", layer - 1)),
            );
        }
        set_area(&f, "near-leaf", Some(&near), Some("layer-130"));
        set_area(&f, "logical-name", Some(&f.project), Some("near-leaf"));

        let ancestors = ancestor_areas(&f.store, "logical-name").unwrap();
        assert_eq!(ancestors.len(), 132);
        assert_eq!(ancestors.first().unwrap().area_key, "layer-000");
        assert_eq!(ancestors.last().unwrap().area_key, "near-leaf");

        let render = || f.prompt(&f.project, "assistant", RoleGuidance::File);
        let prompt = render();
        let positions = [&root_guide, &near_guide, &f.project.join("AGENTS.md")].map(|file| {
            prompt
                .text
                .find(&format!("Read `{}`.", file.display()))
                .unwrap()
        });
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(!prompt.text.contains(unbound_guide.to_str().unwrap()));
        assert!(!prompt.text.contains("private ancestor text"));
        assert_eq!(prompt.warnings.len(), 97);
        assert!(
            prompt
                .warnings
                .iter()
                .any(|warning| warning.contains("layer-004"))
        );
        assert_eq!(
            prompt.warnings.last().unwrap(),
            "some ancestor guidance diagnostics were omitted"
        );

        for invalid_parent in ["missing", "layer-001"] {
            set_area(&f, "layer-000", None, Some(invalid_parent));
            assert!(ancestor_areas(&f.store, "logical-name").is_err());
            let prompt = render();
            assert!(!prompt.text.contains(root_guide.to_str().unwrap()));
            assert!(!prompt.text.contains(near_guide.to_str().unwrap()));
            assert_eq!(
                prompt.warnings,
                ["ancestor guidance unavailable: could not resolve project hierarchy"],
            );
        }
    }

    #[test]
    fn unbound_or_ambiguous_ancestor_is_not_used() {
        let f = Fixture::new();
        let root = f.home.path().canonicalize().unwrap().join("Parent");
        let decoy = f.home.path().join("another/Parent");
        let parent = project_instructions(&root);
        project_instructions(&decoy);
        set_area(&f, "parent", Some(&root), None);
        set_area(&f, "logical-name", Some(&f.project), Some("parent"));

        let render = || f.prompt(&f.project, "assistant", RoleGuidance::File);
        let claimed = format!("Read `{}`.", parent.display());
        assert!(!render().text.contains(&claimed));
        f.store.add_project(root.to_str().unwrap()).unwrap();
        assert!(render().text.contains(&claimed));
        f.store.add_project(decoy.to_str().unwrap()).unwrap();
        assert!(!render().text.contains(&claimed));

        let config = f.home.path().join(".config/fl/config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            config,
            format!(
                "{text}[[project]]\nname='parent'\nroot={:?}\n",
                decoy.to_str().unwrap()
            ),
        )
        .unwrap();
        assert!(!render().text.contains(&claimed));
    }

    #[cfg(unix)]
    #[test]
    fn registered_ancestor_root_cannot_be_redirected_after_registration() {
        use std::os::unix::fs::symlink;

        let f = Fixture::new();
        let home = f.home.path().canonicalize().unwrap();
        let container = home.join("registered");
        let root = container.join("portfolio");
        let original = project_instructions(&root);
        let decoy = project_instructions(&home.join("unrelated/portfolio"));
        let config = f.home.path().join(".config/fl/config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            config,
            format!("{text}[[project]]\nname='portfolio'\nroot={root:?}\n"),
        )
        .unwrap();
        set_area(&f, "portfolio", Some(&root), None);
        set_area(&f, "logical-name", Some(&f.project), Some("portfolio"));
        let render = || f.prompt(&f.project, "assistant", RoleGuidance::File);
        assert!(render().text.contains(original.to_str().unwrap()));

        let unrelated = decoy.parent().unwrap();
        for (replaced, target) in [
            (root.as_path(), unrelated),
            (container.as_path(), unrelated.parent().unwrap()),
        ] {
            let held = replaced.with_extension("held");
            std::fs::rename(replaced, &held).unwrap();
            symlink(target, replaced).unwrap();
            let redirected = render();
            assert!(!redirected.text.contains(decoy.to_str().unwrap()));
            assert!(
                redirected
                    .warnings
                    .iter()
                    .any(|w| w.contains("no trusted instruction root"))
            );
            std::fs::remove_file(replaced).unwrap();
            std::fs::rename(held, replaced).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn extended_windows_spelling_preserves_only_the_same_root() {
        for (ordinary, extended, other) in [
            (
                r"C:\projects\parent",
                r"\\?\C:\projects\parent",
                r"\\?\C:\projects\decoy",
            ),
            (
                r"\\server\share\parent",
                r"\\?\UNC\server\share\parent",
                r"\\?\UNC\server\other\parent",
            ),
        ] {
            assert!(same_windows_path_spelling(
                Path::new(ordinary),
                Path::new(extended)
            ));
            assert!(!same_windows_path_spelling(
                Path::new(ordinary),
                Path::new(other)
            ));
        }
    }

    #[test]
    fn ancestor_guidance_preserves_a_near_limit_catalog_prompt() {
        let f = Fixture::new();
        let root = f.workspace.join(".agents/projects/portfolio");
        let first = project_instructions(&root);
        let second = root.join("WORKFLOW.md");
        std::fs::write(&second, "second ancestor instruction").unwrap();
        let render =
            |template: &str| f.prompt(&f.project, "custom-role", RoleGuidance::Catalog(template));
        let template_ceiling = fl_host_proto::MAX_ARG_BYTES - render("").text.len();
        let no_room = "x".repeat(template_ceiling - 1);
        let one_line_room = "x".repeat(
            template_ceiling
                - ANCESTOR_HEADING.len()
                - format!("Read `{}`.\n", first.display()).len(),
        );
        let flat = render(&no_room);
        let flat_for_windows = render(&one_line_room);
        set_area(&f, "portfolio", None, None);
        set_area(&f, "logical-name", Some(&f.project), Some("portfolio"));

        let full_role = render(&no_room);
        assert!(
            flat.text == full_role.text,
            "ancestor guidance displaced the original prompt"
        );
        let mut partial = render(&one_line_room);
        assert_eq!(partial.text.len(), fl_host_proto::MAX_ARG_BYTES);
        assert!(partial.text.contains(first.to_str().unwrap()));
        assert!(!partial.text.contains(second.to_str().unwrap()));

        let mut argv = vec![
            "vendor".into(),
            "--flag".into(),
            "x".repeat((partial.text.len() - flat_for_windows.text.len()) / 2),
            partial.text.clone(),
        ];
        assert!(fl_host_proto::windows_command_line(&argv).is_err());
        assert!(partial.fit_launch_argv(&mut argv, true));
        assert!(fl_host_proto::windows_command_line(&argv).is_ok());
        assert!(partial.text == flat_for_windows.text);
        assert!(argv.last().unwrap() == &flat_for_windows.text);
        assert!(!partial.has_ancestor_instructions());
    }

    #[test]
    fn broken_ancestor_chain_does_not_use_partial_guidance() {
        let f = Fixture::new();
        let parent = project_instructions(&f.workspace.join(".agents/projects/portfolio"));
        set_area(&f, "logical-name", Some(&f.project), Some("portfolio"));
        for invalid_parent in ["missing", "logical-name"] {
            set_area(&f, "portfolio", None, Some(invalid_parent));
            let prompt = f.prompt(&f.project, "assistant", RoleGuidance::File);
            assert!(!prompt.text.contains(parent.to_str().unwrap()));
            assert!(
                prompt
                    .warnings
                    .iter()
                    .any(|w| w.contains("ancestor guidance unavailable"))
            );
        }
    }

    #[test]
    fn unbound_cwd_cannot_supply_virtual_ancestor_guidance() {
        let f = Fixture::new();
        f.bind(&[]);
        let foreign = f.home.path().join("foreign");
        std::fs::create_dir_all(foreign.join("Notes")).unwrap();
        let spoofed = project_instructions(&foreign.join(".agents/projects/portfolio"));
        set_area(&f, "portfolio", None, None);
        set_area(&f, "logical-name", None, Some("portfolio"));
        let prompt = f.prompt(&foreign, "assistant", RoleGuidance::File);
        assert!(!prompt.text.contains(spoofed.to_str().unwrap()));
    }

    #[cfg(unix)]
    #[test]
    fn redirected_child_cannot_establish_virtual_ancestor_workspace() {
        use std::os::unix::fs::symlink;

        for catalog in [false, true] {
            let f = Fixture::new();
            let child = f.workspace.join("logical-name");
            std::fs::create_dir(&child).unwrap();
            if catalog {
                f.bind(&[]);
                f.store.add_project(child.to_str().unwrap()).unwrap();
            } else {
                f.bind(std::slice::from_ref(&child));
            }
            let original = project_instructions(&f.workspace.join(".agents/projects/portfolio"));
            set_area(&f, "portfolio", None, None);
            set_area(&f, "logical-name", Some(&child), Some("portfolio"));
            let render = || f.prompt(f.home.path(), "assistant", RoleGuidance::File);
            assert!(render().text.contains(original.to_str().unwrap()));

            let unrelated = f.workspace.with_file_name("unrelated");
            std::fs::create_dir_all(unrelated.join("Notes")).unwrap();
            let spoofed = project_instructions(&unrelated.join(".agents/projects/portfolio"));
            let target = unrelated.join("logical-name");
            std::fs::rename(&child, &target).unwrap();
            symlink(&target, &child).unwrap();

            assert!(!render().text.contains(spoofed.to_str().unwrap()));
            // A second registration of the real directory must not hide the redirect.
            if catalog {
                f.store.add_project(target.to_str().unwrap()).unwrap();
            } else {
                f.bind(&[child, target]);
            }
            assert!(!render().text.contains(spoofed.to_str().unwrap()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn ancestor_files_and_virtual_roots_cannot_escape() {
        use std::os::unix::fs::symlink;
        let f = Fixture::new();
        let outside = project_instructions(&f.home.path().join("elsewhere"));
        let parent = f.workspace.join(".agents/projects/portfolio");
        std::fs::create_dir_all(&parent).unwrap();
        set_area(&f, "logical-name", Some(&f.project), Some("portfolio"));
        set_area(&f, "portfolio", None, None);

        symlink(&outside, parent.join("AGENTS.md")).unwrap();
        let prompt = f.prompt(&f.project, "assistant", RoleGuidance::File);
        assert!(!prompt.text.contains(outside.to_str().unwrap()));
        assert!(
            !prompt
                .text
                .contains(parent.join("AGENTS.md").to_str().unwrap())
        );

        std::fs::remove_file(parent.join("AGENTS.md")).unwrap();
        std::fs::remove_dir(&parent).unwrap();
        symlink(outside.parent().unwrap(), &parent).unwrap();
        let prompt = f.prompt(&f.project, "assistant", RoleGuidance::File);
        assert!(!prompt.text.contains(outside.to_str().unwrap()));
    }

    #[test]
    fn nested_exact_binding_uses_project_guidance_and_project_key_role() {
        let f = Fixture::new();
        let root = f.workspace.join("Kaggle/Competition");
        let role = f.workspace.join(".agents/roles/logical-name/assistant.md");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(role.parent().unwrap()).unwrap();
        std::fs::write(&role, "project specific").unwrap();
        for name in ["AGENTS.md", "WORKFLOW.md", "PERSONA.md"] {
            std::fs::write(root.join(name), "nested").unwrap();
        }
        f.bind(std::slice::from_ref(&root));
        let config = f.home.path().join(".config/fl/config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(config, format!("{text}cwd='exact'\n")).unwrap();
        for cwd in [&root, f.home.path()] {
            let prompt = f.prompt(cwd, "assistant", RoleGuidance::File);
            assert!(
                prompt
                    .text
                    .contains(&format!("`{}`", root.join("AGENTS.md").display())),
                "{}",
                prompt.text
            );
            assert!(
                prompt.text.contains(&format!("`{}`", role.display())),
                "{}",
                prompt.text
            );
        }
    }

    #[test]
    fn hydration_non_git_registered_subdirectory_uses_exact_binding_and_workspace() {
        let f = Fixture::new();
        let result = f.prompt(&f.project.join("src"), "assistant", RoleGuidance::File);
        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        for path in [
            f.project.join("AGENTS.md"),
            f.workspace.join(".agents/AGENTS.md"),
            f.workspace.join(".agents/roles/assistant.md"),
        ] {
            assert!(
                result.text.contains(&format!("`{}`", path.display())),
                "{}",
                result.text
            );
        }
        assert!(result.text.contains("--project logical-name"));
        assert!(result.text.contains("--scope project:logical-name"));
        assert!(!result.text.contains("STATE.md"));
    }

    #[test]
    fn hydration_sonora_umbrella_accepts_only_the_non_git_workspace_child() {
        let f = Fixture::new();
        let umbrella = f.workspace.join("Sonora");
        let root = umbrella.join("github");
        let non_git_sibling = umbrella.join("notes");
        let git_sibling = umbrella.join("website");
        let unrelated = f.workspace.join("unrelated");
        for dir in [
            root.join(".git"),
            non_git_sibling.clone(),
            git_sibling.join(".git"),
            unrelated.clone(),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        for file in ["AGENTS.md", "WORKFLOW.md", "PERSONA.md"] {
            std::fs::write(root.join(file), "registered guidance").unwrap();
        }
        f.bind(std::slice::from_ref(&root));
        let result = f.prompt(&umbrella, "assistant", RoleGuidance::File);
        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        assert!(
            result
                .text
                .contains(&format!("`{}`", root.join("AGENTS.md").display()))
        );
        for cwd in [
            &f.workspace,
            f.home.path(),
            &non_git_sibling,
            &git_sibling,
            &unrelated,
        ] {
            let context = f.context(cwd);
            assert_eq!(context.project.as_ref(), Some(&root));
            assert!(
                context
                    .warnings
                    .iter()
                    .any(|w| w.contains("cwd is outside project")),
                "{cwd:?}"
            );
        }
        std::fs::write(umbrella.join(".git"), "gitdir: missing").unwrap();
        assert!(!f.context(&umbrella).warnings.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn hydration_sonora_symlinks_cannot_widen_workspace_containment() {
        let f = Fixture::new();
        let external = f.home.path().join("external");
        let root = external.join("github");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let umbrella_link = f.workspace.join("Sonora");
        std::os::unix::fs::symlink(&external, &umbrella_link).unwrap();
        f.bind(&[umbrella_link.join("github")]);
        let context = Context::resolve(
            &f.store,
            Some(f.home.path()),
            Some(&f.workspace),
            Some(&umbrella_link),
            "logical-name",
        );
        assert_eq!(context.project.as_ref(), Some(&root));
        assert!(!context.warnings.is_empty());
        let real_umbrella = f.workspace.join("Real");
        std::fs::create_dir(&real_umbrella).unwrap();
        std::os::unix::fs::symlink(&root, real_umbrella.join("github")).unwrap();
        f.bind(&[real_umbrella.join("github")]);
        assert!(!f.context(&real_umbrella).warnings.is_empty());
    }

    #[test]
    fn hydration_without_workspace_never_accepts_filesystem_root() {
        let f = Fixture::new();
        let root = f.home.path().join("standalone");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        f.bind(std::slice::from_ref(&root));
        let cwd = root.ancestors().last().unwrap();
        let context = f.context(cwd);
        assert!(context.workspace.is_none());
        assert!(
            context
                .warnings
                .iter()
                .any(|w| w.contains("cwd is outside project"))
        );
    }

    fn subproject_fixture() -> (Fixture, PathBuf, PathBuf) {
        let f = Fixture::new();
        let repo = f.project.parent().unwrap().to_path_buf();
        std::fs::create_dir(repo.join(".git")).unwrap();
        let worktree = f.home.path().join("linked");
        let gitdir = repo.join(".git/worktrees/linked");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::create_dir(&worktree).unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}", gitdir.display()),
        )
        .unwrap();
        std::fs::write(gitdir.join("commondir"), "../..").unwrap();
        let subproject = worktree.join("Actual-Checkout");
        std::fs::create_dir(&subproject).unwrap();
        for file in ["AGENTS.md", "WORKFLOW.md", "PERSONA.md"] {
            std::fs::write(subproject.join(file), "worktree subproject").unwrap();
        }
        (f, worktree, subproject)
    }

    #[test]
    fn hydration_subproject_selects_only_corresponding_same_repository_guidance() {
        let (f, worktree, subproject) = subproject_fixture();
        let sibling = worktree.join("sibling");
        std::fs::create_dir(&sibling).unwrap();
        for (cwd, expected) in [
            (&sibling, &subproject),
            (&f.project, &f.project),
            (&worktree, &subproject),
            (&subproject, &subproject),
        ] {
            let context = f.context(cwd);
            assert_eq!(context.project.as_ref(), Some(expected));
            assert!(context.warnings.is_empty(), "{:?}", context.warnings);
        }
        std::fs::remove_dir_all(&subproject).unwrap();
        let context = f.context(&worktree);
        assert_eq!(context.project.as_ref(), Some(&f.project));
        assert!(!context.warnings.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn hydration_subproject_rejects_symlink_escape_and_nested_foreign_repository() {
        let (f, worktree, subproject) = subproject_fixture();
        let foreign = f.home.path().join("foreign");
        std::fs::create_dir_all(foreign.join(".git")).unwrap();
        std::fs::write(foreign.join("AGENTS.md"), "foreign").unwrap();
        std::fs::remove_dir_all(&subproject).unwrap();
        std::os::unix::fs::symlink(&foreign, &subproject).unwrap();
        for cwd in [&worktree, &foreign] {
            let context = f.context(cwd);
            assert_eq!(context.project.as_ref(), Some(&f.project));
            assert!(!context.warnings.is_empty());
        }
        std::fs::remove_file(&subproject).unwrap();
        std::fs::create_dir_all(subproject.join(".git")).unwrap();
        let context = f.context(&worktree);
        assert_eq!(context.project.as_ref(), Some(&f.project));
        assert!(!context.warnings.is_empty());
    }

    #[test]
    fn hydration_foreign_same_name_and_malformed_git_never_override_registered_guidance() {
        let f = Fixture::new();
        std::fs::create_dir(f.project.join(".git")).unwrap();
        let foreign = f.home.path().join("foreign/Actual-Checkout");
        std::fs::create_dir_all(foreign.join(".git")).unwrap();
        std::fs::write(foreign.join("AGENTS.md"), "foreign").unwrap();
        let malformed = f.home.path().join("malformed");
        std::fs::create_dir(&malformed).unwrap();
        std::fs::write(malformed.join(".git"), "gitdir: missing").unwrap();
        for cwd in [&foreign, &malformed] {
            let result = f.prompt(cwd, "assistant", RoleGuidance::File);
            assert!(
                result
                    .text
                    .contains(&format!("Read `{}`", f.project.join("AGENTS.md").display()))
            );
            assert!(
                !result
                    .text
                    .contains(&format!("Read `{}`", cwd.join("AGENTS.md").display()))
            );
            assert!(
                result
                    .warnings
                    .iter()
                    .any(|w| w.contains("cwd is outside project logical-name"))
            );
        }
    }

    #[test]
    fn hydration_ambiguous_bindings_do_not_choose_project_or_workspace() {
        let f = Fixture::new();
        let other_workspace = f.home.path().join("other");
        let other = other_workspace.join("Actual-Checkout");
        std::fs::create_dir_all(other_workspace.join("Notes")).unwrap();
        std::fs::create_dir(&other).unwrap();
        f.bind(&[f.project.clone(), other]);
        let context = f.context(f.home.path());
        assert!(context.project.is_none());
        assert!(
            context.workspace.is_none(),
            "ambiguous bindings must not choose the first workspace"
        );
        assert!(
            context
                .warnings
                .iter()
                .any(|w| w.contains("ambiguous project roots"))
        );
    }

    #[test]
    fn hydration_known_root_never_borrows_foreign_cwd_workspace() {
        let f = Fixture::new();
        let standalone = f.home.path().join("standalone");
        std::fs::create_dir(&standalone).unwrap();
        f.bind(std::slice::from_ref(&standalone));
        let context = f.context(&f.project);
        assert_eq!(context.project, Some(standalone.canonicalize().unwrap()));
        assert!(
            context.workspace.is_none(),
            "unrelated cwd must not supply workspace guidance"
        );
    }

    #[test]
    fn hydration_duplicate_bindings_deduplicate_and_catalog_fallback_is_case_aware() {
        let f = Fixture::new();
        f.bind(&[f.project.clone(), f.project.clone()]);
        assert!(
            f.prompt(&f.project, "assistant", RoleGuidance::File)
                .warnings
                .is_empty()
        );
        f.bind(&[]);
        f.store.add_project(f.project.to_str().unwrap()).unwrap();
        let context = Context::resolve(
            &f.store,
            Some(f.home.path()),
            None,
            Some(&f.project),
            "actual-checkout",
        );
        assert_eq!(context.project, Some(f.project));
    }

    #[test]
    fn hydration_relative_binding_never_resolves_against_the_hub_process_cwd() {
        let f = Fixture::new();
        f.bind(&[PathBuf::from(".")]);
        let context = f.context(&f.project);
        assert!(
            context.project.is_none(),
            "relative configuration must not authorize the hub checkout"
        );
        assert!(
            context
                .warnings
                .iter()
                .any(|w| w.contains("registered project root unavailable"))
        );
    }

    #[test]
    fn hydration_ambiguous_catalog_and_role_directories_fall_back_without_guessing() {
        let f = Fixture::new();
        f.bind(&[]);
        let other = f.home.path().join("other/Actual-Checkout");
        std::fs::create_dir_all(&other).unwrap();
        for root in [&f.project, &other] {
            f.store.add_project(root.to_str().unwrap()).unwrap();
        }
        let context = Context::resolve(
            &f.store,
            Some(f.home.path()),
            Some(&f.workspace),
            Some(&f.project),
            "actual-checkout",
        );
        assert!(context.project.is_none());
        assert!(
            context
                .warnings
                .iter()
                .any(|w| w.contains("ambiguous project roots"))
        );
        let roles = f.workspace.join(".agents/roles");
        for name in ["Logical-Name", "LOGICAL-NAME"] {
            std::fs::create_dir_all(roles.join(name)).unwrap();
            std::fs::write(roles.join(name).join("assistant.md"), "ambiguous").unwrap();
        }
        // On case-insensitive filesystems these names are the same directory.
        if unique(matching_dirs(&roles, "logical-name")).len() != 2 {
            return;
        }
        f.bind(std::slice::from_ref(&f.project));
        let result = f.prompt(&f.project, "assistant", RoleGuidance::File);
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("ambiguous project role directories"))
        );
        assert!(result.text.contains(&format!(
            "Read your role file(s): `{}`",
            roles.join("assistant.md").display()
        )));
    }

    #[test]
    fn hydration_missing_binding_and_parse_errors_do_not_guess_roots_or_echo_contents() {
        let f = Fixture::new();
        f.bind(&[f.home.path().join("absent")]);
        assert!(f.context(&f.project).project.is_none());
        std::fs::write(
            f.home.path().join(".config/fl/config.toml"),
            "secret = 'PRIVATE_TOKEN\n",
        )
        .unwrap();
        let result = f.prompt(&f.project, "assistant", RoleGuidance::File);
        assert!(!result.text.contains("PRIVATE_TOKEN"));
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("could not read or parse"))
        );
        assert!(result.text.contains("project AGENTS.md unavailable"));
    }

    #[test]
    fn hydration_project_role_precedes_global_and_optional_state_is_present_only_when_found() {
        let f = Fixture::new();
        let role = f.workspace.join(".agents/roles/Logical-Name/assistant.md");
        std::fs::create_dir_all(role.parent().unwrap()).unwrap();
        std::fs::write(&role, "specific").unwrap();
        let state = f.workspace.join("Notes/Logical-Name/STATE.md");
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        std::fs::write(&state, "legacy").unwrap();
        let result = f.prompt(&f.project, "assistant", RoleGuidance::File);
        assert!(result.warnings.is_empty());
        assert!(
            result
                .text
                .contains(&format!("Read your role file(s): `{}`", role.display()))
        );
        assert!(
            !result.text.contains(
                &f.workspace
                    .join(".agents/roles/assistant.md")
                    .display()
                    .to_string()
            )
        );
        assert!(result.text.contains(&format!(
            "Optional legacy reference: skim `{}`",
            state.display()
        )));
        assert!(
            result.text.find("fl state render").unwrap() < result.text.find("STATE.md").unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn hydration_role_symlink_resolves_without_a_journalist_alias() {
        let f = Fixture::new();
        let source = f.workspace.join(".agents/roles/scribe.md");
        std::fs::write(&source, "scribe").unwrap();
        let role = f.workspace.join(".agents/roles/journalist.md");
        std::os::unix::fs::symlink("scribe.md", &role).unwrap();
        let result = f.prompt(&f.project, "journalist", RoleGuidance::File);
        assert!(result.warnings.is_empty());
        assert!(
            result
                .text
                .contains(&format!("Read your role file(s): `{}`", source.display()))
        );
        std::fs::remove_file(role).unwrap();
        let missing = f.prompt(&f.project, "journalist", RoleGuidance::File);
        assert!(
            missing
                .warnings
                .iter()
                .any(|w| w.contains("role file not found"))
        );
        assert!(!missing.text.contains(&source.display().to_string()));
    }

    #[test]
    fn hydration_catalog_text_is_unchanged_and_structural_custom_never_gets_builtin_file() {
        let f = Fixture::new();
        let authored = "Read `.agents/roles/assistant.md`.\nKeep this text exactly.";
        let result = f.prompt(&f.project, "council-chair", RoleGuidance::Catalog(authored));
        assert!(result.warnings.is_empty());
        assert!(result.text.contains(authored));
        assert!(result.text.contains(&format!(
            "Catalog guidance workspace-relative base: `{}`",
            f.workspace.display()
        )));
        assert!(!result.text.contains("council-chair.md"));
        let result = f.prompt(
            &f.project,
            "custom:assistant",
            RoleGuidance::StructuralCustom,
        );
        assert!(!result.text.contains("roles/assistant.md"));
        assert!(result.text.contains("grants no structural authority"));
    }

    #[test]
    fn hydration_missing_files_are_explicit_without_legacy_warning_or_read_instruction() {
        let f = Fixture::new();
        for file in [
            f.project.join("PERSONA.md"),
            f.workspace.join(".agents/AGENTS.md"),
            f.workspace.join(".agents/roles/assistant.md"),
        ] {
            std::fs::remove_file(file).unwrap();
        }
        let result = f.prompt(&f.project, "assistant", RoleGuidance::File);
        assert_eq!(result.warnings.len(), 3);
        assert!(
            result
                .text
                .contains("Missing guidance: project PERSONA.md not found")
        );
        assert!(
            result
                .text
                .contains("Missing guidance: workspace AGENTS.md not found")
        );
        assert!(
            result
                .text
                .contains("Missing guidance: role file not found")
        );
        assert!(!result.text.contains("STATE.md"));
        assert!(!result.text.contains(&format!(
            "Read `{}`",
            f.project.join("PERSONA.md").display()
        )));
    }

    #[test]
    fn hydration_no_known_root_never_guesses_parent_as_workspace() {
        let home = TempDir::new().unwrap();
        let child = home.path().join("child");
        std::fs::create_dir(&child).unwrap();
        let context = Context::resolve(
            &MemStore::default(),
            Some(home.path()),
            None,
            Some(&child),
            "child",
        );
        assert!(context.workspace.is_none());
        assert!(context.project.is_none());
    }

    #[test]
    fn hydration_lab_manager_wire_slug_resolves_lab_manager_role_file() {
        let f = Fixture::new();
        let role_file = f.workspace.join(".agents/roles/lab-manager.md");
        std::fs::write(&role_file, "lab manager").unwrap();
        let result = f.prompt(&f.project, "lab_manager", RoleGuidance::File);
        assert!(
            result.text.contains(&format!(
                "Read your role file(s): `{}`",
                role_file.display()
            )),
            "{}",
            result.text
        );
        assert!(
            !result
                .warnings
                .iter()
                .any(|w| w.contains("role file not found")),
            "{:?}",
            result.warnings
        );
    }

    #[test]
    fn hydration_role_slugs_resolve_canonical_role_files() {
        let f = Fixture::new();
        for canonical in [
            "director",
            "lead",
            "strategist",
            "ui-developer",
            "system-developer",
            "data-engineer",
            "tester",
            "journalist",
            "lab-manager",
        ] {
            std::fs::write(
                f.workspace.join(format!(".agents/roles/{canonical}.md")),
                "role",
            )
            .unwrap();
        }
        // `assistant.md` is created by the fixture.
        for (role, canonical) in [
            ("director", "director"),
            ("lead", "lead"),
            ("assistant", "assistant"),
            ("strategist", "strategist"),
            ("ui-developer", "ui-developer"),
            ("web-developer", "ui-developer"),
            ("mobile-developer", "ui-developer"),
            ("Web-Developer", "ui-developer"),
            ("MOBILE-DEVELOPER", "ui-developer"),
            ("system-developer", "system-developer"),
            ("data-engineer", "data-engineer"),
            ("tester", "tester"),
            ("journalist", "journalist"),
            ("lab_manager", "lab-manager"),
            ("lab-manager", "lab-manager"),
        ] {
            let expected = f.workspace.join(format!(".agents/roles/{canonical}.md"));
            let result = f.prompt(&f.project, role, RoleGuidance::File);
            assert!(
                result
                    .text
                    .contains(&format!("Read your role file(s): `{}`", expected.display())),
                "role {role} should resolve {canonical}.md, got: {}",
                result.text
            );
            assert!(
                !result
                    .warnings
                    .iter()
                    .any(|w| w.contains("role file not found")),
                "role {role} warnings: {:?}",
                result.warnings
            );
        }
    }

    #[test]
    fn hydration_invalid_role_slug_is_missing_guidance_without_raw_fallback() {
        let f = Fixture::new();
        let raw_file = f.workspace.join(".agents/roles/BAD ROLE!.md");
        std::fs::write(&raw_file, "raw").unwrap();
        let result = f.prompt(&f.project, "BAD ROLE!", RoleGuidance::File);
        assert!(
            result
                .text
                .contains("Missing guidance: role file not found: invalid role slug"),
            "{}",
            result.text
        );
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w.contains("invalid role slug")),
            "{:?}",
            result.warnings
        );
        assert!(
            !result
                .text
                .contains(&format!("Read your role file(s): `{}`", raw_file.display()))
        );
    }

    #[test]
    fn hydration_ui_roles_share_existing_file_without_changing_identity() {
        let f = Fixture::new();
        let role_file = f.workspace.join(".agents/roles/ui-developer.md");
        std::fs::write(&role_file, "UI").unwrap();
        for role in ["web-developer", "mobile-developer", "ui-developer"] {
            let result = f.prompt(&f.project, role, RoleGuidance::File);
            assert!(result.text.contains(&format!(
                "Read your role file(s): `{}`",
                role_file.display()
            )));
            assert!(result.text.contains(&format!("--role {role} --replace")));
        }
    }
}
