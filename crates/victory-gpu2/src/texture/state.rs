//! The state model of card-written textures (platform-free, tested
//! natively): state follows the title's own barriers, plus a **stitch** at
//! submission.
//!
//! - While a list is translated (2.8, on a translation worker), every
//!   barrier the title records on a texture and every use it makes without
//!   one goes into the list's [`ListStates`]: the state each subresource must
//!   be in when the list starts (its **entry**: the "before" of its first
//!   barrier, or the state of its first use) and the state the list leaves it
//!   in (its **exit**: the "after" of its last barrier).
//! - At submission the line asks [`Current::stitch`] for the barriers that
//!   take every subresource from the state the lists sent before left it in
//!   to the entry of this list, and the stitch then takes the list's exits as
//!   current. One host queue runs everything in order, so "sent before" is
//!   the truth on the card when this list starts. The stitch is a lookup per
//!   texture the list names: it is "stitch" work of the submit thread, not
//!   per-draw tracking.
//!
//! States are the host's resource state bits ([`super::desc::state`]); the
//! title's console states are made host states (`desc::initial_state`)
//! before they get here. A subresource index of [`ALL`] stands for every
//! subresource of the texture.

use std::collections::HashMap;

/// Host resource states (the legacy bits) the model and the texture module
/// use.
pub mod host {
    pub const COMMON: u32 = 0;
    pub const RENDER_TARGET: u32 = 0x4;
    pub const UNORDERED_ACCESS: u32 = 0x8;
    pub const DEPTH_WRITE: u32 = 0x10;
    pub const DEPTH_READ: u32 = 0x20;
    pub const NON_PIXEL_SHADER_RESOURCE: u32 = 0x40;
    pub const PIXEL_SHADER_RESOURCE: u32 = 0x80;
    pub const SHADER_RESOURCE: u32 = NON_PIXEL_SHADER_RESOURCE | PIXEL_SHADER_RESOURCE;
    pub const COPY_DEST: u32 = 0x400;
    pub const COPY_SOURCE: u32 = 0x800;
}

/// Every subresource of a texture.
pub const ALL: u32 = u32::MAX;

/// A texture as the state model knows it (the title resource's address, or
/// any key unique per host texture).
pub type Texture = usize;

/// A texture's states: one for all of its subresources, or some apart.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct States {
    /// The state of every subresource not in `apart`.
    pub all: Option<u32>,
    pub apart: HashMap<u32, u32>,
}

impl States {
    fn of(&self, sub: u32) -> Option<u32> {
        self.apart.get(&sub).copied().or(self.all)
    }

    fn set(&mut self, sub: u32, state: u32) {
        if sub == ALL {
            self.all = Some(state);
            self.apart.clear();
        } else {
            self.apart.insert(sub, state);
        }
    }

}

/// What one list does to texture states (made at its translation).
#[derive(Clone, Debug, Default)]
pub struct ListStates {
    pub entry: HashMap<Texture, States>,
    pub exit: HashMap<Texture, States>,
}

impl ListStates {
    /// A barrier the title recorded: `sub` from `before` to `after`.
    pub fn barrier(&mut self, texture: Texture, sub: u32, before: u32, after: u32) {
        self.first(texture, sub, before);
        // After a barrier on all, every subresource is in `after`.
        self.exit.entry(texture).or_default().set(sub, after);
    }

    /// A use of `sub` in `state` with no barrier before it in this list: the
    /// list needs it in `state` at its start if nothing in it changed it yet,
    /// and the use leaves it as it found it.
    pub fn used(&mut self, texture: Texture, sub: u32, state: u32) {
        self.first(texture, sub, state);
        let x = self.exit.entry(texture).or_default();
        if sub == ALL {
            // Subresources this list changed keep their state; the others
            // are in `state`.
            if x.all.is_none() {
                x.all = Some(state);
            }
        } else if x.of(sub).is_none() {
            x.apart.insert(sub, state);
        }
    }

    /// The entry of `sub` (for [`ALL`]: of every subresource not met yet),
    /// if nothing in this list met it before.
    fn first(&mut self, texture: Texture, sub: u32, state: u32) {
        let changed = self.exit.get(&texture);
        if sub == ALL {
            // Subresources met before keep their entries; if the list already
            // set all of them, none is left to enter.
            if changed.is_some_and(|x| x.all.is_some()) {
                return;
            }
            let e = self.entry.entry(texture).or_default();
            if e.all.is_none() {
                e.all = Some(state);
            }
            return;
        }
        if changed.is_some_and(|x| x.of(sub).is_some()) {
            return;
        }
        let e = self.entry.entry(texture).or_default();
        if e.of(sub).is_none() {
            e.apart.insert(sub, state);
        }
    }
}

/// One barrier the stitch adds: `sub` of `texture` from `before` to `after`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stitch {
    pub texture: Texture,
    pub sub: u32,
    pub before: u32,
    pub after: u32,
}

/// The states every texture is in after everything sent so far (the submit
/// thread's; one host queue runs in order).
#[derive(Debug, Default)]
pub struct Current {
    states: HashMap<Texture, States>,
}

impl Current {
    /// A texture made in `state` (all subresources).
    pub fn made(&mut self, texture: Texture, state: u32) {
        self.states.insert(texture, States { all: Some(state), apart: HashMap::new() });
    }

    /// A texture gone.
    pub fn gone(&mut self, texture: Texture) {
        self.states.remove(&texture);
    }

    /// The state of `sub` of `texture` now (`None`: never made here).
    pub fn of(&self, texture: Texture, sub: u32) -> Option<u32> {
        self.states.get(&texture).and_then(|s| s.of(sub))
    }

    /// Something outside the lists moved `sub` of `texture` to `state` (an
    /// upload, a present, the bench), with its own barriers.
    pub fn set(&mut self, texture: Texture, sub: u32, state: u32) {
        self.states.entry(texture).or_default().set(sub, state);
    }

    /// The barriers that bring every texture `list` names to its entry
    /// states, then the list's exits taken as current. A texture never made
    /// here (unknown state) is taken as already in its entry state.
    /// `subresources(texture)`: how many it has, to stitch an [`ALL`] entry
    /// against states kept apart.
    pub fn stitch(&mut self, list: &ListStates, subresources: impl Fn(Texture) -> u32) -> Vec<Stitch> {
        let mut out = Vec::new();
        for (&texture, entry) in &list.entry {
            let Some(now) = self.states.get(&texture) else { continue };
            let n = subresources(texture);
            let wanted = |sub: u32| entry.of(sub);
            match (now.apart.is_empty(), entry.apart.is_empty(), now.all, entry.all) {
                // Both whole: one barrier for all, if they differ.
                (true, true, Some(a), Some(b)) => {
                    if a != b {
                        out.push(Stitch { texture, sub: ALL, before: a, after: b });
                    }
                }
                _ => {
                    for sub in 0..n {
                        let (Some(a), Some(b)) = (now.of(sub), wanted(sub)) else { continue };
                        if a != b {
                            out.push(Stitch { texture, sub, before: a, after: b });
                        }
                    }
                }
            }
        }
        for (&texture, exit) in &list.exit {
            let s = self.states.entry(texture).or_default();
            if let Some(all) = exit.all {
                s.set(ALL, all);
            }
            for (&sub, &state) in &exit.apart {
                s.set(sub, state);
            }
        }
        out.sort_by_key(|s| (s.texture, s.sub));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::texture::desc::state::*;

    #[test]
    fn a_list_that_starts_where_the_last_ended_needs_no_stitch() {
        let mut c = Current::default();
        c.made(1, COMMON);
        let mut a = ListStates::default();
        a.barrier(1, ALL, COMMON, RENDER_TARGET);
        a.barrier(1, ALL, RENDER_TARGET, SHADER_RESOURCE);
        assert!(c.stitch(&a, |_| 1).is_empty());
        assert_eq!(c.of(1, 0), Some(SHADER_RESOURCE));
        let mut b = ListStates::default();
        b.barrier(1, ALL, SHADER_RESOURCE, COPY_SOURCE);
        assert!(c.stitch(&b, |_| 1).is_empty());
        assert_eq!(c.of(1, 0), Some(COPY_SOURCE));
    }

    #[test]
    fn a_list_recorded_before_the_other_ran_is_stitched() {
        // Two lists recorded alike, each expecting COMMON: the second is
        // stitched from where the first left the texture.
        let mut c = Current::default();
        c.made(7, COMMON);
        let mut l = ListStates::default();
        l.barrier(7, ALL, COMMON, RENDER_TARGET);
        assert!(c.stitch(&l, |_| 1).is_empty());
        let s = c.stitch(&l, |_| 1);
        assert_eq!(s, vec![Stitch { texture: 7, sub: ALL, before: RENDER_TARGET, after: COMMON }]);
        assert_eq!(c.of(7, 0), Some(RENDER_TARGET));
    }

    #[test]
    fn subresources_apart_are_stitched_one_by_one() {
        let mut c = Current::default();
        c.made(3, SHADER_RESOURCE);
        // A list writes mip 1 as a target, leaves it a shader resource.
        let mut l = ListStates::default();
        l.barrier(3, 1, SHADER_RESOURCE, RENDER_TARGET);
        assert!(c.stitch(&l, |_| 4).is_empty());
        assert_eq!((c.of(3, 0), c.of(3, 1)), (Some(SHADER_RESOURCE), Some(RENDER_TARGET)));
        // The next list wants all of it a shader resource: only mip 1 moves.
        let mut m = ListStates::default();
        m.used(3, ALL, SHADER_RESOURCE);
        let s = c.stitch(&m, |_| 4);
        assert_eq!(s, vec![Stitch { texture: 3, sub: 1, before: RENDER_TARGET, after: SHADER_RESOURCE }]);
        assert_eq!(c.of(3, 1), Some(SHADER_RESOURCE));
    }

    #[test]
    fn a_use_after_a_barrier_does_not_change_the_entry() {
        let mut l = ListStates::default();
        l.barrier(5, 0, COMMON, UNORDERED_ACCESS);
        l.used(5, 0, UNORDERED_ACCESS);
        l.used(5, 2, SHADER_RESOURCE);
        assert_eq!(l.entry[&5].of(0), Some(COMMON));
        assert_eq!(l.entry[&5].of(2), Some(SHADER_RESOURCE));
        assert_eq!(l.exit[&5].of(0), Some(UNORDERED_ACCESS));
        // A second barrier's "before" is the list's own business, not its entry.
        l.barrier(5, 0, UNORDERED_ACCESS, COPY_SOURCE);
        assert_eq!(l.entry[&5].of(0), Some(COMMON));
        assert_eq!(l.exit[&5].of(0), Some(COPY_SOURCE));
    }

    #[test]
    fn a_use_of_all_after_one_subresource_enters_the_others() {
        // A mip pass: level 0 to target and back, then all of it read.
        let mut l = ListStates::default();
        l.barrier(4, 0, SHADER_RESOURCE, RENDER_TARGET);
        l.barrier(4, 0, RENDER_TARGET, SHADER_RESOURCE);
        l.used(4, ALL, SHADER_RESOURCE);
        assert_eq!((l.entry[&4].of(0), l.entry[&4].of(3)), (Some(SHADER_RESOURCE), Some(SHADER_RESOURCE)));
        assert_eq!((l.exit[&4].of(0), l.exit[&4].of(3)), (Some(SHADER_RESOURCE), Some(SHADER_RESOURCE)));
        // An earlier list left all of it a target: every level is stitched.
        let mut c = Current::default();
        c.made(4, RENDER_TARGET);
        let s = c.stitch(&l, |_| 4);
        assert_eq!(s.len(), 4, "{s:?}");
        assert!(s.iter().all(|x| x.before == RENDER_TARGET && x.after == SHADER_RESOURCE));
        // A barrier on all after one on a level: the others enter in its "before".
        let mut m = ListStates::default();
        m.barrier(4, 1, SHADER_RESOURCE, COPY_SOURCE);
        m.barrier(4, ALL, COPY_SOURCE, RENDER_TARGET);
        assert_eq!((m.entry[&4].of(1), m.entry[&4].of(0)), (Some(SHADER_RESOURCE), Some(COPY_SOURCE)));
        assert_eq!((m.exit[&4].of(1), m.exit[&4].of(2)), (Some(RENDER_TARGET), Some(RENDER_TARGET)));
    }

    #[test]
    fn unknown_textures_are_taken_as_they_are_wanted() {
        let mut c = Current::default();
        let mut l = ListStates::default();
        l.barrier(9, ALL, DEPTH_WRITE, DEPTH_READ);
        assert!(c.stitch(&l, |_| 1).is_empty());
        assert_eq!(c.of(9, 0), Some(DEPTH_READ), "and known from then on");
        c.gone(9);
        assert_eq!(c.of(9, 0), None);
    }
}
