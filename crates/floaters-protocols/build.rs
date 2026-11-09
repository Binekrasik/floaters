//! The binding macros read the XML at expansion, which Cargo cannot see on its own.
fn main() {
    println!("cargo:rerun-if-changed=protocol");
}
