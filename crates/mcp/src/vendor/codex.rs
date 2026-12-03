//! Codex project MCP and its caller-owned trust checks.

use super::native::CODEX;
use super::{FileRefusal, Rendered, Vendor, VendorFile, VendorRefusal, open_project, toml_file};
use crate::catalog::{Server, VendorName};
use crate::project_paths::{read_bounded_file, resolve_git_project};
use ferrohost_codex_config_syntax::{project_trust_entry, trusted_project_key};
use ferrohost_codex_mcp_target::PROJECT_MCP_TARGET;
use std::path::{Path, PathBuf};

/// Canonical launch directory and the project entry that granted trust.
#[derive(Debug)]
pub struct CodexProjectTrust {
    pub cwd: PathBuf,
    pub trust_key: PathBuf,
}

/// Safe, actionable refusal; never contains configuration text.
#[derive(Debug, thiserror::Error)]
#[error(
    "Codex trust check for {cwd}: {reason} ({config_path}). To trust this project, add or correct in {config_path}:\n{entry}",
    entry = project_trust_entry(.key)
)]
pub struct CodexTrustError {
    cwd: PathBuf,
    config_path: PathBuf,
    key: PathBuf,
    reason: String,
}

/// Check explicit inputs without reading or changing process environment.
pub fn check_codex_project_trust(
    cwd: &Path,
    config_path: &Path,
) -> Result<CodexProjectTrust, CodexTrustError> {
    let mut error = CodexTrustError {
        cwd: cwd.into(),
        config_path: config_path.into(),
        key: cwd.into(),
        reason: String::new(),
    };
    let mut check = || -> Result<CodexProjectTrust, String> {
        let cwd = cwd
            .canonicalize()
            .map_err(|_| "cwd cannot be resolved".to_string())?;
        if !cwd.is_dir() {
            return Err("cwd is not a directory".into());
        }
        error.cwd = cwd.clone();
        let layout = resolve_git_project(&cwd).map_err(|why| {
            if let Some(project) = &why.worktree_root {
                error.key = project.clone();
            }
            why.to_string()
        })?;
        let project = layout.as_ref().map_or(&cwd, |layout| &layout.worktree_root);
        error.key = project.clone();
        let fallback = layout
            .as_ref()
            .and_then(|layout| layout.main_checkout_root.as_deref())
            .filter(|main| *main != project);
        let text = read_bounded_file(config_path, 1024 * 1024)?;
        let trust_key =
            trusted_project_key(&text, std::iter::once(project.as_path()).chain(fallback))?
                .to_path_buf();
        Ok(CodexProjectTrust { cwd, trust_key })
    };
    check().map_err(|reason| {
        error.reason = reason;
        error
    })
}

pub struct Codex;

impl Vendor for Codex {
    fn name(&self) -> VendorName {
        VendorName::Codex
    }

    fn title(&self) -> &'static str {
        PROJECT_MCP_TARGET.title
    }

    fn target(&self) -> &'static str {
        PROJECT_MCP_TARGET.path
    }

    fn render(&self, name: &str, server: &Server) -> Result<Rendered, VendorRefusal> {
        let fields = CODEX.render(name, server)?;
        Ok(toml_file::render(
            PROJECT_MCP_TARGET.layout.servers_key(),
            name,
            fields,
        ))
    }

    fn open(&self, path: &Path, bytes: Option<&[u8]>) -> Result<VendorFile, FileRefusal> {
        open_project(PROJECT_MCP_TARGET, path, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::{Codex, check_codex_project_trust};
    use crate::vendor::Vendor;
    use ferrohost_contracts::McpConfigValue::{List, Map, Text};
    use std::path::Path;

    fn trust_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        std::fs::create_dir(&cwd).unwrap();
        let config = dir.path().join("config.toml");
        (dir, cwd, config)
    }

    fn trust_entry(path: &Path, level: &str) -> String {
        format!(
            "[projects.{}]\ntrust_level = \"{}\"\n",
            toml::Value::String(path.display().to_string()),
            level
        )
    }

    #[test]
    fn trust_uses_canonical_cwd_or_nearest_git_root_not_an_arbitrary_ancestor() {
        let (_dir, cwd, config) = trust_fixture();
        std::fs::write(&config, trust_entry(&cwd, "trusted")).unwrap();
        assert_eq!(check_codex_project_trust(&cwd, &config).unwrap().cwd, cwd);
        let sub = cwd.join("sub");
        std::fs::create_dir(&sub).unwrap();
        assert!(check_codex_project_trust(&sub, &config).is_err());
        std::fs::create_dir(cwd.join(".git")).unwrap();
        let checked = check_codex_project_trust(&sub, &config).unwrap();
        assert_eq!(checked.cwd, sub);
        assert_eq!(checked.trust_key, cwd);
    }

    #[test]
    fn trust_worktree_fallback_never_overrides_an_existing_denial() {
        let (dir, cwd, config) = trust_fixture();
        let main = dir.path().join("main");
        let gitdir = main.join(".git/worktrees/branch");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(cwd.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        let fallback = trust_entry(&main, "trusted");
        std::fs::write(&config, &fallback).unwrap();
        assert_eq!(
            check_codex_project_trust(&cwd, &config).unwrap().trust_key,
            main
        );
        for own in [
            trust_entry(&cwd, "untrusted"),
            format!(
                "[projects.{}]\n",
                toml::Value::String(cwd.display().to_string())
            ),
        ] {
            std::fs::write(&config, format!("{own}\n{fallback}")).unwrap();
            assert!(check_codex_project_trust(&cwd, &config).is_err());
        }
    }

    #[test]
    fn trust_accepts_standalone_gitfiles_without_a_common_directory() {
        // Faithful layouts for `git init --separate-git-dir` and an absorbed
        // submodule: both own their objects/refs and have no commondir file.
        for relative_gitdir in ["../separate.git", "../super/.git/modules/project"] {
            let (_dir, cwd, config) = trust_fixture();
            let gitdir = cwd.join(relative_gitdir);
            std::fs::create_dir_all(gitdir.join("objects/info")).unwrap();
            std::fs::create_dir_all(gitdir.join("objects/pack")).unwrap();
            std::fs::create_dir_all(gitdir.join("refs/heads")).unwrap();
            std::fs::create_dir_all(gitdir.join("refs/tags")).unwrap();
            std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            std::fs::write(
                gitdir.join("config"),
                "[core]\nrepositoryformatversion = 0\nbare = false\n",
            )
            .unwrap();
            std::fs::write(cwd.join(".git"), format!("gitdir: {relative_gitdir}\n")).unwrap();
            let sub = cwd.join("src");
            std::fs::create_dir(&sub).unwrap();
            std::fs::write(&config, trust_entry(&cwd, "trusted")).unwrap();
            let checked = check_codex_project_trust(&sub, &config).unwrap();
            assert_eq!(checked.cwd, sub);
            assert_eq!(checked.trust_key, cwd);

            // No inferred trust from the separate gitdir or superproject.
            std::fs::write(
                &config,
                trust_entry(&gitdir.canonicalize().unwrap(), "trusted"),
            )
            .unwrap();
            assert!(check_codex_project_trust(&sub, &config).is_err());
            std::fs::write(&config, trust_entry(&cwd, "untrusted")).unwrap();
            assert!(check_codex_project_trust(&sub, &config).is_err());
        }
    }

    #[test]
    fn trust_rejects_malformed_linked_worktree_common_directory() {
        let (dir, cwd, config) = trust_fixture();
        let gitdir = dir.path().join("main/.git/worktrees/project");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(cwd.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(gitdir.join("gitdir"), cwd.join(".git").to_str().unwrap()).unwrap();
        std::fs::write(&config, trust_entry(&cwd, "trusted")).unwrap();
        // Missing optional commondir suppresses fallback, not explicit trust.
        assert_eq!(
            check_codex_project_trust(&cwd, &config).unwrap().trust_key,
            cwd
        );
        let common = gitdir.join("commondir");
        for bytes in [
            b"\n".to_vec(),
            b"missing-directory\n".to_vec(),
            b"HEAD\n".to_vec(),
            vec![0xff],
            vec![b'x'; 8193],
        ] {
            std::fs::write(&common, bytes).unwrap();
            assert!(check_codex_project_trust(&cwd, &config).is_err());
        }
        std::fs::remove_file(&common).unwrap();
        std::fs::create_dir(&common).unwrap();
        assert!(check_codex_project_trust(&cwd, &config).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn trust_rejects_unreadable_or_dangling_common_directory_metadata() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (dir, cwd, config) = trust_fixture();
        let gitdir = dir.path().join("main/.git/worktrees/project");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(cwd.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(gitdir.join("gitdir"), cwd.join(".git").to_str().unwrap()).unwrap();
        std::fs::write(&config, trust_entry(&cwd, "trusted")).unwrap();
        let common = gitdir.join("commondir");
        std::fs::write(&common, "../..\n").unwrap();
        std::fs::set_permissions(&common, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&common).is_err() {
            assert!(check_codex_project_trust(&cwd, &config).is_err());
        }
        std::fs::set_permissions(&common, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_file(&common).unwrap();
        symlink("missing-target", &common).unwrap();
        assert!(check_codex_project_trust(&cwd, &config).is_err());
    }

    #[test]
    fn trust_refusals_are_bounded_actionable_and_redacted() {
        let (_dir, cwd, config) = trust_fixture();
        for bytes in [
            b"secret = \"PRIVATE_TOKEN\n".to_vec(),
            vec![b'x'; 1024 * 1024 + 1],
            vec![0xff],
            Vec::new(),
        ] {
            std::fs::write(&config, bytes).unwrap();
            let err = check_codex_project_trust(&cwd, &config)
                .unwrap_err()
                .to_string();
            assert!(!err.contains("PRIVATE_TOKEN"));
            assert!(err.contains(cwd.to_str().unwrap()), "{err}");
            assert!(err.contains(config.to_str().unwrap()), "{err}");
            assert!(
                err.contains(&trust_entry(&cwd, "trusted").trim().to_string()),
                "{err}"
            );
        }
        std::fs::remove_file(&config).unwrap();
        assert!(check_codex_project_trust(&cwd, &config).is_err());
        std::fs::create_dir(&config).unwrap();
        assert!(check_codex_project_trust(&cwd, &config).is_err());
    }

    #[test]
    fn trust_accepts_the_config_byte_limit_and_refuses_one_more_byte() {
        let (_dir, cwd, config) = trust_fixture();
        let mut text = trust_entry(&cwd, "trusted");
        text.push('#');
        text.push_str(&"x".repeat(1024 * 1024 - text.len()));
        std::fs::write(&config, &text).unwrap();
        assert!(check_codex_project_trust(&cwd, &config).is_ok());
        text.push('x');
        std::fs::write(&config, &text).unwrap();
        assert!(
            check_codex_project_trust(&cwd, &config)
                .unwrap_err()
                .to_string()
                .contains("1048576 byte limit")
        );
    }

    #[cfg(unix)]
    #[test]
    fn trust_refuses_an_unreadable_config_and_canonicalizes_symlink_cwd() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let (dir, cwd, config) = trust_fixture();
        std::fs::write(&config, trust_entry(&cwd, "trusted")).unwrap();
        let link = dir.path().join("alias");
        symlink(&cwd, &link).unwrap();
        assert_eq!(check_codex_project_trust(&link, &config).unwrap().cwd, cwd);
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root can read mode-000 files; verify the actual read boundary where applicable.
        if std::fs::File::open(&config).is_err() {
            assert!(check_codex_project_trust(&cwd, &config).is_err());
        }
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn trust_rejects_bad_git_indirection_even_with_a_trusted_entry() {
        let (dir, cwd, config) = trust_fixture();
        std::fs::write(&config, trust_entry(&cwd, "trusted")).unwrap();
        let sub = cwd.join("src");
        std::fs::create_dir(&sub).unwrap();
        for text in ["PRIVATE_TOKEN".to_string(), "x".repeat(8193)] {
            std::fs::write(cwd.join(".git"), text).unwrap();
            let err = check_codex_project_trust(&sub, &config)
                .unwrap_err()
                .to_string();
            assert!(!err.contains("PRIVATE_TOKEN"));
            assert!(err.contains(trust_entry(&cwd, "trusted").trim()), "{err}");
        }
        let gitdir = dir.path().join("gitdir");
        std::fs::write(cwd.join(".git"), format!("gitdir: {}", gitdir.display())).unwrap();
        assert!(check_codex_project_trust(&cwd, &config).is_err());
        std::fs::write(&gitdir, "not a directory").unwrap();
        assert!(check_codex_project_trust(&cwd, &config).is_err());
        std::fs::remove_file(&gitdir).unwrap();
        std::fs::create_dir(&gitdir).unwrap();
        std::fs::write(gitdir.join("commondir"), "x".repeat(8193)).unwrap();
        assert!(check_codex_project_trust(&cwd, &config).is_err());
    }

    fn files_entry() -> super::Rendered {
        super::toml_file::render(
            super::PROJECT_MCP_TARGET.layout.servers_key(),
            "files",
            vec![
                ("command", Text("files-mcp")),
                ("env_vars", List(vec!["FILES_TOKEN"])),
            ],
        )
    }

    const COMMENTED: &str = r#"# Codex settings for this repository.
model = "o3"   # the default model

# A server someone added by hand.
[mcp_servers.theirs]
command = "their-tool"
args = [ "--fast" ]   # keep it quick

[mcp_servers.theirs.env]
MODE = "x"

# Profiles sit between the servers.
[profiles.fast]
model = "o4-mini"

# The docs server, as fl wrote it.
[mcp_servers.docs]
url = "https://old.example.com/mcp"
"#;

    #[test]
    fn codex_comments_and_layout_survive() {
        let mut file = Codex
            .open(Path::new("f"), Some(COMMENTED.as_bytes()))
            .unwrap();
        let theirs = file.entry("theirs").unwrap();
        let docs = super::toml_file::render(
            super::PROJECT_MCP_TARGET.layout.servers_key(),
            "docs",
            vec![
                ("url", Text("https://mcp.example.com/mcp")),
                ("bearer_token_env_var", Text("DOCS_TOKEN")),
                ("http_headers", Map(vec![("X-Client", "fl".into())])),
            ],
        );
        file.set("docs", &docs);
        file.set("files", &files_entry());
        let written = String::from_utf8(file.to_bytes()).unwrap();
        assert_eq!(
            written,
            r#"# Codex settings for this repository.
model = "o3"   # the default model

# A server someone added by hand.
[mcp_servers.theirs]
command = "their-tool"
args = [ "--fast" ]   # keep it quick

[mcp_servers.theirs.env]
MODE = "x"

# Profiles sit between the servers.
[profiles.fast]
model = "o4-mini"

# The docs server, as fl wrote it.
[mcp_servers.docs]
url = "https://mcp.example.com/mcp"
bearer_token_env_var = "DOCS_TOKEN"
http_headers = { X-Client = "fl" }

[mcp_servers.files]
command = "files-mcp"
env_vars = ["FILES_TOKEN"]
"#
        );
        let mut file = Codex
            .open(Path::new("f"), Some(written.as_bytes()))
            .unwrap();
        assert_eq!(file.entry("theirs").unwrap(), theirs);
        assert_eq!(file.names(), ["theirs", "docs", "files"]);
        assert!(file.remove("docs"));
        assert!(file.remove("files"));
        assert_eq!(
            String::from_utf8(file.to_bytes()).unwrap(),
            // The comment above an entry is the entry's, and goes with it.
            COMMENTED.replace(
                "\n# The docs server, as fl wrote it.\n[mcp_servers.docs]\n\
                 url = \"https://old.example.com/mcp\"\n",
                ""
            )
        );
    }

    #[test]
    fn a_first_entry_in_a_file_with_no_servers_goes_last() {
        let text = "model = \"o3\"\n\n[profiles.fast]\nmodel = \"o4-mini\"\n";
        let mut file = Codex.open(Path::new("f"), Some(text.as_bytes())).unwrap();
        file.set("files", &files_entry());
        assert_eq!(
            String::from_utf8(file.to_bytes()).unwrap(),
            format!(
                "{text}\n[mcp_servers.files]\ncommand = \"files-mcp\"\n\
                 env_vars = [\"FILES_TOKEN\"]\n"
            )
        );
    }

    #[test]
    fn a_codex_file_fl_cannot_read_as_a_table_of_servers_is_refused() {
        // A line of the file can hold a value, so the refusal quotes none.
        let cases: [(&[u8], &str); 4] = [
            (
                b"model = \"o3\"\n\ntoken = \"sk-live-4f9a\" x\n",
                "it is not valid TOML (line 3: ",
            ),
            (b"model = \"\xff\"\n", "it is not valid TOML (invalid utf-8"),
            (b"mcp_servers = 3\n", "`mcp_servers` is not a table"),
            (
                b"mcp_servers = { x = { command = \"x\" } }\n",
                "`mcp_servers` is not a table",
            ),
        ];
        for (text, problem) in cases {
            let err = Codex.open(Path::new("p/.codex/config.toml"), Some(text));
            let err = err.unwrap_err().to_string();
            assert!(!err.contains("sk-live-4f9a"), "{err}");
            assert!(
                err.starts_with(&format!("p/.codex/config.toml: {problem}")),
                "{err}"
            );
            assert!(
                err.ends_with("Fix it by hand, then run `fl mcp sync` again"),
                "{err}"
            );
        }
    }
}
