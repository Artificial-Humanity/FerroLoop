//! Stamps the build with the commit, the dirty flag and the build time. The logic is the
//! shared, tested `crates/core/build/stamp.rs`.

#[path = "../core/build/stamp.rs"]
mod stamp;

fn main() {
    // This package and every crate it builds from by path: their sources decide the dirty
    // flag and are what cargo reruns the script for (with `HEAD`). Cargo rebuilds the package
    // and its dependants whenever the script reruns, so the list is exactly the closure, no
    // wider; `crates/core/tests/build_stamp.rs` checks it against the `Cargo.toml` files.
    stamp::emit(&[
        ".",
        "../../components/FerroHost/adapters/antigravity/permission-syntax",
        "../../components/FerroHost/adapters/claude/settings-syntax",
        "../../components/FerroHost/adapters/claude/terminal",
        "../../components/FerroHost/adapters/claude/session-maintenance",
        "../../components/FerroHost/adapters/codex/config-syntax",
        "../../components/FerroHost/adapters/codex/permission-syntax",
        "../../components/FerroHost/adapters/grok/permission-syntax",
        "../../components/FerroHost/adapters/muse/permission-syntax",
        "../../components/FerroHost/adapters/tool-permission-syntax",
        "../../components/FerroHost/adapters/antigravity/mcp-target",
        "../../components/FerroHost/adapters/claude/mcp-target",
        "../../components/FerroHost/adapters/codex/mcp-target",
        "../../components/FerroHost/adapters/grok/mcp-target",
        "../../components/FerroHost/adapters/muse/mcp-target",
        "../../components/FerroHost/adapters/mcp-rendering",
        "../../components/FerroHost/contracts",
        "../core",
    ]);
}
