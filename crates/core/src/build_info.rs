//! What a binary says about how it was built: the commit, the dirty flag, the build time.
//!
//! The stamps come from a `build.rs` (`crates/core/build/stamp.rs`) and reach a crate as the
//! `FL_BUILD_*` environment values [`build_info!`] reads. `fl`, `ferrostore` and the hub
//! report the same shape.
//!
//! A source build never poses as a release: [`BuildInfo::source`] is `source-build`, and a
//! dirty tree says so. No release channel exists yet, so [`SOURCE_BUILD`] is the only value.

use serde::{Deserialize, Serialize};

/// [`BuildInfo::source`] of a build made from a source tree.
pub const SOURCE_BUILD: &str = "source-build";
/// What a stamp holds when it could not be read.
pub const UNKNOWN: &str = "unknown";
/// Hex digits of the commit shown in the short form.
pub const SHORT_COMMIT_LEN: usize = 12;

/// How a binary was built. Unknown fields serialise as `null`, except the optional
/// FerroHost commit, which is omitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildInfo {
    /// The crate version (`CARGO_PKG_VERSION`).
    pub version: String,
    /// The full commit the build was made from, or `unknown`.
    pub commit: String,
    /// The first [`SHORT_COMMIT_LEN`] digits of `commit`, or `unknown`.
    pub commit_short: String,
    /// The FerroHost checkout's full commit when its sources were build inputs and
    /// the commit could be read. The dirty flag describes changes to those inputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ferrohost_commit: Option<String>,
    /// Whether a file the binary is built from differs from `commit`; `None` when git could
    /// not say.
    pub dirty: Option<bool>,
    /// Build time, unix seconds: `SOURCE_DATE_EPOCH` when it was set, else the commit time
    /// (the clock only when the build had no git).
    pub build_time_unix: Option<u64>,
    /// Always [`SOURCE_BUILD`] for now.
    pub source: String,
    /// The release id, set at build time through `$FL_RELEASE_ID`. `None` for a plain build,
    /// and always `None` unless the tree is known to be clean (`dirty == Some(false)`): a dirty
    /// or unreadable tree never reports a release id.
    pub release_id: Option<String>,
}

fn commit_hash(stamp: &str) -> Option<&str> {
    let commit = stamp.trim();
    (matches!(commit.len(), 40 | 64)
        && commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(commit)
}

impl BuildInfo {
    /// Read the raw stamp strings: a malformed value becomes unknown, never an error.
    pub fn from_stamp(
        version: &str,
        commit: &str,
        dirty: &str,
        build_time: &str,
        release_id: Option<&str>,
    ) -> Self {
        let (commit, commit_short) = if let Some(commit) = commit_hash(commit) {
            (commit.to_string(), commit[..SHORT_COMMIT_LEN].to_string())
        } else {
            (UNKNOWN.to_string(), UNKNOWN.to_string())
        };
        let dirty = match dirty.trim() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        };
        Self {
            version: version.to_string(),
            commit,
            commit_short,
            ferrohost_commit: None,
            dirty,
            build_time_unix: build_time.trim().parse().ok(),
            source: SOURCE_BUILD.to_string(),
            release_id: release_id
                .map(str::trim)
                .filter(|s| !s.is_empty() && dirty == Some(false))
                .map(str::to_string),
        }
    }

    /// Attach the checked-out FerroHost commit if the build script supplied a full hash.
    pub fn with_ferrohost_commit(mut self, commit: Option<&str>) -> Self {
        self.ferrohost_commit = commit.and_then(commit_hash).map(str::to_owned);
        self
    }

    /// Whether the commit is known.
    pub fn commit_known(&self) -> bool {
        self.commit != UNKNOWN
    }

    /// The parenthesised build note of a version line: `abc123456789`, `abc123456789, dirty`,
    /// `unknown commit`; a dirty state git could not read is `dirty unknown`.
    pub fn note(&self) -> String {
        let mut parts = Vec::new();
        if self.commit_known() {
            parts.push(self.commit_short.clone());
            match self.dirty {
                Some(true) => parts.push("dirty".to_string()),
                Some(false) => {}
                None => parts.push("dirty unknown".to_string()),
            }
        } else {
            parts.push("unknown commit".to_string());
        }
        if let Some(id) = &self.release_id {
            parts.push(format!("release {id}"));
        }
        parts.join(", ")
    }

    /// The one human line: `fl 0.1.0 (abc123456789, dirty)`.
    pub fn human_line(&self, name: &str) -> String {
        format!("{name} {} ({})", self.version, self.note())
    }

    /// `name` plus the build fields, as the JSON object `--version --json` prints.
    pub fn to_json(&self, name: &str) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        if let serde_json::Value::Object(o) = &mut v {
            o.insert("name".into(), name.into());
        }
        v
    }
}

/// The [`BuildInfo`] of the crate that expands it, from the `FL_BUILD_*` values its
/// `build.rs` (`stamp::emit`) set. A crate with no such build script does not
/// compile.
#[macro_export]
macro_rules! build_info {
    () => {
        $crate::build_info::BuildInfo::from_stamp(
            env!("CARGO_PKG_VERSION"),
            env!("FL_BUILD_COMMIT"),
            env!("FL_BUILD_DIRTY"),
            env!("FL_BUILD_TIME"),
            option_env!("FL_RELEASE_ID"),
        )
        .with_ferrohost_commit(option_env!("FL_BUILD_FERROHOST_COMMIT"))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const C: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn a_clean_stamp_parses() {
        let b = BuildInfo::from_stamp("0.1.0", C, "false", "1700000000", None);
        assert_eq!(b.commit, C);
        assert_eq!(b.commit_short, "0123456789ab");
        assert_eq!(
            (b.dirty, b.build_time_unix, b.release_id.as_deref()),
            (Some(false), Some(1_700_000_000), None)
        );
        assert_eq!(b.source, "source-build");
        assert_eq!(b.human_line("fl"), "fl 0.1.0 (0123456789ab)");
    }

    #[test]
    fn a_dirty_tree_says_dirty_and_is_still_a_source_build() {
        let b = BuildInfo::from_stamp("0.1.0", C, "true", "1", None);
        assert_eq!(b.dirty, Some(true));
        assert_eq!(b.source, SOURCE_BUILD);
        assert_eq!(b.human_line("fl"), "fl 0.1.0 (0123456789ab, dirty)");
    }

    #[test]
    fn unknown_and_malformed_stamps_degrade_without_failing() {
        let b = BuildInfo::from_stamp("0.1.0", "unknown", "unknown", "unknown", None);
        assert_eq!(
            (
                b.commit.as_str(),
                b.commit_short.as_str(),
                b.dirty,
                b.build_time_unix
            ),
            ("unknown", "unknown", None, None)
        );
        assert_eq!(b.human_line("fl"), "fl 0.1.0 (unknown commit)");
        // A short or upper-case "commit" is not one.
        for bad in ["", "abc", &C.to_uppercase(), &format!("{C}ff")] {
            let b = BuildInfo::from_stamp("0.1.0", bad, "maybe", "-5", None);
            assert_eq!(
                (b.commit.as_str(), b.dirty, b.build_time_unix),
                ("unknown", None, None)
            );
        }
        // A commit with no readable dirty flag is shown as such, not as clean.
        let b = BuildInfo::from_stamp("0.1.0", C, "unknown", "1", None);
        assert_eq!(b.note(), "0123456789ab, dirty unknown");
    }

    #[test]
    fn a_release_id_is_shown_but_the_source_stays_a_source_build() {
        let b = BuildInfo::from_stamp("0.1.0", C, "false", "1", Some(" 2026.11.1 "));
        assert_eq!(b.release_id.as_deref(), Some("2026.11.1"));
        assert_eq!(b.source, SOURCE_BUILD);
        assert_eq!(b.note(), "0123456789ab, release 2026.11.1");
        assert_eq!(
            BuildInfo::from_stamp("0.1.0", C, "false", "1", Some(" ")).release_id,
            None
        );
    }

    #[test]
    fn a_dirty_or_unknown_tree_never_reports_a_release_id() {
        for dirty in ["true", "unknown", "", "maybe"] {
            let b = BuildInfo::from_stamp("0.1.0", C, dirty, "1", Some("2026.11.1"));
            assert_eq!(b.release_id, None, "dirty={dirty:?}");
            assert_eq!(b.source, SOURCE_BUILD);
            assert!(!b.note().contains("release"), "{}", b.note());
        }
        assert_eq!(b_release("false"), Some("2026.11.1".to_string()));
    }

    fn b_release(dirty: &str) -> Option<String> {
        BuildInfo::from_stamp("0.1.0", C, dirty, "1", Some("2026.11.1")).release_id
    }

    #[test]
    fn json_has_every_key_and_round_trips() {
        let b = BuildInfo::from_stamp("0.1.0", C, "true", "42", None);
        let v = b.to_json("fl");
        assert_eq!(
            v,
            json!({
                "name": "fl",
                "version": "0.1.0",
                "commit": C,
                "commit_short": "0123456789ab",
                "dirty": true,
                "build_time_unix": 42,
                "source": "source-build",
                "release_id": null,
            })
        );
        let back: BuildInfo = serde_json::from_value(v).unwrap();
        assert_eq!(back, b);
        // Unknowns serialise as null, not as missing keys.
        let u = BuildInfo::from_stamp("0.1.0", "x", "x", "x", None).to_json("fl");
        assert_eq!(u["dirty"], json!(null));
        assert_eq!(u["build_time_unix"], json!(null));
    }

    #[test]
    fn json_reports_a_valid_ferrohost_commit_without_changing_the_human_line() {
        let b = BuildInfo::from_stamp("0.1.0", C, "true", "42", None);
        for child in ["a".repeat(40), "b".repeat(64)] {
            let stamped = b.clone().with_ferrohost_commit(Some(&child));
            let v = stamped.to_json("fl");
            assert_eq!(v["ferrohost_commit"], child);
            assert_eq!(v["commit"], C);
            assert_eq!(stamped.human_line("fl"), b.human_line("fl"));
            let back: BuildInfo = serde_json::from_value(v).unwrap();
            assert_eq!(back, stamped);
        }
        for child in [None, Some("unknown"), Some("abc"), Some(&C.to_uppercase())] {
            let v = b.clone().with_ferrohost_commit(child).to_json("fl");
            assert!(v.get("ferrohost_commit").is_none(), "{v}");
        }
    }
}
