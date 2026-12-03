//! Ratchet the native vendor literals kept in FerroLoop while adapters move to FerroHost.
//!
//! The baseline counts recognized occurrences per source path, family and decoded value.
//! When adapter work removes an occurrence, trim its baseline count or delete the row.
//! The scanner traces relative Rust include paths already in the source set. It does not
//! expand macros, resolve Cargo feature values or recognize constructed strings.
//! Conditions inside opaque macro inputs are not evaluated.
use proc_macro2::{Span, TokenStream, TokenTree};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use syn::{Attribute, Lit, Meta, Token, ext::IdentExt, punctuated::Punctuated, visit::Visit};

const BASELINE: &str = include_str!("vendor_literals.tsv");
const VENDORS: &[&str] = &[
    "agy",
    "antigravity",
    "claude",
    "claude code",
    "claude-code",
    "codex",
    "gemini",
    "gemini api",
    "gemini-api",
    "grok",
    "grok build",
    "grok-build",
    "lemonade",
    "muse",
    "ollama",
    "openai codex",
];
const NATIVE_HOMES: &[&str] = &[
    ".antigravity",
    ".claude",
    ".codex",
    ".gemini",
    ".grok",
    ".lemonade",
    ".muse",
    ".ollama",
];
const ENV_PREFIXES: &[&str] = &[
    "AGY_",
    "ANTHROPIC_",
    "ANTIGRAVITY_",
    "CLAUDE_",
    "CODEX_",
    "GEMINI_",
    "GROK_",
    "LEMONADE_",
    "MUSE_",
    "OLLAMA_",
    "OPENAI_",
    "XAI_",
];

fn family(value: &str) -> Option<&'static str> {
    if VENDORS.contains(&value.to_ascii_lowercase().as_str()) {
        Some("vendor")
    } else if value
        .split(['/', '\\'])
        .any(|component| NATIVE_HOMES.contains(&component))
    {
        Some("home")
    } else if ENV_PREFIXES.iter().any(|prefix| {
        value.strip_prefix(prefix).is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
        })
    }) {
        Some("env")
    } else {
        None
    }
}

/// Evaluate cfg predicates against a known test flag, keeping unrelated values unknown.
fn cfg_value(meta: &Meta, testing: bool) -> Option<bool> {
    if meta.path().is_ident("test") {
        return Some(testing);
    }
    let Meta::List(list) = meta else { return None };
    let arguments = list
        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .ok()?;
    if list.path.is_ident("not") && arguments.len() == 1 {
        return cfg_value(arguments.first()?, testing).map(|value| !value);
    }
    let disjunction = list.path.is_ident("any");
    if !disjunction && !list.path.is_ident("all") {
        return None;
    }
    let mut result = Some(!disjunction);
    for argument in &arguments {
        match cfg_value(argument, testing) {
            Some(value) if value == disjunction => return Some(value),
            None => result = None,
            _ => {}
        }
    }
    result
}

fn disabled_by_cfg(attributes: &[Attribute], testing: bool) -> bool {
    attributes.iter().any(|attribute| {
        attribute.path().is_ident("cfg")
            && attribute
                .parse_args::<Meta>()
                .is_ok_and(|predicate| cfg_value(&predicate, testing) == Some(false))
    })
}

fn test_only(attributes: &[Attribute]) -> bool {
    attributes.iter().any(|attribute| {
        let path = attribute.path();
        path.is_ident("test")
            || (path.segments.len() == 2
                && path.segments[0].ident == "tokio"
                && path.segments[1].ident == "test")
    }) || disabled_by_cfg(attributes, false)
}

fn item_attributes(item: &syn::Item) -> &[Attribute] {
    match item {
        syn::Item::Const(node) => &node.attrs,
        syn::Item::Enum(node) => &node.attrs,
        syn::Item::ExternCrate(node) => &node.attrs,
        syn::Item::Fn(node) => &node.attrs,
        syn::Item::ForeignMod(node) => &node.attrs,
        syn::Item::Impl(node) => &node.attrs,
        syn::Item::Macro(node) => &node.attrs,
        syn::Item::Mod(node) => &node.attrs,
        syn::Item::Static(node) => &node.attrs,
        syn::Item::Struct(node) => &node.attrs,
        syn::Item::Trait(node) => &node.attrs,
        syn::Item::TraitAlias(node) => &node.attrs,
        syn::Item::Type(node) => &node.attrs,
        syn::Item::Union(node) => &node.attrs,
        syn::Item::Use(node) => &node.attrs,
        _ => &[],
    }
}

/// Collect possible path overrides and return whether one is active in every configuration.
fn collect_path_overrides(attribute: &Meta, testing: bool, paths: &mut Vec<String>) -> bool {
    match attribute {
        Meta::NameValue(meta) if meta.path.is_ident("path") => {
            if let syn::Expr::Lit(expression) = &meta.value
                && let Lit::Str(path) = &expression.lit
            {
                paths.push(path.value());
                return true;
            }
            false
        }
        Meta::List(list) if list.path.is_ident("cfg_attr") => {
            let Ok(arguments) =
                list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            else {
                return false;
            };
            let mut arguments = arguments.iter();
            let Some(predicate) = arguments.next() else {
                return false;
            };
            let condition = cfg_value(predicate, testing);
            if condition == Some(false) {
                return false;
            }
            let mut definite = false;
            for attribute in arguments {
                definite |= collect_path_overrides(attribute, testing, paths);
            }
            condition == Some(true) && definite
        }
        _ => false,
    }
}

fn module_paths_for_cfg(
    module: &syn::ItemMod,
    default_dir: &Path,
    explicit_dir: &Path,
    testing: bool,
) -> BTreeSet<PathBuf> {
    let mut overrides = Vec::new();
    let mut definite = false;
    for attribute in &module.attrs {
        definite |= collect_path_overrides(&attribute.meta, testing, &mut overrides);
    }
    let mut paths: Vec<_> = overrides
        .into_iter()
        .map(|path| explicit_dir.join(path))
        .collect();
    if !definite {
        let name = module.ident.unraw().to_string();
        paths.push(default_dir.join(format!("{name}.rs")));
        paths.push(default_dir.join(name).join("mod.rs"));
    }
    paths.iter().filter_map(|path| normalize(path)).collect()
}

fn normalize(path: &Path) -> Option<PathBuf> {
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => result.push(name),
            Component::CurDir => {}
            Component::ParentDir if result.pop() => {}
            _ => return None,
        }
    }
    Some(result)
}

#[derive(Debug, Default)]
struct Scan {
    literals: BTreeMap<(&'static str, String), Vec<usize>>,
    references: Vec<(PathBuf, bool)>,
    source_dir: PathBuf,
    module_dir: PathBuf,
    explicit_dir: PathBuf,
    skipped: bool,
    testing_disabled: bool,
}

impl Scan {
    fn literal(&mut self, value: String, span: Span) {
        if !self.skipped
            && let Some(family) = family(&value)
        {
            self.literals
                .entry((family, value))
                .or_default()
                .push(span.start().line);
        }
    }

    fn tokens(&mut self, tokens: TokenStream) {
        for token in tokens {
            match token {
                TokenTree::Group(group) => self.tokens(group.stream()),
                TokenTree::Literal(token) => match syn::parse_str::<Lit>(&token.to_string()) {
                    Ok(Lit::Str(literal)) => self.literal(literal.value(), token.span()),
                    Ok(Lit::ByteStr(literal)) => {
                        if let Ok(value) = String::from_utf8(literal.value()) {
                            self.literal(value, token.span());
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
}

// The named AST nodes carry an attribute list directly, unlike syn's expression/item enums.
macro_rules! visit_production_nodes {
    ($($method:ident($node:ident)),+ $(,)?) => {
        $(
            fn $method(&mut self, node: &'ast syn::$node) {
                if !test_only(&node.attrs) {
                    syn::visit::$method(self, node);
                }
            }
        )+
    };
}

impl<'ast> Visit<'ast> for Scan {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        if matches!(item, syn::Item::Mod(_)) || !test_only(item_attributes(item)) {
            syn::visit::visit_item(self, item);
        }
    }

    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        let was_skipped = self.skipped;
        let testing_was_disabled = self.testing_disabled;
        self.skipped |= test_only(&module.attrs);
        self.testing_disabled |= disabled_by_cfg(&module.attrs, true);
        if module.content.is_some() {
            let old_dir = self.module_dir.clone();
            let old_explicit_dir = self.explicit_dir.clone();
            self.module_dir.push(module.ident.unraw().to_string());
            self.explicit_dir = self.module_dir.clone();
            syn::visit::visit_item_mod(self, module);
            self.module_dir = old_dir;
            self.explicit_dir = old_explicit_dir;
        } else {
            let production = if self.skipped {
                BTreeSet::new()
            } else {
                module_paths_for_cfg(module, &self.module_dir, &self.explicit_dir, false)
            };
            if !self.testing_disabled {
                let testing =
                    module_paths_for_cfg(module, &self.module_dir, &self.explicit_dir, true);
                self.references.extend(
                    testing
                        .difference(&production)
                        .cloned()
                        .map(|path| (path, true)),
                );
            }
            self.references
                .extend(production.into_iter().map(|path| (path, false)));
        }
        self.skipped = was_skipped;
        self.testing_disabled = testing_was_disabled;
    }

    fn visit_impl_item(&mut self, item: &'ast syn::ImplItem) {
        let attributes = match item {
            syn::ImplItem::Const(node) => &node.attrs[..],
            syn::ImplItem::Fn(node) => &node.attrs,
            syn::ImplItem::Type(node) => &node.attrs,
            syn::ImplItem::Macro(node) => &node.attrs,
            _ => &[],
        };
        if !test_only(attributes) {
            syn::visit::visit_impl_item(self, item);
        }
    }

    fn visit_expr(&mut self, expression: &'ast syn::Expr) {
        macro_rules! attributes {
            ($($variant:ident),+ $(,)?) => {
                match expression {
                    $(syn::Expr::$variant(node) => &node.attrs,)+
                    _ => &[],
                }
            };
        }
        let attributes: &[Attribute] = attributes!(
            Array, Assign, Async, Await, Binary, Block, Break, Call, Cast, Closure, Const,
            Continue, Field, ForLoop, Group, If, Index, Infer, Let, Lit, Loop, Macro, Match,
            MethodCall, Paren, Path, Range, RawAddr, Reference, Repeat, Return, Struct, Try,
            TryBlock, Tuple, Unary, Unsafe, While, Yield,
        );
        if !test_only(attributes) {
            syn::visit::visit_expr(self, expression);
        }
    }

    visit_production_nodes!(
        visit_arm(Arm),
        visit_field(Field),
        visit_field_value(FieldValue),
        visit_local(Local),
        visit_stmt_macro(StmtMacro),
        visit_trait_item_const(TraitItemConst),
        visit_trait_item_fn(TraitItemFn),
        visit_trait_item_macro(TraitItemMacro),
        visit_trait_item_type(TraitItemType),
        visit_variant(Variant),
    );

    fn visit_lit_str(&mut self, literal: &'ast syn::LitStr) {
        self.literal(literal.value(), literal.span());
    }

    fn visit_lit_byte_str(&mut self, literal: &'ast syn::LitByteStr) {
        if let Ok(value) = String::from_utf8(literal.value()) {
            self.literal(value, literal.span());
        }
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        if node
            .path
            .segments
            .last()
            .is_some_and(|part| part.ident == "include")
            && let Ok(paths) =
                node.parse_body_with(Punctuated::<syn::LitStr, Token![,]>::parse_terminated)
            && paths.len() == 1
            && let Some(path) = paths.first()
            && let Some(target) = normalize(&self.source_dir.join(path.value()))
        {
            self.references.push((target, self.skipped));
        }
        syn::visit::visit_macro(self, node);
    }

    fn visit_token_stream(&mut self, tokens: &'ast TokenStream) {
        if !self.skipped {
            self.tokens(tokens.clone());
        }
    }

    fn visit_attribute(&mut self, attribute: &'ast Attribute) {
        // Doc comments and include-path metadata do not set native vendor behavior.
        if attribute.path().is_ident("doc") || attribute.path().is_ident("path") {
            return;
        }
        syn::visit::visit_attribute(self, attribute);
    }
}

fn cargo_entry_kind(path: &Path) -> bool {
    path.ends_with("src/lib.rs")
        || path.ends_with("src/main.rs")
        || path
            .parent()
            .is_some_and(|parent| parent.ends_with("src/bin"))
        || path.parent().and_then(Path::parent).is_some_and(|parent| {
            parent.ends_with("src/bin") && path.file_name().is_some_and(|name| name == "main.rs")
        })
}

fn scan_file(path: &Path, text: &str) -> Scan {
    let ast = syn::parse_file(text)
        .unwrap_or_else(|error| panic!("{}: cannot parse Rust source: {error}", path.display()));
    let parent = path.parent().expect("relative Rust source has a directory");
    let mut scan = Scan {
        source_dir: parent.to_owned(),
        module_dir: if cargo_entry_kind(path) || path.ends_with("mod.rs") {
            parent.to_owned()
        } else {
            path.with_extension("")
        },
        explicit_dir: parent.to_owned(),
        skipped: test_only(&ast.attrs),
        testing_disabled: disabled_by_cfg(&ast.attrs, true),
        ..Scan::default()
    };
    scan.visit_file(&ast);
    scan
}

fn collect_sources(root: &Path, dir: &Path, sources: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(root.join(dir)).expect("read crate source directory") {
        let entry = entry.expect("read source directory entry");
        let kind = entry.file_type().expect("read source file type");
        let path = dir.join(entry.file_name());
        if kind.is_dir() {
            collect_sources(root, &path, sources);
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "rs") {
            sources.push(path);
        }
    }
}

fn rust_sources(root: &Path) -> Vec<PathBuf> {
    let crates = Path::new("crates");
    assert!(fs::symlink_metadata(root.join(crates)).unwrap().is_dir());
    let mut sources = Vec::new();
    for entry in fs::read_dir(root.join(crates)).expect("read FerroLoop crates") {
        let entry = entry.expect("read crate entry");
        if !entry.file_type().expect("read crate type").is_dir() {
            continue;
        }
        let dir = crates.join(entry.file_name()).join("src");
        match fs::symlink_metadata(root.join(&dir)) {
            Ok(metadata) if metadata.is_dir() => collect_sources(root, &dir, &mut sources),
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                panic!("cannot read {}: {error}", dir.display())
            }
            _ => {}
        }
    }
    sources.sort();
    assert!(
        !sources.is_empty(),
        "the FerroLoop Rust source scan must find crate sources"
    );
    sources
}

fn production_sources(scans: &BTreeMap<PathBuf, Scan>) -> BTreeSet<&PathBuf> {
    let mut inbound = BTreeSet::new();
    let mut test_modules = Vec::new();
    for scan in scans.values() {
        for (target, test_only) in &scan.references {
            if scans.contains_key(target) {
                inbound.insert(target);
                if *test_only {
                    test_modules.push(target);
                }
            }
        }
    }
    // Propagate test-only reachability down out-of-line test subtrees. A separate production
    // route to the same file always wins. Unattached files are scanned conservatively.
    let mut test_reachable = BTreeSet::new();
    while let Some(path) = test_modules.pop() {
        if test_reachable.insert(path) {
            test_modules.extend(
                scans[path]
                    .references
                    .iter()
                    .map(|(target, _)| target)
                    .filter(|p| scans.contains_key(*p)),
            );
        }
    }
    let mut production: BTreeSet<&PathBuf> = scans
        .keys()
        .filter(|path| {
            cargo_entry_kind(path) || !inbound.contains(path) || !test_reachable.contains(path)
        })
        .collect();
    let mut queue: Vec<_> = production.iter().copied().collect();
    while let Some(path) = queue.pop() {
        for (target, skipped) in &scans[path].references {
            if !skipped && scans.contains_key(target) && production.insert(target) {
                queue.push(target);
            }
        }
    }
    production
}

#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
struct VendorLiteral {
    path: String,
    family: String,
    value: String,
}

impl VendorLiteral {
    fn record(&self, count: usize) -> String {
        let value = serde_json::to_string(&self.value).expect("serialize literal as JSON string");
        format!("{}\t{}\t{}\t{value}", self.path, self.family, count)
    }
}

fn actual_literals(root: &Path) -> BTreeMap<VendorLiteral, Vec<usize>> {
    let scans: BTreeMap<_, _> = rust_sources(root)
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(root.join(&path))
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
            let scan = scan_file(&path, &text);
            (path, scan)
        })
        .collect();
    production_sources(&scans)
        .into_iter()
        .flat_map(|path| {
            let path_string = path
                .iter()
                .map(|part| part.to_str().expect("UTF-8 crate path"))
                .collect::<Vec<_>>()
                .join("/");
            scans[path]
                .literals
                .iter()
                .map(move |((family, value), lines)| {
                    (
                        VendorLiteral {
                            path: path_string.clone(),
                            family: (*family).into(),
                            value: value.clone(),
                        },
                        lines.clone(),
                    )
                })
        })
        .collect()
}

fn baseline_literals(text: &str) -> BTreeMap<VendorLiteral, usize> {
    let mut baseline = BTreeMap::new();
    for line in text
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
    {
        let [path, family, count, value] = line.splitn(4, '\t').collect::<Vec<_>>()[..] else {
            panic!("invalid vendor literal baseline row: {line}");
        };
        let count: usize = count
            .parse()
            .expect("positive vendor literal baseline count");
        let key = VendorLiteral {
            path: path.into(),
            family: family.into(),
            value: serde_json::from_str(value).expect("literal must be a JSON string"),
        };
        assert!(count > 0, "baseline cannot keep a zero count: {line}");
        assert!(
            baseline
                .last_key_value()
                .is_none_or(|(prior, _)| prior < &key),
            "baseline rows must be strictly sorted: {line}",
        );
        baseline.insert(key, count);
    }
    baseline
}

fn differences(
    actual: &BTreeMap<VendorLiteral, Vec<usize>>,
    baseline: &BTreeMap<VendorLiteral, usize>,
) -> Vec<String> {
    let keys: BTreeSet<_> = actual.keys().chain(baseline.keys()).collect();
    keys.into_iter()
        .filter_map(|key| {
            let lines = actual.get(key).map(Vec::as_slice).unwrap_or_default();
            let expected = baseline.get(key).copied().unwrap_or_default();
            match lines.len().cmp(&expected) {
                std::cmp::Ordering::Greater => Some(format!(
                    "{}:{lines:?}: move the added {} literal {:?} to its adapter ({} allowed, {} found)",
                    key.path, key.family, key.value, expected, lines.len(),
                )),
                std::cmp::Ordering::Less if lines.is_empty() => {
                    Some(format!("remove stale baseline row: {}", key.record(expected)))
                }
                std::cmp::Ordering::Less => {
                    Some(format!("reduce stale baseline row to: {}", key.record(lines.len())))
                }
                std::cmp::Ordering::Equal => None,
            }
        })
        .collect()
}

#[test]
fn native_vendor_literal_debt_never_grows() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let actual = actual_literals(&root);
    let baseline = baseline_literals(BASELINE);
    let problems = differences(&actual, &baseline);
    assert!(
        problems.is_empty(),
        "native vendor literal boundary violations:\n{}",
        problems.join("\n")
    );
}

#[test]
fn recognizes_decoded_literals_and_nested_macro_tokens_once() {
    let scan = scan_file(
        Path::new("crates/example/src/lib.rs"),
        r###"
        //! "codex" is documentation.
        #[serde(rename = "grok")]
        struct Wire;
        const ID: &str = "c\x6fdex";
        const ALT: &str = r#"C:\.claude\projects"#;
        fn production() {
            call!(outer!(r#"CODEX_HOME"#), b"muse", "not-codex", "FL_CODEX_QUEUE");
            choose!("claude code");
            choose!(build("local", "anthropic_api_key"));
        }
        "###,
    );
    let counts: BTreeMap<_, _> = scan
        .literals
        .into_iter()
        .map(|(key, lines)| (key, lines.len()))
        .collect();
    assert_eq!(
        counts,
        BTreeMap::from([
            (("env", "CODEX_HOME".to_owned()), 1),
            (("home", r"C:\.claude\projects".to_owned()), 1),
            (("vendor", "claude code".to_owned()), 1),
            (("vendor", "codex".to_owned()), 1),
            (("vendor", "grok".to_owned()), 1),
            (("vendor", "muse".to_owned()), 1),
        ])
    );
}

#[test]
fn omits_only_proven_test_code_and_traces_shared_modules() {
    let directory = Path::new("crates/example/src");
    let files = [
        (
            "lib.rs",
            r#"
            #[cfg(test)] mod tests;
            #[cfg(test)] #[path = "shared.rs"] mod test_alias;
            #[cfg(any(test, feature = "demo"))] mod shared;
            #[cfg(all(test, unix))] mod inline { const HIDE: &str = "muse"; }
            #[cfg(not(test))] const LIVE: &str = "codex";
            mod normal { pub const LIVE: &str = "claude"; }
            #[tokio::test] async fn fixture() { observe("grok"); }
            impl Handle {
                #[cfg(test)] fn fixture() { observe("grok"); }
            }
            fn normal_fn() {
                #[cfg(test)] let x = "grok";
                #[cfg(test)] observe!("CODEX_HOME");
                #[cfg(test)] observe("muse");
                #[cfg(test)] { observe("grok"); }
            }
        "#,
        ),
        ("tests.rs", r#"mod child; const CASE: &str = "grok";"#),
        ("tests/child.rs", r#"const CASE: &str = "grok";"#),
        ("shared.rs", r#"const LIVE: &str = "antigravity";"#),
        ("named_tests.rs", r#"const LIVE: &str = "muse";"#),
    ];
    let scans: BTreeMap<_, _> = files
        .into_iter()
        .map(|(name, text)| {
            let path = directory.join(name);
            let scan = scan_file(&path, text);
            (path, scan)
        })
        .collect();
    let active = production_sources(&scans);
    assert_eq!(
        active,
        BTreeSet::from([
            &directory.join("lib.rs"),
            &directory.join("named_tests.rs"),
            &directory.join("shared.rs"),
        ])
    );
    assert_eq!(
        scans[&directory.join("lib.rs")]
            .literals
            .keys()
            .map(|(_, s)| s.as_str())
            .collect::<Vec<_>>(),
        ["claude", "codex"]
    );
}

#[test]
fn keeps_conditional_module_paths_and_literal_includes_reachable_from_production() {
    let directory = Path::new("crates/example/src");
    let files = [
        (
            "lib.rs",
            r#"
            #[cfg(test)] #[path = "native.rs"] mod test_native;
            #[cfg_attr(not(test), path = "native.rs")] mod alternate;

            #[cfg(test)] #[path = "platform.rs"] mod test_platform;
            #[cfg(test)] #[path = "platform_default.rs"] mod test_default;
            #[cfg_attr(not(test), cfg_attr(feature = "preview", path = "platform.rs"))]
            mod platform_default;

            #[cfg_attr(test, path = "fixture.rs")] mod plain;
            #[cfg(not(test))] mod production_only {
                #[cfg_attr(test, path = "unattached.rs")] mod example;
            }

            #[cfg(test)] #[path = "includes/runtime.rs"] mod test_included;
            mod wrapper { std::include!(r"includes/runtime.rs"); }
            "#,
        ),
        ("alternate.rs", r#"const CASE: &str = "grok";"#),
        ("fixture.rs", r#"const CASE: &str = "grok";"#),
        ("includes/runtime.rs", r#"const LIVE: &str = "claude";"#),
        ("native.rs", r#"const LIVE: &str = "codex";"#),
        ("plain.rs", r#"const LIVE: &str = "muse";"#),
        ("platform.rs", r#"const LIVE: &str = "ollama";"#),
        ("platform_default.rs", r#"const LIVE: &str = "lemonade";"#),
        (
            "production_only/example.rs",
            r#"const LIVE: &str = "muse";"#,
        ),
        (
            "production_only/unattached.rs",
            r#"const ORPHAN: &str = "grok";"#,
        ),
    ];
    let scans = files
        .into_iter()
        .map(|(name, text)| {
            let path = directory.join(name);
            let scan = scan_file(&path, text);
            (path, scan)
        })
        .collect();
    assert_eq!(
        production_sources(&scans),
        BTreeSet::from([
            &directory.join("includes/runtime.rs"),
            &directory.join("lib.rs"),
            &directory.join("native.rs"),
            &directory.join("plain.rs"),
            &directory.join("platform.rs"),
            &directory.join("platform_default.rs"),
            &directory.join("production_only/example.rs"),
            &directory.join("production_only/unattached.rs"),
        ])
    );
}

#[test]
fn reports_added_increased_and_stale_counts() {
    let path = "crates/example/src/lib.rs";
    let actual = scan_file(
        Path::new(path),
        r#"fn sample() { run!("muse", "codex", "codex", "claude"); }"#,
    )
    .literals
    .into_iter()
    .map(|((family, value), lines)| {
        (
            VendorLiteral {
                path: path.into(),
                family: family.into(),
                value,
            },
            lines,
        )
    })
    .collect();
    let baseline = baseline_literals(&format!(
        "{path}\tvendor\t2\t\"claude\"\n{path}\tvendor\t1\t\"codex\"\n{path}\tvendor\t1\t\"grok\"\n"
    ));
    let problems = differences(&actual, &baseline);
    assert_eq!(
        problems,
        [
            format!("reduce stale baseline row to: {path}\tvendor\t1\t\"claude\""),
            format!(
                "{path}:[1, 1]: move the added vendor literal \"codex\" to its adapter (1 allowed, 2 found)"
            ),
            format!("remove stale baseline row: {path}\tvendor\t1\t\"grok\""),
            format!(
                "{path}:[1]: move the added vendor literal \"muse\" to its adapter (0 allowed, 1 found)"
            ),
        ]
    );
}
