//! Key mapping the hosts share.

use peep_viewer::NavKey;
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_0, VK_ADD, VK_NUMPAD0, VK_OEM_MINUS, VK_OEM_PLUS, VK_SUBTRACT};

/// The zoom a Ctrl+key asks for: = or + (also on the numpad) in, - out, 0 back to fit. Peep reads it from its card's
/// keys; Scout and Stash forward these from their own windows to an open card.
pub fn zoom_key(vk: u16) -> Option<NavKey> {
    match vk {
        k if k == VK_OEM_PLUS.0 || k == VK_ADD.0 => Some(NavKey::ZoomIn),
        k if k == VK_OEM_MINUS.0 || k == VK_SUBTRACT.0 => Some(NavKey::ZoomOut),
        k if k == VK_0.0 || k == VK_NUMPAD0.0 => Some(NavKey::ZoomFit),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::VK_F;

    #[test]
    fn ctrl_plus_minus_and_zero_zoom() {
        assert_eq!(zoom_key(VK_OEM_PLUS.0), Some(NavKey::ZoomIn));
        assert_eq!(zoom_key(VK_ADD.0), Some(NavKey::ZoomIn));
        assert_eq!(zoom_key(VK_OEM_MINUS.0), Some(NavKey::ZoomOut));
        assert_eq!(zoom_key(VK_SUBTRACT.0), Some(NavKey::ZoomOut));
        assert_eq!(zoom_key(VK_0.0), Some(NavKey::ZoomFit));
        assert_eq!(zoom_key(VK_NUMPAD0.0), Some(NavKey::ZoomFit));
        assert_eq!(zoom_key(VK_F.0), None);
    }
}
