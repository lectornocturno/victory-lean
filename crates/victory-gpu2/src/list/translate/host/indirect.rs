//! `ExecuteIndirect` and indirect mesh dispatches. shortcut: both are left
//! out, counted (ledger, C4: indirect argument clamps).

use super::*;

impl Recorder {
    pub(super) fn dispatch_mesh_x(&mut self, w: &[u64]) {
        let word = |i: usize| w.get(i).copied().unwrap_or(0);
        if word(2) != 0 {
            count(C::Indirect, 1);
            once!("translate: an indirect mesh dispatch is left out (2.9)");
        } else {
            self.dispatch_mesh(word(0) as u32, 1, 1);
        }
    }

    pub(super) fn execute_indirect(&mut self, _w: &[u64]) {
        count(C::Indirect, 1);
        let n = COUNT[C::Indirect as usize].load(Relaxed);
        if n == 1 || n.is_multiple_of(1000) {
            tracing::info!(n, "translate: ExecuteIndirect is left out (session 2.9's), counted");
        }
    }
}
