fn main() {
    println!("cargo:rerun-if-changed=assets/stash.ico");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    winresource::WindowsResource::new()
        .set_icon("assets/stash.ico")
        .set_manifest_file("assets/app.manifest")
        .compile()
        .expect("embedding the app resources");
}
