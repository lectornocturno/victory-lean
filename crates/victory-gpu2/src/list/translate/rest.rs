//! The resting-state convention for host textures in translated lists
//! (2.8; taken overnight, for the PM to confirm, in place of the submit-time
//! stitch of `texture::state`). shortcut: a title barrier in one list does
//! not carry into the next (the texture is at rest there again). Platform-free, tested natively.
//!
//! Every host texture rests in its `HostTexture::state` between host lists.
//! A host list moves a texture out of its rest at its first use (a title
//! barrier's "after", or the state a use needs) and back into it at the end
//! of the list (every piece of a recording is its own host list, so at the
//! end of every piece). So the state a list finds a texture in never
//! depends on which lists ran before it, and the submit thread records
//! nothing: no stitch at submission. The cost is a pair of transitions per
//! texture a list changes, against one for the stitch (measured at speed
//! check 1, not tuned before).
//!
//! The title's own barriers are read as "the texture must be in `after`
//! now" (their "before" is the console's view of it; ours is what this
//! model knows), so title barriers and uses are one thing here: [`Rest::need`].

use std::collections::HashMap;

/// Every subresource of a texture.
pub const ALL: u32 = u32::MAX;

/// One host transition: texture key, subresource (or [`ALL`]), before, after.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Move {
    pub texture: u32,
    pub sub: u32,
    pub before: u32,
    pub after: u32,
}

/// One texture's state in the open list.
#[derive(Clone, Debug)]
struct Track {
    rest: u32,
    /// The state of every subresource not in `apart`.
    all: u32,
    apart: HashMap<u32, u32>,
}

/// The textures a host list has moved out of their rest, by key.
#[derive(Debug, Default)]
pub struct Rest {
    tracks: HashMap<u32, Track>,
    /// Keys in first-use order (the moves back come out in a fixed order).
    order: Vec<u32>,
}

impl Rest {
    /// `texture` (resting in `rest`) must be in `state` for subresource
    /// `sub` ([`ALL`]: every one): the transitions that put it there, in
    /// order. None if it already is.
    pub fn need(&mut self, texture: u32, rest: u32, sub: u32, state: u32) -> Vec<Move> {
        let t = self.tracks.entry(texture).or_insert_with(|| Track { rest, all: rest, apart: HashMap::new() });
        if !self.order.contains(&texture) {
            self.order.push(texture);
        }
        let mut out = Vec::new();
        if sub == ALL {
            // Subresources apart first come to the common state one by one,
            // so that one transition of all of them has one "before".
            let mut apart: Vec<(u32, u32)> = t.apart.drain().collect();
            apart.sort_unstable();
            for (s, before) in apart {
                if before != t.all {
                    out.push(Move { texture, sub: s, before, after: t.all });
                }
            }
            if t.all != state {
                out.push(Move { texture, sub: ALL, before: t.all, after: state });
                t.all = state;
            }
            return out;
        }
        let before = t.apart.get(&sub).copied().unwrap_or(t.all);
        if before != state {
            out.push(Move { texture, sub, before, after: state });
        }
        if state == t.all {
            t.apart.remove(&sub);
        } else {
            t.apart.insert(sub, state);
        }
        out
    }

    /// The state `sub` of `texture` is in now (its rest if this list has
    /// not moved it).
    pub fn state(&self, texture: u32, rest: u32, sub: u32) -> u32 {
        self.tracks.get(&texture).map_or(rest, |t| t.apart.get(&sub).copied().unwrap_or(t.all))
    }

    /// The end of a host list: every texture back to its rest, and the
    /// model empty for the next list.
    pub fn end(&mut self) -> Vec<Move> {
        let mut out = Vec::new();
        for texture in std::mem::take(&mut self.order) {
            let Some(t) = self.tracks.remove(&texture) else { continue };
            let mut apart: Vec<(u32, u32)> = t.apart.into_iter().collect();
            apart.sort_unstable();
            if t.all == t.rest {
                for (sub, before) in apart {
                    if before != t.rest {
                        out.push(Move { texture, sub, before, after: t.rest });
                    }
                }
            } else {
                // The ones apart join the others first, so that the move of
                // all has one "before".
                for (sub, before) in apart {
                    if before != t.all {
                        out.push(Move { texture, sub, before, after: t.all });
                    }
                }
                out.push(Move { texture, sub: ALL, before: t.all, after: t.rest });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RT: u32 = 0x4;
    const SR: u32 = 0xc0;
    const COPY: u32 = 0x800;

    /// Applies moves to a per-subresource model of `subs` subresources and
    /// checks every "before" is true.
    fn apply(states: &mut HashMap<u32, Vec<u32>>, moves: &[Move]) {
        for m in moves {
            let s = states.get_mut(&m.texture).expect("known texture");
            if m.sub == ALL {
                for (i, x) in s.iter_mut().enumerate() {
                    assert_eq!(*x, m.before, "sub {i} of {} is not in the before of a move of all", m.texture);
                    *x = m.after;
                }
            } else {
                let x = &mut s[m.sub as usize];
                assert_eq!(*x, m.before, "sub {} of {}", m.sub, m.texture);
                *x = m.after;
            }
        }
    }

    #[test]
    fn a_list_leaves_every_texture_at_rest() {
        let mut r = Rest::default();
        let mut model: HashMap<u32, Vec<u32>> = [(7, vec![RT; 5]), (9, vec![SR; 3])].into_iter().collect();
        let mut moves = r.need(7, RT, ALL, SR);
        moves.extend(r.need(7, RT, 3, COPY));
        moves.extend(r.need(9, SR, 1, RT));
        moves.extend(r.need(9, SR, 1, RT));
        apply(&mut model, &moves);
        assert_eq!(model[&7], vec![SR, SR, SR, COPY, SR]);
        assert_eq!(r.state(7, RT, 3), COPY);
        assert_eq!(r.state(7, RT, 0), SR);
        let back = r.end();
        apply(&mut model, &back);
        assert_eq!(model[&7], vec![RT; 5]);
        assert_eq!(model[&9], vec![SR; 3]);
        assert!(r.end().is_empty(), "the model is empty after the end");
    }

    #[test]
    fn a_use_in_the_rest_state_moves_nothing() {
        let mut r = Rest::default();
        assert!(r.need(1, RT, ALL, RT).is_empty());
        assert!(r.need(1, RT, 0, RT).is_empty());
        assert!(r.end().is_empty());
    }

    #[test]
    fn a_move_of_all_after_single_ones_has_one_before() {
        let mut r = Rest::default();
        let mut model: HashMap<u32, Vec<u32>> = [(2, vec![SR; 4])].into_iter().collect();
        let mut moves = r.need(2, SR, 1, RT);
        moves.extend(r.need(2, SR, 2, COPY));
        moves.extend(r.need(2, SR, ALL, RT));
        apply(&mut model, &moves);
        assert_eq!(model[&2], vec![RT; 4]);
        apply(&mut model, &r.end());
        assert_eq!(model[&2], vec![SR; 4]);
    }

    #[test]
    fn the_end_brings_mixed_subresources_back() {
        // All moved, then one apart: the end must not name the apart one in
        // a move of all with the wrong before.
        let mut r = Rest::default();
        let mut model: HashMap<u32, Vec<u32>> = [(4, vec![SR; 3])].into_iter().collect();
        let mut moves = r.need(4, SR, ALL, RT);
        moves.extend(r.need(4, SR, 0, COPY));
        apply(&mut model, &moves);
        apply(&mut model, &r.end());
        assert_eq!(model[&4], vec![SR; 3]);
    }
}
