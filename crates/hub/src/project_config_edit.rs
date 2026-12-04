//! One durable config intent for the workspace currently holding the topology lock.
//!
//! Stage the text before committing registry changes. Finish publishing it only when
//! the store can prove this exact operation committed. An absent receipt alone does
//! not prove failure because a timed-out remote writer may still be executing.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use fl_core::store::StoreError;
use fl_store::AnyStore;
use fl_store::director::{
    DirectorEditError, ProjectAreaEdit, ProjectAreaOperation, ProjectAreaResolution,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};

use crate::project_config_lock::{self, target_path};
use crate::project_init::{
    InitError, check_project_tracker, config_project_tables, config_slug, conflict, failed,
    parse_config, remove_blocks, same_root, write_atomic,
};

fn journal_path(store: &Path) -> PathBuf {
    let mut path = fl_store::store_identity(store).into_os_string();
    path.push(".project-config-pending");
    PathBuf::from(path)
}

fn journal_failure(path: &Path, err: impl std::fmt::Display) -> InitError {
    failed(format!(
        "project config intent at {}: {err}",
        path.display()
    ))
}

pub(crate) fn is_pending(store: &Path) -> Result<bool, InitError> {
    let path = journal_path(store);
    match fs::symlink_metadata(&path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(journal_failure(&path, e)),
    }
}

fn flush_parent(path: &Path) -> io::Result<()> {
    // Windows needs a directory handle opened with backup semantics.
    let dir = path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    }
    match options.open(dir)?.sync_all() {
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => Ok(()),
        #[cfg(windows)]
        // Windows does not provide a portable parent directory fsync.
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Ok(()),
        result => result,
    }
}

pub(crate) fn read_config(path: &Path) -> Result<Option<String>, InitError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(failed(format!("could not read {}: {e}", path.display()))),
    }
}

/// Record the actual text and resolved config path the caller used for validation.
pub(crate) struct ConfigSnapshot {
    requested: PathBuf,
    target: PathBuf,
    text: Option<String>,
}

impl ConfigSnapshot {
    pub(crate) fn read(path: &Path) -> Result<Self, InitError> {
        let target = target_path(path).map_err(|e| journal_failure(path, e))?;
        let text = read_config(&target)?;
        Ok(Self {
            requested: path.to_path_buf(),
            target,
            text,
        })
    }

    pub(crate) fn document(&self) -> Result<DocumentMut, InitError> {
        parse_config(&self.requested, self.text.as_deref().unwrap_or_default())
    }

    pub(crate) fn current_document(&self) -> Result<DocumentMut, InitError> {
        self.check_target()?;
        let text = read_config(&self.target)?;
        parse_config(&self.requested, text.as_deref().unwrap_or_default())
    }

    fn check_target(&self) -> Result<(), InitError> {
        if target_path(&self.requested).ok().as_ref() != Some(&self.target) {
            return Err(conflict(format!(
                "project config path {} changed while planning the operation; retry",
                self.requested.display()
            )));
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) enum ConfigMutation {
    Append(String),
    AddTracker {
        root: PathBuf,
        github: String,
        credential: String,
    },
    Remove,
}

impl ConfigMutation {
    fn render(&self, slug: &str, text: &str, mut doc: DocumentMut) -> Result<String, InitError> {
        match self {
            Self::Append(block) => {
                // Keep the exact existing bytes when creating a project block.
                let mut out = text.to_owned();
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                if !out.is_empty() && !out.ends_with("\n\n") {
                    out.push('\n');
                }
                out.push_str(block);
                Ok(out)
            }
            Self::AddTracker {
                root,
                github,
                credential,
            } => {
                let block = doc
                    .get_mut("project")
                    .and_then(Item::as_array_of_tables_mut)
                    .and_then(|blocks| {
                        blocks.iter_mut().find(|block| {
                            block
                                .get("root")
                                .and_then(Item::as_str)
                                .is_some_and(|configured| same_root(configured, root))
                        })
                    })
                    .ok_or_else(|| {
                        conflict(format!("the config block for project `{slug}` vanished"))
                    })?;
                let mut tracker = Table::new();
                tracker.insert("github", value(github.as_str()));
                tracker.insert("credential", value(credential.as_str()));
                block.insert("tracker", Item::Table(tracker));
                Ok(doc.to_string())
            }
            Self::Remove => {
                remove_blocks(&mut doc, slug);
                Ok(doc.to_string())
            }
        }
    }
}

fn block_name(block: &Table) -> Option<&str> {
    block.get("name").and_then(Item::as_str)
}

fn block_root(block: &Table) -> Option<&str> {
    block.get("root").and_then(Item::as_str)
}

fn has_slug(block: &Table, slug: &str) -> bool {
    config_slug(block_name(block), block_root(block)).as_deref() == Some(slug)
}

fn fingerprint(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

#[derive(Deserialize, Serialize)]
struct ConfigChange {
    slug: String,
    roots: BTreeSet<String>,
    before: [u8; 32],
    after: [u8; 32],
    mutation: ConfigMutation,
}

type PreCommitCheck<'a> = dyn Fn(&DocumentMut) -> Result<(), InitError> + 'a;

impl ConfigChange {
    fn blocks(&self, doc: &DocumentMut, path: &Path) -> Result<String, InitError> {
        let selected: ArrayOfTables = config_project_tables(doc, path)?
            .into_iter()
            .flat_map(ArrayOfTables::iter)
            .filter(|block| {
                has_slug(block, &self.slug)
                    || block_root(block).is_some_and(|root| {
                        self.roots
                            .iter()
                            .any(|known| same_root(root, Path::new(known)))
                    })
            })
            .cloned()
            .collect();
        let mut snapshot = DocumentMut::new();
        if !selected.is_empty() {
            snapshot.insert("project", Item::ArrayOfTables(selected));
        }
        Ok(snapshot.to_string())
    }

    fn semantic_fingerprint(blocks: &str) -> Result<[u8; 32], InitError> {
        let values: toml::Table = toml::from_str(blocks).map_err(failed_comparison)?;
        Ok(fingerprint(
            &toml::to_string(&values).map_err(failed_comparison)?,
        ))
    }

    fn plan(
        path: &Path,
        slug: &str,
        text: &str,
        mutation: ConfigMutation,
    ) -> Result<Self, InitError> {
        let before = parse_config(path, text)?;
        config_project_tables(&before, path)?;
        let after = parse_config(path, &mutation.render(slug, text, before.clone())?)?;
        let roots = [&before, &after]
            .into_iter()
            .filter_map(|doc| doc.get("project").and_then(Item::as_array_of_tables))
            .flat_map(ArrayOfTables::iter)
            .filter(|block| has_slug(block, slug))
            .filter_map(block_root)
            .map(str::to_owned)
            .collect();
        let mut change = Self {
            slug: slug.to_owned(),
            roots,
            before: [0; 32],
            after: [0; 32],
            mutation,
        };
        change.before = Self::semantic_fingerprint(&change.blocks(&before, path)?)?;
        change.after = Self::semantic_fingerprint(&change.blocks(&after, path)?)?;
        Ok(change)
    }

    /// The current config can contain new unrelated settings or projects. Compare only the
    /// affected blocks, including a previously recorded root that now has another name.
    fn reconcile(
        &self,
        path: &Path,
        pre_commit_check: Option<&PreCommitCheck<'_>>,
    ) -> Result<Option<String>, InitError> {
        let current = read_config(path)?;
        let text = current.as_deref().unwrap_or_default();
        let doc = parse_config(path, text)?;
        let blocks = Self::semantic_fingerprint(&self.blocks(&doc, path)?)?;
        if blocks != self.before && blocks != self.after {
            return Err(conflict(format!(
                "the config block for project `{}` changed in {}; restore the original project block or apply the intended change there, then retry",
                self.slug,
                path.display(),
            )));
        }
        let already_applied = blocks == self.after;
        if let Some(check) = pre_commit_check {
            check(&doc)?;
            if already_applied {
                // An equivalent block may have been applied manually before the commit.
                self.check_tracker(path, &doc)?;
            }
        }
        if already_applied {
            // A committed intent can be finalized without publishing existing config again.
            return Ok(None);
        }
        let rendered = self.mutation.render(&self.slug, text, doc)?;
        if !matches!(self.mutation, ConfigMutation::Remove) {
            match self.check_tracker(path, &parse_config(path, &rendered)?) {
                Err(InitError::Conflict(message)) if pre_commit_check.is_none() => {
                    return Err(conflict(format!(
                        "{message}. The registry edit for project `{}` has committed and its config \
                         update is pending. Manually remove or rebind the competing tracker in {}, \
                         then retry a project mutation",
                        self.slug,
                        path.display(),
                    )));
                }
                result => result?,
            }
        }
        Ok(Some(rendered))
    }

    fn check_tracker(&self, path: &Path, doc: &DocumentMut) -> Result<(), InitError> {
        match self.mutation {
            ConfigMutation::Append(_) | ConfigMutation::AddTracker { .. } => {
                check_project_tracker(doc, path, &self.slug)
            }
            ConfigMutation::Remove => Ok(()),
        }
    }
}

fn failed_comparison(error: impl std::fmt::Display) -> InitError {
    failed(format!("could not compare project config blocks: {error}"))
}

#[derive(Deserialize, Serialize)]
struct Intent {
    operation: ProjectAreaOperation,
    config: PathBuf,
    change: ConfigChange,
}

impl Intent {
    fn load(journal: &Path) -> io::Result<Option<Self>> {
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = match opts.open(journal) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let meta = file.metadata()?;
        let named = fs::symlink_metadata(journal)?;
        if !meta.is_file() || !named.is_file() {
            return Err(io::Error::other("requires a regular file without symlinks"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != unsafe { libc::geteuid() }
                || meta.mode() & 0o077 != 0
                || meta.nlink() != 1
                || meta.dev() != named.dev()
                || meta.ino() != named.ino()
            {
                return Err(io::Error::other("requires one user-owned private file"));
            }
        }
        serde_json::from_reader(file)
            .map(Some)
            .map_err(io::Error::other)
    }

    fn stage(&self, journal: &Path) -> Result<(), InitError> {
        let dir = journal
            .parent()
            .ok_or_else(|| journal_failure(journal, "no journal directory"))?;
        let io = |err| journal_failure(journal, err);
        let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(io)?;
        serde_json::to_writer(&mut temp, self).map_err(|e| journal_failure(journal, e))?;
        temp.flush().map_err(io)?;
        temp.as_file().sync_all().map_err(io)?;
        temp.persist_noclobber(journal).map_err(|e| io(e.error))?;
        flush_parent(journal).map_err(io)
    }

    fn config_target(&self) -> Result<(), InitError> {
        if target_path(&self.config).ok().as_deref() == Some(&self.config) {
            Ok(())
        } else {
            Err(conflict(format!(
                "project config path {} changed with a pending registry operation",
                self.config.display(),
            )))
        }
    }

    fn publish_config(&self) -> Result<(), InitError> {
        self.config_target()?;
        if let Some(text) = self.change.reconcile(&self.config, None)? {
            write_atomic(&self.config, &text)?;
        }
        flush_parent(&self.config).map_err(|e| journal_failure(&self.config, e))
    }

    fn resolve(&self, store: &AnyStore) -> Result<ProjectAreaResolution, StoreError> {
        #[cfg(test)]
        if crate::project_delete::hooks::fails(
            crate::project_delete::hooks::Fault::LoseCommitReplyAndDisconnect,
        ) {
            return Err(StoreError::Backend(
                "injected disconnect while resolving the commit".into(),
            ));
        }
        store.resolve_project_area_operation(&self.operation, fl_exec::stamp::now())
    }

    fn finish(&self, journal: &Path, resolution: ProjectAreaResolution) -> Result<(), InitError> {
        if resolution == ProjectAreaResolution::Committed {
            self.publish_config()?;
        }
        fs::remove_file(journal).map_err(|e| journal_failure(journal, e))?;
        flush_parent(journal).map_err(|e| journal_failure(journal, e))
    }
}

/// Called under the topology lock, before planning another mutation. The caller may
/// already hold its config lock. A different config path is locked without waiting
/// to keep the established config-then-topology lock order from causing a deadlock.
pub(crate) fn recover(
    store_path: &Path,
    store: &AnyStore,
    locked_config: Option<&Path>,
) -> Result<(), InitError> {
    let journal = journal_path(store_path);
    let Some(intent) = Intent::load(&journal).map_err(|e| journal_failure(&journal, e))? else {
        return Ok(());
    };
    let resolution = intent
        .resolve(store)
        .map_err(|e| journal_failure(&journal, e))?;
    if resolution == ProjectAreaResolution::Cancelled {
        return intent.finish(&journal, resolution);
    }
    intent.config_target()?;
    let _config = if locked_config
        .and_then(|path| target_path(path).ok())
        .as_ref()
        == Some(&intent.config)
    {
        None
    } else {
        Some(project_config_lock::acquire(&intent.config, false)?)
    };
    intent.finish(&journal, resolution)
}

/// Commits a project area and its staged config. Checks outside the edited block use
/// the same config as reconciliation and run again after staging, before the commit.
/// The inner result preserves domain refusals and known-durable WriteThrough failures.
pub(crate) fn apply(
    store_path: &Path,
    snapshot: &ConfigSnapshot,
    store: &AnyStore,
    edit: &ProjectAreaEdit<'_>,
    mutation: Option<ConfigMutation>,
    bindings: fl_store::director::ProjectAreaBindings<'_>,
    check: impl Fn(&DocumentMut) -> Result<(), InitError>,
) -> Result<Result<(), DirectorEditError>, InitError> {
    let Some(mutation) = mutation else {
        check(&snapshot.current_document()?)?;
        return Ok(store.edit_project_areas_with_bindings(edit, None, bindings));
    };
    let slug: &str = match edit {
        ProjectAreaEdit::Publish { area, .. } => &area.area_key,
        ProjectAreaEdit::Delete { key, .. } => key,
    };
    let config = &snapshot.target;
    snapshot.check_target()?;
    let change = ConfigChange::plan(
        config,
        slug,
        snapshot.text.as_deref().unwrap_or_default(),
        mutation,
    )?;
    if change.reconcile(config, Some(&check))?.is_none() {
        // The current config already reflects the intended result. The registry can proceed
        // without having a config operation to recover.
        return Ok(store.edit_project_areas_with_bindings(edit, None, bindings));
    }
    let journal = journal_path(store_path);
    crate::project_delete::fault_write_config()?;
    let intent = Intent {
        operation: store
            .prepare_project_area_operation()
            .map_err(DirectorEditError::from)?,
        config: config.clone(),
        change,
    };
    intent.stage(&journal)?;
    // Preparing and flushing the intent can take time. Check once more before submitting
    // the store edit. If validation fails here, no writer has received the operation.
    if let Err(err) = snapshot
        .check_target()
        .and_then(|()| intent.change.reconcile(config, Some(&check)))
    {
        intent.finish(&journal, ProjectAreaResolution::Cancelled)?;
        return Err(err);
    }
    let result = store.edit_project_areas_with_bindings(edit, Some(&intent.operation), bindings);
    #[cfg(test)]
    let result = if result.is_ok() && {
        use crate::project_delete::hooks::{Fault, fails};
        fails(Fault::LoseCommitReply) || fails(Fault::LoseCommitReplyAndDisconnect)
    } {
        Err(StoreError::Backend("injected lost commit reply".into()).into())
    } else {
        result
    };
    match result {
        Ok(()) | Err(DirectorEditError::Store(StoreError::Undelivered { .. })) => {
            intent.finish(&journal, ProjectAreaResolution::Committed)?;
            Ok(result)
        }
        Err(DirectorEditError::Store(write_error @ StoreError::Backend(_))) => {
            let resolution = intent.resolve(store).map_err(|e| {
                journal_failure(
                    &journal,
                    format!("{write_error}; outcome unconfirmed: {e}; retry a project mutation after the store is available"),
                )
            })?;
            intent.finish(&journal, resolution)?;
            match resolution {
                ProjectAreaResolution::Committed => Ok(Ok(())),
                ProjectAreaResolution::Cancelled => Ok(Err(write_error.into())),
            }
        }
        Err(checked_error) => {
            // Other typed errors are definitive. A transport failure that may
            // hide a commit reaches the client as Backend.
            intent.finish(&journal, ProjectAreaResolution::Cancelled)?;
            Ok(Err(checked_error))
        }
    }
}
