//! Host root signatures of translated shaders (T2; forked from the old core's
//! `pipeline/host.rs`, the root-view part of `make`, and its `root_signature`).
//!
//! How the title's constant buffers are read is chosen at device creation
//! (`crate::constants`): off-spec constant buffer views at 16-byte offsets
//! where the stack allows it (root constant buffers stay root CBVs), T2's raw
//! views otherwise (a title root constant buffer is then a root SRV). Heap and
//! table constant buffers are read through the heap either way (no table
//! ranges). So a root signature holds only:
//! - each stage's user data as root constants (`b0` in `USER_DATA_SPACE`);
//! - each root constant buffer (`b<slot>` in `ROOT_CBV_SPACE`) as a root CBV,
//!   on the off-spec path;
//! - each root view the stage reads (`t<slot>` / `u<slot>` in `ROOT_CBV_SPACE`)
//!   as a **root descriptor**, bound at the view's address. The old core made
//!   the title's root SRVs and UAVs one-view tables (a view made per draw, to
//!   bound reads by the view's size); the new core makes no host object per
//!   draw, so they are root descriptors and their reads are not bounded by a
//!   size (they read the mirror, where the bytes past a view are other title
//!   memory, not unmapped space);
//! - the static samplers.
//!
//! [`layout`] is plain data (tested anywhere); [`serialize`] makes the blob on
//! the host.
//!
//! Used by `pipeline::host` (every host pipeline) and the constants probe.

use victory_shader::emit::HostShader;

use crate::constants::Constants;

/// Visibility of a parameter: a `D3D12_SHADER_VISIBILITY` value.
pub type Visibility = i32;

/// One root parameter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Param {
    /// The stage's user data: `dwords` root constants at `b0` in `USER_DATA_SPACE`.
    UserData { dwords: u32 },
    /// A title root constant buffer at `b<slot>` in `ROOT_CBV_SPACE` (off-spec path).
    Cbv { slot: u8 },
    /// A root SRV (a raw buffer) at `t<slot>` in `ROOT_CBV_SPACE`: a title root
    /// view the stage reads, a former root constant buffer among them, or one
    /// of ours (`SLOT_STRIDES`, `SLOT_TABLE_STRIDES`, `SLOT_MEMORY`).
    Srv { slot: u8 },
    /// A root UAV (a raw buffer) at `u<slot>` in `ROOT_CBV_SPACE`.
    Uav { slot: u8 },
}

/// What a stage binds, by root parameter index.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StageBinds {
    /// The user data's parameter and its dwords.
    pub user_data: Option<(u32, u32)>,
    /// (title root slot, parameter) of each root CBV.
    pub cbvs: Vec<(u8, u32)>,
    /// (title root slot, parameter) of each root SRV.
    pub srvs: Vec<(u8, u32)>,
    /// (title root slot, parameter) of each root UAV.
    pub uavs: Vec<(u8, u32)>,
}

/// A pipeline's root layout: its parameters with their visibility, and what
/// each stage (in the order given to [`layout`]) binds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    pub params: Vec<(Param, Visibility)>,
    pub stages: Vec<StageBinds>,
}

/// D3D12's room in a root signature, in dwords: a root constant takes one, a
/// root descriptor two.
pub const ROOT_DWORDS: u32 = 64;

impl Layout {
    /// The dwords of root signature room the layout takes.
    pub fn dwords(&self) -> u32 {
        self.params
            .iter()
            .map(|(p, _)| match p {
                Param::UserData { dwords } => *dwords,
                Param::Cbv { .. } | Param::Srv { .. } | Param::Uav { .. } => 2,
            })
            .sum()
    }
}

/// The root layout of a pipeline of `stages` (each shader with its stage's
/// visibility), for shaders translated for `constants`. Refuses a root
/// constant buffer on the raw path (a shader translated for the other path),
/// and a layout past D3D12's 64 dwords.
pub fn layout(stages: &[(&HostShader, Visibility)], constants: Constants) -> Result<Layout, String> {
    let mut out = Layout::default();
    for (shader, visibility) in stages {
        if constants == Constants::Raw && !shader.root_cbvs.is_empty() {
            return Err(format!(
                "root constant buffers {:?} with constants as raw views: a shader translated for off-spec views",
                shader.root_cbvs
            ));
        }
        let mut stage = StageBinds::default();
        let dwords = shader.user_data_dwords();
        if dwords > 0 {
            stage.user_data = Some((out.params.len() as u32, dwords));
            out.params.push((Param::UserData { dwords }, *visibility));
        }
        for &slot in &shader.root_cbvs {
            stage.cbvs.push((slot, out.params.len() as u32));
            out.params.push((Param::Cbv { slot }, *visibility));
        }
        for &slot in &shader.root_srvs {
            stage.srvs.push((slot, out.params.len() as u32));
            out.params.push((Param::Srv { slot }, *visibility));
        }
        for &slot in &shader.root_uavs {
            // D2's fold alarm buffer: one parameter for every stage (visible to all), so a
            // pipeline whose stages all compute heap indices pays its two dwords once.
            if slot == victory_shader::emit::SLOT_HEAP_GUARD {
                let at = match out.params.iter().position(|p| p.0 == Param::Uav { slot }) {
                    Some(at) => at,
                    None => {
                        out.params.push((Param::Uav { slot }, 0));
                        out.params.len() - 1
                    }
                };
                stage.uavs.push((slot, at as u32));
                continue;
            }
            stage.uavs.push((slot, out.params.len() as u32));
            out.params.push((Param::Uav { slot }, *visibility));
        }
        out.stages.push(stage);
    }
    if out.dwords() > ROOT_DWORDS {
        return Err(format!("a root signature of {} dwords (D3D12 allows {ROOT_DWORDS})", out.dwords()));
    }
    Ok(out)
}

/// The host blob of `layout` with `samplers` (static samplers, each with its
/// `ShaderRegister`, space and visibility set), for a compute pipeline or not.
#[cfg(windows)]
pub fn serialize(
    layout: &Layout,
    samplers: &[windows::Win32::Graphics::Direct3D12::D3D12_STATIC_SAMPLER_DESC],
    compute: bool,
) -> windows::core::Result<Vec<u8>> {
    use victory_shader::emit::{ROOT_CBV_SPACE, USER_DATA_SPACE};
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::Win32::Graphics::Direct3D12::*;
    let params: Vec<D3D12_ROOT_PARAMETER1> = layout
        .params
        .iter()
        .map(|&(p, visibility)| {
            let descriptor = |kind, slot: u8| D3D12_ROOT_PARAMETER1 {
                ParameterType: kind,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                        ShaderRegister: u32::from(slot),
                        RegisterSpace: ROOT_CBV_SPACE,
                        Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY(visibility),
            };
            match p {
                Param::UserData { dwords } => D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Constants: D3D12_ROOT_CONSTANTS {
                            ShaderRegister: 0,
                            RegisterSpace: USER_DATA_SPACE,
                            Num32BitValues: dwords,
                        },
                    },
                    ShaderVisibility: D3D12_SHADER_VISIBILITY(visibility),
                },
                Param::Cbv { slot } => descriptor(D3D12_ROOT_PARAMETER_TYPE_CBV, slot),
                Param::Srv { slot } => descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, slot),
                Param::Uav { slot } => descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, slot),
            }
        })
        .collect();
    let mut flags = D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
        | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED;
    if !compute {
        flags |= D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
    }
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: samplers.len() as u32,
                pStaticSamplers: samplers.as_ptr(),
                Flags: flags,
            },
        },
    };
    // SAFETY: the description points at live arrays; the blob is read in full
    // before it is released.
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        let mut error: Option<ID3DBlob> = None;
        if let Err(e) = D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut error)) {
            if let Some(error) = error {
                let text = std::slice::from_raw_parts(error.GetBufferPointer().cast::<u8>(), error.GetBufferSize());
                tracing::warn!("root signature: {}", String::from_utf8_lossy(text));
            }
            return Err(e);
        }
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        Ok(std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()).to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use victory_shader::emit::{SLOT_FAULTS, SLOT_STRIDES};
    use victory_shader::native::HwStage;

    fn shader(user_data: u32, cbvs: &[u8], srvs: &[u8], uavs: &[u8]) -> HostShader {
        HostShader {
            stage: HwStage::Cs,
            dxil: Vec::new(),
            user_data: (0..user_data)
                .map(|index| victory_shader::emit::UserData { index, slot: 0, root: victory_shader::native::RootType::Other(0), dword: 0 })
                .collect(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: cbvs.to_vec(),
            root_srvs: srvs.to_vec(),
            root_uavs: uavs.to_vec(),
            root_indexed_views: Vec::new(),
        }
    }

    /// Root views are root descriptors at the title's slot, ours and the
    /// title's alike (no one-view tables, no CBVs); user data first, per stage.
    #[test]
    fn root_views_are_root_descriptors() {
        let vs = shader(5, &[], &[3, SLOT_STRIDES], &[]);
        let ps = shader(0, &[], &[1], &[2, SLOT_FAULTS]);
        let l = layout(&[(&vs, 1), (&ps, 5)], Constants::Raw).unwrap();
        assert_eq!(
            l.params,
            vec![
                (Param::UserData { dwords: 8 }, 1),
                (Param::Srv { slot: 3 }, 1),
                (Param::Srv { slot: SLOT_STRIDES }, 1),
                (Param::Srv { slot: 1 }, 5),
                (Param::Uav { slot: 2 }, 5),
                (Param::Uav { slot: SLOT_FAULTS }, 5),
            ]
        );
        assert_eq!(l.stages[0].user_data, Some((0, 8)));
        assert_eq!(l.stages[0].srvs, vec![(3, 1), (SLOT_STRIDES, 2)]);
        assert_eq!(l.stages[1].uavs, vec![(2, 4), (SLOT_FAULTS, 5)]);
        assert_eq!(l.dwords(), 8 + 5 * 2);
    }

    /// Root constant buffers are root CBVs on the off-spec path, and refused
    /// on the raw path (where the translator makes them root SRVs).
    #[test]
    fn root_constant_buffers_follow_the_constants_path() {
        let s = shader(4, &[6], &[2], &[]);
        let l = layout(&[(&s, 0)], Constants::OffSpecCbv).unwrap();
        assert_eq!(l.params, vec![(Param::UserData { dwords: 4 }, 0), (Param::Cbv { slot: 6 }, 0), (Param::Srv { slot: 2 }, 0)]);
        assert_eq!(l.stages[0].cbvs, vec![(6, 1)]);
        assert!(layout(&[(&s, 0)], Constants::Raw).is_err());
    }

    /// D2: the fold's alarm buffer is one parameter visible to every stage, whichever stages use it.
    #[test]
    fn the_fold_alarm_is_one_parameter_for_all_stages() {
        use victory_shader::emit::SLOT_HEAP_GUARD;
        let vs = shader(2, &[], &[SLOT_STRIDES], &[SLOT_HEAP_GUARD]);
        let ps = shader(2, &[], &[], &[4, SLOT_HEAP_GUARD]);
        let l = layout(&[(&vs, 1), (&ps, 5)], Constants::Raw).unwrap();
        let guards: Vec<_> = l.params.iter().enumerate().filter(|(_, p)| p.0 == Param::Uav { slot: SLOT_HEAP_GUARD }).collect();
        assert_eq!(guards.len(), 1, "{:?}", l.params);
        let (at, &(_, visibility)) = guards[0];
        assert_eq!(visibility, 0, "visible to all stages");
        assert_eq!(l.stages[0].uavs, vec![(SLOT_HEAP_GUARD, at as u32)]);
        assert!(l.stages[1].uavs.contains(&(SLOT_HEAP_GUARD, at as u32)));
        assert!(l.stages[1].uavs.contains(&(4, l.params.iter().position(|p| p.0 == Param::Uav { slot: 4 }).unwrap() as u32)));
    }

    #[test]
    fn a_layout_past_64_dwords_is_refused() {
        let srvs: Vec<u8> = (0..30).collect();
        assert!(layout(&[(&shader(8, &[], &srvs, &[]), 0)], Constants::OffSpecCbv).is_err());
        assert!(layout(&[(&shader(4, &[], &srvs, &[]), 0)], Constants::OffSpecCbv).is_ok());
    }
}
