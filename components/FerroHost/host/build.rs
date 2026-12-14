//! Stamp the standalone daemon without depending on core or vendor libraries.
#[path = "../build/stamp.rs"]
mod stamp;

fn main() {
    stamp::emit(&[".", "../proto"]);
}
