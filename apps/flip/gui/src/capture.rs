//! Rectangle type required by the copied Glimpse tooltip. Flip has no capture feature.
#[derive(Clone, Copy)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}
