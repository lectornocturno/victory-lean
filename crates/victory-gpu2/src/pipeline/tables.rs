//! A shader's table plan (moved along from the old core's `draw::TablePlan`,
//! `draw.rs`): which of the title's root parameters are descriptor tables,
//! the views each table's code reads, and where in the table. List
//! translation (2.8) walks it to bind table base slots and to note the
//! resources a draw reads and writes. Plain data: made once per translated
//! shader, never per draw.
//!
//! Left behind in the old core: `needs_snapshot` (a table copied for one
//! draw when it reached past a capped host heap). The new core makes no
//! per-draw tables; slots past a capped heap read the null slot (2.6).

use victory_shader::resource::RootIndexedView;
use victory_shader::{ResourceType, RootType, UsedResource};

/// Shader interface metadata shared by every pipeline and draw of a shader.
#[derive(Debug, Default)]
pub struct TablePlan {
    pub groups: Vec<TableGroup>,
    /// Direct entries can interleave slots: (group, entry) in declaration
    /// order, for recording resource reads, writes and transitions.
    pub direct: Vec<(usize, usize)>,
}

/// One table root parameter of the title's.
#[derive(Debug)]
pub struct TableGroup {
    /// The title's root parameter.
    pub slot: u8,
    pub has_cbv: bool,
    pub has_uav: bool,
    /// The furthest dword into the table the code reads a view at.
    pub max_dword: u32,
    pub entries: Vec<UsedResource>,
    /// Views the code picks by an index it computes.
    pub indexed: Vec<RootIndexedView>,
    /// Descriptor number -> first declaration, matching the bind-time search.
    by_descriptor: Vec<(u32, usize)>,
}

impl TablePlan {
    pub fn new(used: &[UsedResource], indexed: &[RootIndexedView]) -> Self {
        let mut slots: Vec<_> = used.iter().filter(|u| u.root == RootType::Table).map(|u| u.slot).collect();
        slots.sort_unstable();
        slots.dedup();
        let mut groups: Vec<_> = slots
            .iter()
            .map(|&slot| TableGroup {
                slot,
                has_cbv: false,
                has_uav: false,
                max_dword: 0,
                entries: Vec::new(),
                by_descriptor: Vec::new(),
                indexed: indexed.iter().filter(|v| v.table_slot == slot).copied().collect(),
            })
            .collect();
        let mut direct = Vec::new();
        for &u in used.iter().filter(|u| u.root == RootType::Table) {
            let i = slots.binary_search(&u.slot).expect("table slot collected from these declarations");
            let group = &mut groups[i];
            group.has_cbv |= u.kind == ResourceType::Cbv;
            group.has_uav |= u.kind == ResourceType::Uav;
            group.max_dword = group.max_dword.max(u.table_offset_dwords);
            direct.push((i, group.entries.len()));
            group.by_descriptor.push((u.table_offset_dwords / 8, group.entries.len()));
            group.entries.push(u);
        }
        for group in &mut groups {
            group.by_descriptor.sort_unstable();
            group.by_descriptor.dedup_by_key(|item| item.0);
        }
        Self { groups, direct }
    }

    /// The group of the title's root parameter `slot`.
    pub fn group(&self, slot: u8) -> Option<&TableGroup> {
        self.groups.iter().find(|g| g.slot == slot)
    }
}

impl TableGroup {
    /// The first declaration read at descriptor `descriptor` (8 dwords each)
    /// of the table.
    pub fn entry(&self, descriptor: u32) -> Option<&UsedResource> {
        let i = self.by_descriptor.binary_search_by_key(&descriptor, |item| item.0).ok()?;
        Some(&self.entries[self.by_descriptor[i].1])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn used(kind: ResourceType, root: RootType, slot: u8, dword: u32) -> UsedResource {
        UsedResource { kind, root, slot, table_offset_dwords: dword, lower_bound: 0, stride: 0, dwords: 8, user_data: 0 }
    }

    #[test]
    fn tables_group_by_slot_in_declaration_order() {
        let u = [
            used(ResourceType::Srv, RootType::Table, 3, 16),
            used(ResourceType::Cbv, RootType::Table, 1, 0),
            used(ResourceType::Uav, RootType::Table, 3, 8),
            used(ResourceType::Srv, RootType::Descriptor, 2, 0),
            used(ResourceType::Srv, RootType::Table, 3, 17),
        ];
        let plan = TablePlan::new(&u, &[]);
        assert_eq!(plan.groups.iter().map(|g| g.slot).collect::<Vec<_>>(), [1, 3]);
        let three = plan.group(3).unwrap();
        assert!(three.has_uav && !three.has_cbv);
        assert!(plan.group(1).unwrap().has_cbv);
        assert_eq!(three.max_dword, 17);
        // Declaration order across groups.
        assert_eq!(plan.direct, [(1, 0), (0, 0), (1, 1), (1, 2)]);
        // Descriptor 2 (dwords 16..24): its first declaration.
        assert_eq!(three.entry(2).unwrap().table_offset_dwords, 16);
        assert_eq!(three.entry(1).unwrap().kind, ResourceType::Uav);
        assert!(three.entry(0).is_none());
        assert!(plan.group(2).is_none());
    }
}
