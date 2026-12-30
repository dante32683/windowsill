fn main() {
    println!("cargo:rerun-if-changed=vendor/sdk3");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        cc::Build::new()
            .file("vendor/sdk3/src/Everything3.c")
            .define("EVERYTHING3_LIB", None)
            .warnings(false)
            .compile("everything_sdk3");
        println!("cargo:rustc-link-lib=user32");
        println!("cargo:rustc-link-lib=shell32");
        println!("cargo:rustc-link-lib=ole32");
        println!("cargo:rustc-link-lib=oleaut32");
        println!("cargo:rerun-if-changed=assets/scout.ico");
        println!("cargo:rerun-if-changed=assets/app.manifest");
        winresource::WindowsResource::new()
            .set_icon("assets/scout.ico")
            .set_manifest_file("assets/app.manifest")
            .compile()
            .expect("embedding the app resources");
    }
}
