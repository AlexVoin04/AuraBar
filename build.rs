use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=resources/aurabar.uiaccess.manifest");

    let uiaccess_enabled = env::var_os("CARGO_FEATURE_UIACCESS").is_some();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if uiaccess_enabled && target_env == "msvc" {
        let manifest_dir = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
        let manifest_path = manifest_dir.join("resources").join("aurabar.uiaccess.manifest");
        assert!(
            manifest_path.is_file(),
            "Missing UIAccess manifest file: {}",
            manifest_path.display()
        );

        // Apply only to the `aurabar` binary target so `cargo test --lib --features uiaccess`
        // can execute unsigned library unit tests normally.
        println!("cargo:rustc-link-arg-bin=aurabar=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bin=aurabar=/MANIFESTUAC:NO");
        println!(
            "cargo:rustc-link-arg-bin=aurabar=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
    }
}
