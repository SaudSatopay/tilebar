fn main() {
    // tauri-build's own manifest only reaches the bin target; the lib unit-test exe
    // (which links tauri/wry) then fails to load (0xc0000139: Common-Controls v6
    // entry points). Embed the same manifest ourselves for every linked artifact.
    // The plain rustc-link-arg applies to the lib test harness too, and with
    // tauri-build's manifest disabled there is no duplicate resource.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{dir}\\app.manifest");
        println!("cargo:rerun-if-changed=app.manifest");
    }
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .windows_attributes(tauri_build::WindowsAttributes::new_without_app_manifest()),
    )
    .expect("failed to run tauri-build");
}
