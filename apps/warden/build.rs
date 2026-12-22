//! Compiles the `PipeWire` stream shim against the system `libpipewire-0.3`, `gbm` and `libdrm`
//! headers discovered through `pkg-config`.
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=src/screencast/pipewire_shim.c");
    println!("cargo:rerun-if-changed=src/screencast/pipewire_shim.h");

    let cflags = pkg_config("--cflags", &["libpipewire-0.3", "gbm", "libdrm"]);
    let libs = pkg_config("--libs", &["libpipewire-0.3", "gbm", "libdrm"]);

    let mut build = cc::Build::new();
    build
        .file("src/screencast/pipewire_shim.c")
        .warnings(true)
        .extra_warnings(true)
        .flag_if_supported("-Wno-unused-parameter");
    for flag in cflags.split_whitespace() {
        build.flag(flag);
    }
    build.compile("floaters_warden_pipewire");

    for token in libs.split_whitespace() {
        if let Some(lib) = token.strip_prefix("-l") {
            println!("cargo:rustc-link-lib={lib}");
        } else if let Some(dir) = token.strip_prefix("-L") {
            println!("cargo:rustc-link-search=native={dir}");
        }
    }
}

fn pkg_config(mode: &str, packages: &[&str]) -> String {
    let output = Command::new("pkg-config")
        .arg(mode)
        .args(packages)
        .output()
        .expect("pkg-config must be installed to build floaters-warden");
    assert!(
        output.status.success(),
        "pkg-config {mode} {packages:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("pkg-config output is UTF-8")
}
