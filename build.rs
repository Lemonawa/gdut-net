fn main() {
    println!("cargo:rerun-if-changed=src/tray/app-icon.res");

    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // Link the precompiled resource so cross-builds do not need rc.exe.
        let icon = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tray/app-icon.res");
        println!("cargo:rustc-link-arg-bin=gdut-net={}", icon.display());
    }
}
