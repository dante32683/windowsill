fn main() {
    println!("cargo:rerun-if-changed=assets/peep.ico");
    println!("cargo:rerun-if-changed=assets/app.manifest");
    let mut resources = winresource::WindowsResource::new();
    // The manifest is required: the uiAccess install patches it (`assets/app.manifest`).
    resources.set_manifest_file("assets/app.manifest");
    if std::path::Path::new("assets/peep.ico").exists() {
        resources.set_icon("assets/peep.ico");
    }
    resources.compile().expect("embedding the app resources");
}
