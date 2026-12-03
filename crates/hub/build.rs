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
        "../../submodules/FerroHost/adapters/antigravity/attempt",
        "../../submodules/FerroHost/adapters/claude/attempt",
        "../../submodules/FerroHost/adapters/codex/attempt",
        "../../submodules/FerroHost/adapters/grok/attempt",
        "../../submodules/FerroHost/adapters/muse/attempt",
        "../../submodules/FerroHost/adapters/claude/terminal",
        "../../submodules/FerroHost/adapters/claude/session-maintenance",
        "../../submodules/FerroHost/adapters/codex/app-server-client",
        "../../submodules/FerroHost/adapters/codex/app-server-protocol",
        "../../submodules/FerroHost/adapters/codex/config-syntax",
        "../../submodules/FerroHost/adapters/codex/model-evidence",
        "../../submodules/FerroHost/adapters/codex/terminal",
        "../../submodules/FerroHost/adapters/grok/terminal",
        "../../submodules/FerroHost/adapters/lemonade/model-evidence",
        "../../submodules/FerroHost/adapters/lemonade/terminal",
        "../../submodules/FerroHost/adapters/muse/terminal",
        "../../submodules/FerroHost/adapters/ollama/model-evidence",
        "../../submodules/FerroHost/adapters/ollama/terminal",
        "../../submodules/FerroHost/adapters/antigravity/permission-syntax",
        "../../submodules/FerroHost/adapters/antigravity/connect-rpc",
        "../../submodules/FerroHost/adapters/antigravity/model-evidence",
        "../../submodules/FerroHost/adapters/antigravity/route-evidence",
        "../../submodules/FerroHost/adapters/antigravity/transcript-evidence",
        "../../submodules/FerroHost/adapters/claude/model-evidence",
        "../../submodules/FerroHost/adapters/claude/quota-evidence",
        "../../submodules/FerroHost/adapters/claude/route-evidence",
        "../../submodules/FerroHost/adapters/claude/transcript-evidence",
        "../../submodules/FerroHost/adapters/codex/route-evidence",
        "../../submodules/FerroHost/adapters/codex/transcript-evidence",
        "../../submodules/FerroHost/adapters/codex/usage-evidence",
        "../../submodules/FerroHost/adapters/grok/model-evidence",
        "../../submodules/FerroHost/adapters/grok/quota-evidence",
        "../../submodules/FerroHost/adapters/grok/route-evidence",
        "../../submodules/FerroHost/adapters/grok/transcript-evidence",
        "../../submodules/FerroHost/adapters/muse/route-evidence",
        "../../submodules/FerroHost/adapters/muse/model-evidence",
        "../../submodules/FerroHost/adapters/muse/quota-evidence",
        "../../submodules/FerroHost/adapters/muse/transcript-evidence",
        "../../submodules/FerroHost/adapters/claude/settings-syntax",
        "../../submodules/FerroHost/adapters/codex/permission-syntax",
        "../../submodules/FerroHost/adapters/grok/permission-syntax",
        "../../submodules/FerroHost/adapters/muse/permission-syntax",
        "../../submodules/FerroHost/adapters/antigravity/mcp-target",
        "../../submodules/FerroHost/adapters/claude/mcp-target",
        "../../submodules/FerroHost/adapters/codex/mcp-target",
        "../../submodules/FerroHost/adapters/grok/mcp-target",
        "../../submodules/FerroHost/adapters/muse/mcp-target",
        "../../submodules/FerroHost/adapters/mcp-rendering",
        "../../submodules/FerroHost/contracts",
        "../core",
        "../exec",
        "../gate",
        "../github",
        "../../submodules/FerroHost/proto",
        "../install",
        "../mcp",
        "../store",
        "../watch",
        "../wire",
    ]);
}
