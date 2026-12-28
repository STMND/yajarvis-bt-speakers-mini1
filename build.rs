use std::env;

fn main() {
    println!("cargo::rustc-check-cfg=cfg(bundled_bsa_bridge)");
    println!("cargo:rerun-if-env-changed=MINI1_BSA_BRIDGE_PATH");
    if let Ok(path) = env::var("MINI1_BSA_BRIDGE_PATH") {
        if !path.trim().is_empty() {
            println!("cargo:rerun-if-changed={path}");
            println!("cargo:rustc-cfg=bundled_bsa_bridge");
        }
    }
}
