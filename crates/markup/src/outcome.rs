//! Turns an error into the short words a small card or error row can show.

/// Longest reason worth printing on a small card.
pub const MAX_REASON: usize = 30;

/// Cuts an error down to a few plain words: "Access is denied. (os error 5)" becomes "Access is denied".
/// Returns None when nothing short and readable is left.
pub fn short_reason(error: &str) -> Option<String> {
    let first = error.lines().next().unwrap_or_default();
    let base = first.split(" (").next().unwrap_or_default();
    let base = base.trim().trim_end_matches('.').trim();
    if base.contains("0x") || base.contains("HRESULT") || base.starts_with("os error ") {
        return None;
    }
    (!base.is_empty() && base.chars().count() <= MAX_REASON).then(|| base.to_owned())
}

/// The Win32 error inside an `HRESULT`, when it is one (`HRESULT_FROM_WIN32` sets the facility to 7 and the severity bit).
pub fn win32_code(hresult: i32) -> Option<u32> {
    const WIN32_HRESULT_MASK: u32 = 0xFFFF_0000;
    const WIN32_HRESULT_PREFIX: u32 = 0x8007_0000;
    let bits = hresult as u32;
    (bits & WIN32_HRESULT_MASK == WIN32_HRESULT_PREFIX).then_some(bits & !WIN32_HRESULT_MASK)
}

/// User-facing failure boundary: keep full native details in the log.
pub fn failure(action: &str, error: &str) -> String {
    match short_reason(error) {
        Some(reason) => format!("Couldn't {action}: {reason}"),
        None => format!("Couldn't {action}"),
    }
}
