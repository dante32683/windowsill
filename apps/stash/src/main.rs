#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// The public Stash: clipboard history with no extension.
fn main() {
    stash::main(None);
}
