fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    println!("cargo:rerun-if-changed=assets/app.manifest");
    println!("cargo:rerun-if-changed=assets/banners.ico");
    println!("cargo:rerun-if-changed=assets/banners-paused.ico");
    // Icon 1 is the app icon; icon 2 is the tray's paused state (src/platform/tray.rs).
    winresource::WindowsResource::new()
        .set_manifest_file("assets/app.manifest")
        .set_icon("assets/banners.ico")
        .set_icon_with_id("assets/banners-paused.ico", "2")
        .compile()
        .expect("embedding the app manifest");
}
