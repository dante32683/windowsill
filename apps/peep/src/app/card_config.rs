//! What Peep asks of the shared preview card (`preview_card::Config`).

use super::{Event, SPARE_GFX, log, push};
use crate::{hook, settings};
use preview_card::{ActionSet, Config, Look};

/// The title row's actions Peep offers (`preview-card/docs/actions.md`): every one the card has.
pub(super) const ACTIONS: ActionSet = ActionSet::FILE;

/// What Peep wants of its card: the solid dark look, the keyboard unless the source is a file dialog, full screen,
/// the sizes in Peep's settings, and the graphics device kept warm between previews.
pub(super) fn card_config(activates: bool) -> Config {
    Config {
        reveal: None,
        look: Look::solid(),
        activates,
        full_screen: true,
        app_name: Some("Peep"),
        sizes: settings::card_sizes(),
        sized: Box::new(|slot, size| {
            if let Err(error) = settings::save_card_size(slot, size) {
                log(&format!("settings: couldn't save the card size: {error}"));
            }
        }),
        // Esc cancels a drag, but the keyboard hook claims Esc to close the preview, so it stands down for the drag.
        around_drag: Box::new(
            move |dragging| {
                if dragging { hook::set_showing(false, false) } else { hook::set_showing(true, !activates) }
            },
        ),
        keep_device: Some(SPARE_GFX),
        input: Box::new(|input| push(Event::Card(input))),
        actions: ACTIONS,
        log,
    }
}
