//! What is left of the show-null stand-ins: off, every call does nothing.
//! LEAN-SWEEP: the callers in other modules are inlined by a later pass.

/// Never on. LEAN-SWEEP
pub(crate) fn on() -> bool {
    false
}

/// Why a texture slot would be null; the stand-in's colour.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Why {
    /// The host could not make the view: magenta.
    CannotMake = 0,
    /// Not made yet: waiting for the texture pass, a first use, or an
    /// upload (show-after): cyan.
    Waiting = 1,
    /// The texture pass refused it for room: yellow.
    Room = 2,
    /// Its memory is not mapped (streamed out): green.
    Away = 3,
    /// Any other null write (stale views, unmade slots): white.
    Other = 4,
}

pub(crate) const WHYS: usize = 5;

impl Why {
    /// RGBA8, alpha 1.
    pub(crate) fn rgba(self) -> [u8; 4] {
        match self {
            Why::CannotMake => [255, 0, 255, 255],
            Why::Waiting => [0, 255, 255, 255],
            Why::Room => [255, 255, 0, 255],
            Why::Away => [0, 255, 0, 255],
            Why::Other => [255, 255, 255, 255],
        }
    }
}

/// Texture slots left null, by why.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum Left {
    TitleNull = 0,
    Integer = 1,
    Kind = 2,
    NoDesc = 3,
    Failed = 4,
}

/// Runs `f`. LEAN-SWEEP
pub(crate) fn with<R>(_why: Why, _index: u32, f: impl FnOnce() -> R) -> R {
    f()
}

/// LEAN-SWEEP
pub(crate) fn context() -> (Why, u32) {
    (Why::Other, u32::MAX)
}

/// LEAN-SWEEP
pub(crate) fn painted(_why: Why, _index: u32) {}

/// LEAN-SWEEP
pub(crate) fn left(_why: Left) {}

/// LEAN-SWEEP
pub(crate) fn vertex_null(_title_none: u32, _not_found: u32) {}

/// Why a draw was dropped after its pipeline existed.
#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum DrawDrop {
    Index = 0,
    Bind = 1,
    Other = 2,
}

/// LEAN-SWEEP
pub(crate) fn dropped(_why: DrawDrop) {}

/// LEAN-SWEEP
pub(crate) fn line(_secs: f64) -> String {
    String::new()
}
