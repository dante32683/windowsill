fn main() {
    println!("cargo::rerun-if-changed=exports.def");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let output =
            std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo output directory"));
        let definitions = output.join("exports.def");
        // Build-script output is cached across the shared target's worktrees.
        // Keep the linker input there, so removing a source worktree cannot leave
        // a cached /DEF argument pointing at a directory that no longer exists.
        std::fs::write(&definitions, include_bytes!("exports.def"))
            .expect("write DLL export definitions");
        // OLE discovers these through GetProcAddress, never an import library.
        println!(
            "cargo::rustc-link-arg-cdylib=/DEF:{}",
            definitions.display()
        );
    }
}
