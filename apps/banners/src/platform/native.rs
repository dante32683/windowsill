use super::registry::Key;
use banners::{
    lease::{NativeSettingsStore, NativeState},
    rules::notification_settings_key,
};
use windows::Win32::System::Registry::REG_DWORD;
pub struct RegistryStore;
impl NativeSettingsStore for RegistryStore {
    fn read(&mut self, notifier: &str) -> Result<NativeState, String> {
        let read = || -> windows::core::Result<NativeState> {
            let Some(key) = Key::open(&notification_settings_key(notifier))? else {
                return Ok(NativeState::absent());
            };
            Ok(NativeState {
                show_banner: key.dword("ShowBanner")?.map(|n| n as i32),
                sound_file: key.string("SoundFile")?,
            })
        };
        read().map_err(|e| format!("Read native settings for {notifier}: {e}"))
    }
    fn write(&mut self, notifier: &str, state: &NativeState) -> Result<(), String> {
        let key = Key::create(&notification_settings_key(notifier)).map_err(|e| e.to_string())?;
        let bytes = state.show_banner.map(i32::to_le_bytes);
        key.write(
            "ShowBanner",
            REG_DWORD,
            bytes.as_ref().map(|v| v.as_slice()),
        )
        .map_err(|e| e.to_string())?;
        key.set_string("SoundFile", state.sound_file.as_deref())
            .map_err(|e| e.to_string())?;
        super::paths::log(&format!("native settings for {notifier}: {state:?}"));
        Ok(())
    }
}

/// The sender's "important notifications" setting, which Windows keeps per app as
/// `AllowUrgentNotifications` = 1. Unreadable or absent reads as not allowed.
pub fn allows_important(notifier: &str) -> bool {
    Key::open(&notification_settings_key(notifier))
        .ok()
        .flatten()
        .and_then(|key| key.dword("AllowUrgentNotifications").ok().flatten())
        == Some(1)
}

// An ambiguous notifier stays native. For a known notifier, uncertain suppression
// must not hide a card: a possible double toast is preferable to a missed banner.
pub fn can_replace(source_ready: bool, notifier: Option<&str>) -> bool {
    source_ready && notifier.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_notifiers_show_cards_even_when_suppression_is_uncertain() {
        assert!(can_replace(true, Some("app")));
        assert!(!can_replace(false, Some("app")));
        assert!(!can_replace(true, None));
    }
}
