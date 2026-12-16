//! Build the standalone `core_registry_state` test with `--no-run`. Set
//! `FERROSTORE_STANDALONE_TEST_BIN` to the test executable path, then run this
//! integrated test target with `-- --ignored`.

use std::fs::File;
use std::process::Command;

use fl_core::at::At;
use fl_core::state::{StatePayload, StateRevision};
use fl_core::store::{StateStore, StoreError};
use fl_store::{BackendKind, FerroStore, RedbStore};

#[test]
#[ignore = "requires the separately built standalone core_registry_state test executable"]
fn integrated_readers_accept_overlapping_standalone_memory_relocation()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let standalone = std::env::var_os("FERROSTORE_STANDALONE_TEST_BIN").expect(
        "set FERROSTORE_STANDALONE_TEST_BIN to the standalone core_registry_state executable",
    );
    let output = Command::new(standalone)
        .args(["--ignored", "--exact", "write_state_overlap_fixture"])
        .env("FERROSTORE_STATE_FIXTURE_DIR", dir.path())
        .output()?;
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    for file in ["redb.json", "ferro.json"] {
        let [before, after]: [Vec<(u64, StateRevision)>; 2] =
            serde_json::from_reader(File::open(dir.path().join(file))?)?;
        let prefix: Vec<_> = before.iter().map(|(_, rev)| rev.clone()).collect();
        let overlap: Vec<_> = after.iter().map(|(_, rev)| rev.clone()).collect();
        assert_eq!(prefix.len(), 3);
        assert_eq!(overlap.len(), 4);
        let old = &prefix[0].entry_id;
        let primary = &overlap[3].entry_id;
        assert_ne!(old, primary);
        let StatePayload::Memory(memory) = &prefix[2].payload else {
            panic!("expected the dependent memory");
        };
        assert_eq!(memory.superseded_by.as_ref(), Some(old));

        for backend in [BackendKind::Redb, BackendKind::Ferro] {
            let reader_dir = tempfile::tempdir_in(dir.path())?;
            let open_reader = |file| -> Result<Box<dyn StateStore>, StoreError> {
                Ok(match backend {
                    BackendKind::Redb => Box::new(RedbStore::open(
                        &reader_dir.path().join(file).with_extension("redb"),
                    )?),
                    BackendKind::Ferro => Box::new(FerroStore::open(
                        reader_dir.path().join(file).with_extension("fls"),
                    )?),
                })
            };
            let reader = open_reader("reader")?;
            reader.import_state_revisions(&prefix, At::from_unix_millis(5))?;
            assert_eq!(reader.state_revisions_after(0)?, before);
            reader
                .import_state_revisions(&overlap, At::from_unix_millis(6))
                .unwrap_or_else(|err| panic!("{file} into {backend:?}: {err}"));
            assert_eq!(
                serde_json::to_vec(&after[..before.len()])?,
                serde_json::to_vec(&before)?
            );
            assert_eq!(reader.get_state(old)?.unwrap().id, *primary);
            let dependent = reader.get_state(&prefix[2].entry_id)?.unwrap();
            assert_eq!(dependent.head_revision, prefix[2].revision_id);
            assert_eq!(dependent.payload, prefix[2].payload);

            // Integrated import still rewrites its own entry ID during the
            // move. The same original overlapping bytes replay via its alias.
            let logged = reader.state_revisions_after(0)?;
            assert_eq!(logged.len(), after.len());
            assert_eq!(logged[0].1.revision_id, prefix[0].revision_id);
            assert_eq!(logged[0].1.entry_id, *primary);
            assert_eq!(logged[2], before[2]);
            reader.import_state_revisions(&overlap, At::from_unix_millis(7))?;
            assert_eq!(reader.state_revisions_after(0)?, logged);

            // A reader seeded with the other root sees the old ID as the
            // unseen collision. The later replay keeps the installed alias.
            let other_root = open_reader("other-root")?;
            other_root.import_state_revisions(&overlap[3..], At::from_unix_millis(5))?;
            other_root.import_state_revisions(&overlap, At::from_unix_millis(6))?;
            assert_eq!(other_root.get_state(primary)?.unwrap().id, *old);
            let other_log = other_root.state_revisions_after(0)?;
            other_root.import_state_revisions(&overlap, At::from_unix_millis(7))?;
            assert_eq!(other_root.state_revisions_after(0)?, other_log);

            let mut projected = overlap.clone();
            let StatePayload::Memory(memory) = &mut projected[2].payload else {
                panic!("expected the dependent memory");
            };
            memory.superseded_by = Some(primary.clone());
            assert!(matches!(
                reader.import_state_revisions(&projected, At::from_unix_millis(8)),
                Err(StoreError::Tampered { id, .. }) if id == prefix[2].revision_id.0
            ));
            assert_eq!(reader.state_revisions_after(0)?, logged);

            // A legacy receiver that first saw the projected prefix has no
            // alias for the original ID and cannot replay the restored bytes.
            projected[0].entry_id = primary.clone();
            let legacy = open_reader("legacy")?;
            legacy.import_state_revisions(&projected, At::from_unix_millis(5))?;
            let legacy_log = legacy.state_revisions_after(0)?;
            assert!(matches!(
                legacy.import_state_revisions(&overlap, At::from_unix_millis(6)),
                Err(StoreError::Tampered { id, .. }) if id == prefix[0].revision_id.0
            ));
            assert_eq!(legacy.state_revisions_after(0)?, legacy_log);
        }
    }
    Ok(())
}
