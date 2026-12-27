// Embed the app icon into the Windows binaries (standalone exe shows
// in Windows search / taskbar / shortcuts; VST3 dll gets it too).
// embed-resource drives rc.exe/windres and links the .res directly;
// CI verifies the .rsrc section exists in the built exe.
fn main() {
    // Build stamp for startup/session diagnostics: same-version
    // patch builds must be tellable apart in a sent log.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs()).unwrap_or(0);
    println!("cargo:rustc-env=LAUNCHING_REALITY_BUILD_STAMP={stamp}");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/app.rc");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // compile_for_everything: plain compile() only links binaries,
        // so the VST3 cdylib would ship without the icon.
        embed_resource::compile_for_everything("assets/app.rc", embed_resource::NONE);
    }
}
