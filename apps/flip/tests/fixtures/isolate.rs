//! Keeps a test binary's conversions out of the real `%LOCALAPPDATA%\Flip\encoding`: every test that converts
//! calls `encoding_root` first (`flip::isolate_registry_for_tests`, shared with preview-card's and Stash's tests).
use std::path::Path;

#[allow(dead_code)] // Not every test file that includes this needs it.
pub fn encoding_root() -> &'static Path {
    flip::isolate_registry_for_tests()
}
