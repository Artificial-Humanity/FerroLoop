use std::fs;
use std::io::{self, Write};
use std::path::Path;

use serde_json::Value;

/// Remove just this persona from Muse's restore list under the supplied home directory.
pub fn prune_muse_restore_roster(home: &Path, persona: &str) -> io::Result<()> {
    let path = home.join(".config/muse/active-sessions.json");
    let raw = match fs::read(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let mut value: Value = serde_json::from_slice(&raw).map_err(io::Error::other)?;
    let object = value.as_object_mut().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Muse roster must be a JSON object",
        )
    })?;
    let before = object.len();
    object.retain(|name, _| !name.eq_ignore_ascii_case(persona.trim()));
    if object.len() == before {
        return Ok(());
    }
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().expect("roster has parent"))?;
    if let Ok(metadata) = fs::metadata(&path) {
        temp.as_file().set_permissions(metadata.permissions())?;
    }
    serde_json::to_writer_pretty(&mut temp, &value).map_err(io::Error::other)?;
    writeln!(temp)?;
    temp.persist(&path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_roster_no_op_keeps_the_original_bytes() {
        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join(".config/muse");
        let path = directory.join("active-sessions.json");
        prune_muse_restore_roster(home.path(), "ada").unwrap();
        assert!(!directory.exists());

        fs::create_dir_all(directory).unwrap();
        let original = br#"{ "Bob" : { "session_id" : "keep" } }"#;
        fs::write(&path, original).unwrap();
        prune_muse_restore_roster(home.path(), "ada").unwrap();
        assert_eq!(fs::read(path).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn restore_roster_pruning_preserves_permissions_and_siblings() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join(".config/muse");
        let path = directory.join("active-sessions.json");
        fs::create_dir_all(directory).unwrap();
        fs::write(&path, br#"{"ADA":{},"Ada":{},"Bob":{"session_id":"keep"}}"#).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        prune_muse_restore_roster(home.path(), " ada ").unwrap();
        assert_eq!(
            fs::read(&path).unwrap(),
            b"{\n  \"Bob\": {\n    \"session_id\": \"keep\"\n  }\n}\n"
        );
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[test]
    fn restore_roster_refuses_non_object_without_rewriting() {
        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join(".config/muse");
        let path = directory.join("active-sessions.json");
        fs::create_dir_all(directory).unwrap();
        fs::write(&path, b"[{}]").unwrap();

        let error = prune_muse_restore_roster(home.path(), "ada").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "Muse roster must be a JSON object");
        assert_eq!(fs::read(path).unwrap(), b"[{}]");
    }
}
