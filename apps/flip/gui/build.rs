fn main() {
    println!("cargo:rerun-if-changed=../assets/flip.ico");
    println!("cargo:rerun-if-changed=../assets/app.manifest");
    winresource::WindowsResource::new()
        .set_icon("../assets/flip.ico")
        .set_manifest_file("../assets/app.manifest")
        .compile()
        .expect("embedding the app icon and manifest");
}
