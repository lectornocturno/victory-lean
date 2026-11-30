//! What each method of the outward surface takes, in API form: shared by the
//! recorder (what to copy) and the reader (what to expect). Methods are named
//! by their family (the object they are called on) and their slot in the
//! oldest layout the core knows; newer layouts are mapped back
//! ([`canonical`]).

/// A structure passed by pointer: copied whole, then what it points at
/// ([`Nested`]).
#[derive(Debug)]
pub struct St {
    pub name: &'static str,
    pub size: usize,
    pub nested: Nested,
}

/// What a structure points at, copied after it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Nested {
    No,
    /// `D3D12_GRAPHICS_PIPELINE_STATE_DESC`: five shaders, stream output,
    /// input layout, cached pipeline.
    Graphics,
    /// `D3D12_COMPUTE_PIPELINE_STATE_DESC`: the shader, cached pipeline.
    Compute,
    /// `D3D12_PIPELINE_STATE_STREAM_DESC`: the stream, then each subobject's.
    Stream,
    /// `D3D12_COMMAND_SIGNATURE_DESC`: the argument descriptions.
    Signature,
    /// A present plane: its resources.
    Plane,
    /// A page mapping batch: its ranges.
    PageBatch,
    /// An enhanced barrier group: its barriers.
    BarrierGroup,
}

/// One argument (in order; `This` is the object called).
#[derive(Clone, Copy, Debug)]
pub enum A {
    This,
    /// Another object, by address.
    Obj,
    /// A plain value: integer, handle, address, size.
    W,
    /// A float (from its vector register when among the first four).
    F,
    /// A value the core does not look at: kept as it came, not followed.
    Ign,
    /// An interface id: 16 bytes.
    Iid,
    /// A pointer the core writes a pointer-sized value to.
    Out,
    /// A pointer the core writes 32 bits to.
    Out4,
    /// A NUL-terminated UTF-16 name.
    Name,
    /// One structure.
    S(&'static St),
    /// As many structures as argument `n` says.
    N(&'static St, u8),
    /// As many bytes as argument `n` says.
    Bytes(u8),
    /// As many bytes as argument `n` says, read before and after the call.
    InOut(u8),
    /// A render target or depth view handle: also the view it holds.
    Rtv,
    Dsv,
    /// `OMSetRenderTargets`' handles: as many as argument 1, or one when
    /// argument 3 (one range) is set; each with its view.
    RtvArray,
    /// `OMSetRenderTargets`' depth handle pointer (null for none).
    DsvPtr,
}

/// What a method is for the capture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Class {
    /// Recorded only in a frame window.
    Frame,
    /// Recorded always (objects made, views written, setup).
    Journal,
    /// `Release`: always when it frees the object, else in a window.
    Release,
    /// A present: ends a frame.
    Present,
    /// A submission: CPU writes are counted before it.
    Submit,
}

#[derive(Clone, Copy, Debug)]
pub struct Method {
    pub family: &'static str,
    pub slot: u16,
    pub name: &'static str,
    pub class: Class,
    pub args: &'static [A],
}

impl Method {
    /// How the capture names it: `family.slot Name`.
    pub fn key(&self) -> String {
        format!("{}.{} {}", self.family, self.slot, self.name)
    }
}

const fn st(name: &'static str, size: usize) -> St {
    St { name, size, nested: Nested::No }
}

pub static U32: St = st("u32", 4);
pub static U64: St = st("u64", 8);
pub static PTR: St = st("pointer", 8);
pub static PARAMS: St = st("device parameters (version)", 4);
pub static VMEM: St = st("virtual memory configuration", 32);
pub static ROOT_DESC: St = st("D3D12_ROOT_SIGNATURE_DESC", 40);
pub static ROOT_VDESC: St = st("D3D12_VERSIONED_ROOT_SIGNATURE_DESC", 48);
pub static QUEUE_DESC: St = st("D3D12_COMMAND_QUEUE_DESC", 16);
pub static QUEUE_DESC_X: St = st("console queue description", 16);
pub static LIST_DESC: St = st("console list description", 16);
/// The description and the placement the title passes after it (address,
/// bytes).
pub static DH_DESC: St = st("D3D12_DESCRIPTOR_HEAP_DESC + placement", 32);
pub static HEAP_DESC: St = st("D3D12_HEAP_DESC", 48);
pub static HEAP_PROPS: St = st("D3D12_HEAP_PROPERTIES", 20);
pub static RES_DESC: St = st("D3D12_RESOURCE_DESC", 56);
pub static RES_DESC1: St = st("D3D12_RESOURCE_DESC1", 72);
pub static CLEAR: St = st("D3D12_CLEAR_VALUE", 20);
pub static QH_DESC: St = st("D3D12_QUERY_HEAP_DESC", 12);
pub static CBV: St = st("D3D12_CONSTANT_BUFFER_VIEW_DESC", 16);
pub static SRV: St = st("D3D12_SHADER_RESOURCE_VIEW_DESC", 40);
pub static UAV: St = st("D3D12_UNORDERED_ACCESS_VIEW_DESC", 40);
pub static RTV: St = st("D3D12_RENDER_TARGET_VIEW_DESC", 24);
pub static DSV: St = st("D3D12_DEPTH_STENCIL_VIEW_DESC", 24);
pub static SAMPLER: St = st("D3D12_SAMPLER_DESC", 52);
pub static SAMPLER_X: St = st("console sampler description", 108);
pub static PLACED_RES: St = st("placed view resource", 56);
pub static PLACED_VIEW: St = st("placed view description", 64);
pub static GRAPHICS: St = St { name: "D3D12_GRAPHICS_PIPELINE_STATE_DESC", size: 656, nested: Nested::Graphics };
pub static COMPUTE: St = St { name: "D3D12_COMPUTE_PIPELINE_STATE_DESC", size: 56, nested: Nested::Compute };
pub static STREAM: St = St { name: "D3D12_PIPELINE_STATE_STREAM_DESC", size: 16, nested: Nested::Stream };
pub static SIGNATURE: St = St { name: "D3D12_COMMAND_SIGNATURE_DESC", size: 24, nested: Nested::Signature };
/// The retail layout: the prefix (token, count, resources), source
/// rectangles, destination, color space, seven option words.
pub static PLANE: St = St { name: "present plane", size: 72, nested: Nested::Plane };
pub static PAGE_BATCH: St = St { name: "page mapping batch", size: 24, nested: Nested::PageBatch };
pub static BARRIER_GROUP: St = St { name: "D3D12_BARRIER_GROUP", size: 16, nested: Nested::BarrierGroup };
pub static BARRIER: St = st("D3D12_RESOURCE_BARRIER", 32);
pub static COPY_LOC: St = st("D3D12_TEXTURE_COPY_LOCATION", 48);
pub static BOX: St = st("D3D12_BOX", 24);
pub static F4: St = st("float[4]", 16);
pub static RECT: St = st("D3D12_RECT", 16);
pub static VIEWPORT: St = st("D3D12_VIEWPORT", 24);
pub static IBV: St = st("D3D12_INDEX_BUFFER_VIEW", 16);
pub static VBV: St = st("D3D12_VERTEX_BUFFER_VIEW", 16);

/// Sizes of nested items.
pub const SO_ENTRY: usize = 24;
pub const INPUT_ELEMENT: usize = 32;
pub const SIGNATURE_ARG: usize = 16;
pub const PAGE_RANGE: usize = 12;
/// Enhanced barriers by group type: global, texture, buffer.
pub const GROUP_BARRIER: [usize; 3] = [16, 64, 40];

/// Tags of nested blobs (top-level arguments are tagged by their index).
pub const TAG_VIEW: u16 = 0x101;
/// A shader container: 32-byte hash and its length (the bytes go to
/// `blobs/<hash>.bin` once).
pub const TAG_SHADER: u16 = 0x102;
pub const TAG_BYTES: u16 = 0x103;
pub const TAG_STRING: u16 = 0x104;
/// Bytes of an `InOut` argument after the call (in the return record).
pub const TAG_AFTER: u16 = 0x106;

/// One view in a `TAG_VIEW` blob: handle, found, heap type, resource,
/// whether there is a description, the description.
pub const VIEW_BYTES: usize = 8 + 4 + 4 + 8 + 4 + 24;

/// Flags of a call record.
pub const FLAG_WINDOW: u8 = 1;
/// A slot the core has not written (it logs and fails).
pub const FLAG_MISSING: u8 = 2;
/// A pipeline stream with a subobject of unknown size: the rest is not
/// followed (the core stops there too).
pub const FLAG_STREAM_UNKNOWN: u8 = 4;
/// A render target or depth handle whose view the recorder does not know.
pub const FLAG_VIEW_UNKNOWN: u8 = 8;
/// A method the core has that the schema does not describe.
pub const FLAG_NO_SCHEMA: u8 = 16;
/// A call of the pre-roll: the frame before a window, recorded whole so
/// that lists begun before the window's start are there ([`super::R_OPEN`]).
pub const FLAG_PREROLL: u8 = 32;

use A::*;
use Class::*;

macro_rules! m {
    ($fam:literal $slot:literal $name:literal $class:ident [$($a:expr),* $(,)?]) => {
        Method { family: $fam, slot: $slot, name: $name, class: $class, args: &[$($a),*] }
    };
}

/// IUnknown and ID3D12Object's methods, the same in every D3D12 family.
macro_rules! object {
    ($fam:literal) => {
        [
            m!($fam 0 "QueryInterface" Journal [This, Iid, Out]),
            m!($fam 1 "AddRef" Frame [This]),
            m!($fam 2 "Release" Release [This]),
            m!($fam 3 "GetPrivateData" Frame [This, Iid, Ign, Ign]),
            m!($fam 4 "SetPrivateData" Journal [This, Iid, W, Bytes(2)]),
            m!($fam 6 "SetName" Journal [This, Name]),
            m!($fam 7 "GetDevice" Journal [This, Iid, Out]),
        ]
    };
}

/// IUnknown alone (DXGI families).
macro_rules! unknown {
    ($fam:literal) => {
        [
            m!($fam 0 "QueryInterface" Journal [This, Iid, Out]),
            m!($fam 1 "AddRef" Frame [This]),
            m!($fam 2 "Release" Release [This]),
        ]
    };
}

const DEVICE_O: [Method; 7] = object!("device");
static DEVICE: &[Method] = &[
        DEVICE_O[0], DEVICE_O[1], DEVICE_O[2], DEVICE_O[3], DEVICE_O[4], DEVICE_O[5],
        m!("device" 7 "GetNodeCount" Frame [This]),
        m!("device" 8 "CreateCommandQueue" Journal [This, S(&QUEUE_DESC), Iid, Out]),
        m!("device" 9 "CreateCommandAllocator" Journal [This, W, Iid, Out]),
        m!("device" 10 "CreateGraphicsPipelineState" Journal [This, S(&GRAPHICS), Iid, Out]),
        m!("device" 11 "CreateComputePipelineState" Journal [This, S(&COMPUTE), Iid, Out]),
        m!("device" 12 "CreateCommandList" Journal [This, W, W, Obj, Obj, Iid, Out]),
        m!("device" 13 "CheckFeatureSupport" Journal [This, W, InOut(3), W]),
        m!("device" 14 "CreateDescriptorHeap" Journal [This, S(&DH_DESC), Iid, Out]),
        m!("device" 15 "GetDescriptorHandleIncrementSize" Journal [This, W]),
        m!("device" 16 "CreateRootSignature" Journal [This, W, Bytes(3), W, Iid, Out]),
        m!("device" 17 "CreateConstantBufferView" Journal [This, S(&CBV), W]),
        m!("device" 18 "CreateShaderResourceView" Journal [This, Obj, S(&SRV), W]),
        m!("device" 19 "CreateUnorderedAccessView" Journal [This, Obj, Obj, S(&UAV), W]),
        m!("device" 20 "CreateRenderTargetView" Journal [This, Obj, S(&RTV), W]),
        m!("device" 21 "CreateDepthStencilView" Journal [This, Obj, S(&DSV), W]),
        m!("device" 22 "CreateSampler" Journal [This, S(&SAMPLER), W]),
        m!("device" 23 "CopyDescriptors" Journal [This, W, N(&U64, 1), N(&U32, 1), W, N(&U64, 4), N(&U32, 4), W]),
        m!("device" 24 "CopyDescriptorsSimple" Journal [This, W, W, W, W]),
        // (out, this, ...): the result structure comes first.
        m!("device" 25 "GetResourceAllocationInfo" Frame [Ign, This, W, W, N(&RES_DESC, 3)]),
        m!("device" 26 "GetCustomHeapProperties" Frame [Ign, This, W, W]),
        m!("device" 27 "CreateCommittedResource" Journal [This, S(&HEAP_PROPS), W, S(&RES_DESC), W, S(&CLEAR), Iid, Out]),
        m!("device" 28 "CreateHeap" Journal [This, S(&HEAP_DESC), Iid, Out]),
        m!("device" 29 "CreatePlacedResource" Journal [This, Obj, W, S(&RES_DESC), W, S(&CLEAR), Iid, Out]),
        m!("device" 36 "CreateFence" Journal [This, W, W, Iid, Out]),
        m!("device" 37 "GetDeviceRemovedReason" Frame [This]),
        m!("device" 38 "GetCopyableFootprints" Frame [This, S(&RES_DESC), W, W, W, Ign, Ign, Ign, Ign]),
        m!("device" 39 "CreateQueryHeap" Journal [This, S(&QH_DESC), Iid, Out]),
        m!("device" 41 "CreateCommandSignature" Journal [This, S(&SIGNATURE), Obj, Iid, Out]),
        m!("device" 48 "CreateCommandQueueX" Journal [This, S(&QUEUE_DESC_X), Iid, Out]),
        // The core reads nothing of the description (it answers no
        // object); its layout is not known.
        m!("device" 57 "UnknownPipeline1c8" Journal [This, Ign, Iid, Out]),
        m!("device" 61 "CreateSamplerX" Journal [This, S(&SAMPLER_X), W]),
        m!("device" 62 "CreateComputePipelineStateX" Journal [This, S(&COMPUTE), W, Ign, Iid, Out]),
        m!("device" 67 "UnknownPipeline218" Journal [This, Ign, Iid, Out]),
        m!("device" 69 "SetDebugErrorFilterX" Journal [This]),
        m!("device" 70 "CreatePlacedShaderResourceViewX" Journal [This, S(&PLACED_RES), S(&PLACED_VIEW), W]),
        m!("device" 71 "CreatePlacedUnorderedAccessViewX" Journal [This, S(&PLACED_RES), S(&PLACED_VIEW), W]),
        m!("device" 73 "CreateCommandListX" Journal [This, S(&LIST_DESC), Obj, Obj, Iid, Out]),
        m!("device" 74 "RegisterPagePoolX" Journal [This, W, W, Out]),
        m!("device" 75 "UnregisterPagePoolX" Journal [This, W]),
        m!("device" 76 "CreateCommittedResourceX" Journal [This, S(&HEAP_PROPS), W, S(&RES_DESC), W, S(&CLEAR), Iid, Out]),
        m!("device" 78 "SetFrameIntervalX" Journal [This, Obj, W, W, W]),
        m!("device" 79 "ScheduleFrameEventX" Frame [This, W, W, Ign, W]),
        m!("device" 80 "WaitFrameEventX" Frame [This, W, W, Ign, W, Out]),
        m!("device" 81 "GetFrameStatisticsX" Frame [This, W, W, Out4, Ign]),
        m!("device" 86 "CreatePipelineState" Journal [This, S(&STREAM), Iid, Out]),
        m!("device" 108 "GetResourceAllocationInfo2" Frame [Ign, This, W, W, N(&RES_DESC1, 3), Ign]),
        m!("device" 127 "CreateCommittedResource3" Journal [This, S(&HEAP_PROPS), W, S(&RES_DESC1), W, S(&CLEAR), Obj, W, N(&U32, 7), Iid, Out]),
        m!("device" 133 "CreateResourceAtAddressX" Journal [This, W, S(&RES_DESC), W, S(&CLEAR), Iid, Out]),
];

const OTHERS_FENCE: [Method; 7] = object!("fence");
const OTHERS_DH: [Method; 7] = object!("descriptor_heap");
const OTHERS_RES: [Method; 7] = object!("resource");
static OTHERS: &[Method] = &[
        OTHERS_FENCE[0], OTHERS_FENCE[1], OTHERS_FENCE[2], OTHERS_FENCE[3], OTHERS_FENCE[4], OTHERS_FENCE[5], OTHERS_FENCE[6],
        m!("fence" 8 "GetCompletedValue" Frame [This]),
        m!("fence" 9 "SetEventOnCompletion" Frame [This, W, W]),
        m!("fence" 10 "Signal" Frame [This, W]),
        m!("fence" 11 "GetCreationFlags" Frame [This]),
        m!("fence" 12 "GetGPUAddressX" Journal [This]),
        OTHERS_DH[0], OTHERS_DH[1], OTHERS_DH[2], OTHERS_DH[3], OTHERS_DH[4], OTHERS_DH[5], OTHERS_DH[6],
        m!("descriptor_heap" 8 "GetDesc" Frame [This, Ign]),
        m!("descriptor_heap" 9 "GetCPUDescriptorHandleForHeapStart" Journal [This]),
        m!("descriptor_heap" 10 "GetGPUDescriptorHandleForHeapStart" Journal [This]),
        OTHERS_RES[0], OTHERS_RES[1], OTHERS_RES[2], OTHERS_RES[3], OTHERS_RES[4], OTHERS_RES[5], OTHERS_RES[6],
        m!("resource" 8 "Map" Journal [This, W, Ign, Out]),
        m!("resource" 9 "Unmap" Frame [This, W, Ign]),
        m!("resource" 10 "GetDesc" Frame [This, Ign]),
];

const MORE_HEAP: [Method; 7] = object!("heap");
const MORE_ROOT: [Method; 7] = object!("root_signature");
const MORE_QH: [Method; 7] = object!("query_heap");
const MORE_SIG: [Method; 7] = object!("command_signature");
const MORE_PSO: [Method; 7] = object!("pipeline");
const MORE_QUEUE: [Method; 7] = object!("queue");
const MORE_ALLOC: [Method; 7] = object!("allocator");
static MORE: &[Method] = &[
        m!("resource" 11 "GetGPUVirtualAddress" Frame [This]),
        m!("resource" 14 "GetHeapProperties" Frame [This, Ign, Ign]),
        MORE_HEAP[0], MORE_HEAP[1], MORE_HEAP[2], MORE_HEAP[3], MORE_HEAP[4], MORE_HEAP[5], MORE_HEAP[6],
        m!("heap" 8 "GetDesc" Frame [This, Ign]),
        MORE_ROOT[0], MORE_ROOT[1], MORE_ROOT[2], MORE_ROOT[3], MORE_ROOT[4], MORE_ROOT[5], MORE_ROOT[6],
        MORE_QH[0], MORE_QH[1], MORE_QH[2], MORE_QH[3], MORE_QH[4], MORE_QH[5], MORE_QH[6],
        MORE_SIG[0], MORE_SIG[1], MORE_SIG[2], MORE_SIG[3], MORE_SIG[4], MORE_SIG[5], MORE_SIG[6],
        MORE_PSO[0], MORE_PSO[1], MORE_PSO[2], MORE_PSO[3], MORE_PSO[4], MORE_PSO[5], MORE_PSO[6],
        MORE_QUEUE[0], MORE_QUEUE[1], MORE_QUEUE[2], MORE_QUEUE[3], MORE_QUEUE[4], MORE_QUEUE[5], MORE_QUEUE[6],
        m!("queue" 10 "ExecuteCommandLists" Submit [This, W, N(&PTR, 1)]),
        // The core takes the markers' object alone.
        m!("queue" 11 "SetMarker" Frame [This]),
        m!("queue" 12 "BeginEvent" Frame [This]),
        m!("queue" 13 "EndEvent" Frame [This]),
        m!("queue" 14 "Signal" Frame [This, Obj, W]),
        m!("queue" 15 "Wait" Frame [This, Obj, W]),
        m!("queue" 16 "GetTimestampFrequency" Frame [This, Out]),
        m!("queue" 26 "GetDesc" Frame [This, Ign]),
        m!("queue" 29 "CopyPageMappingsBatchX" Journal [This, W, N(&PAGE_BATCH, 1), W, W, W]),
        m!("queue" 30 "PresentX" Present [This, W, N(&PLANE, 1), Ign]),
        m!("queue" 32 "SignalX" Frame [This, Obj, W, Ign, Ign]),
        m!("queue" 33 "ExecuteCommandListsX" Submit [This, W, N(&PTR, 1), W, W]),
        MORE_ALLOC[0], MORE_ALLOC[1], MORE_ALLOC[2], MORE_ALLOC[3], MORE_ALLOC[4], MORE_ALLOC[5], MORE_ALLOC[6],
        m!("allocator" 8 "Reset" Frame [This]),
        m!("allocator" 9 "SetAllocationCallbackX" Frame [This]),
];

const LIST_O: [Method; 7] = object!("list");
static LIST: &[Method] = &[
        LIST_O[0], LIST_O[1], LIST_O[2], LIST_O[3], LIST_O[4], LIST_O[5], LIST_O[6],
        m!("list" 8 "GetType" Frame [This]),
        m!("list" 9 "Close" Frame [This]),
        m!("list" 10 "Reset" Frame [This, Obj, Obj]),
        m!("list" 12 "DrawInstanced" Frame [This, W, W, W, W]),
        m!("list" 13 "DrawIndexedInstanced" Frame [This, W, W, W, W, W]),
        m!("list" 14 "Dispatch" Frame [This, W, W, W]),
        m!("list" 15 "CopyBufferRegion" Frame [This, Obj, W, Obj, W, W]),
        m!("list" 16 "CopyTextureRegion" Frame [This, S(&COPY_LOC), W, W, W, S(&COPY_LOC), S(&BOX)]),
        m!("list" 17 "CopyResource" Frame [This, Obj, Obj]),
        m!("list" 19 "ResolveSubresource" Frame [This, Obj, W, Obj, W, W]),
        m!("list" 20 "IASetPrimitiveTopology" Frame [This, W]),
        m!("list" 21 "RSSetViewports" Frame [This, W, N(&VIEWPORT, 1)]),
        m!("list" 22 "RSSetScissorRects" Frame [This, W, N(&RECT, 1)]),
        m!("list" 23 "OMSetBlendFactor" Frame [This, S(&F4)]),
        m!("list" 24 "OMSetStencilRef" Frame [This, W]),
        m!("list" 25 "SetPipelineState" Frame [This, Obj]),
        m!("list" 26 "ResourceBarrier" Frame [This, W, N(&BARRIER, 1)]),
        m!("list" 28 "BeginQuery" Frame [This, Obj, W, W]),
        m!("list" 29 "EndQuery" Frame [This, Obj, W, W]),
        m!("list" 30 "ResolveQueryData" Frame [This, Obj, W, W, W, Obj, W]),
        m!("list" 32 "SetDescriptorHeaps" Frame [This, W, N(&PTR, 1)]),
        // The core does not look at root signatures; the object is kept.
        m!("list" 33 "SetComputeRootSignature" Frame [This, Ign]),
        m!("list" 34 "SetGraphicsRootSignature" Frame [This, Ign]),
        m!("list" 35 "SetComputeRootDescriptorTable" Frame [This, W, W]),
        m!("list" 36 "SetGraphicsRootDescriptorTable" Frame [This, W, W]),
        m!("list" 37 "SetComputeRoot32BitConstant" Frame [This, W, W, W]),
        m!("list" 38 "SetGraphicsRoot32BitConstant" Frame [This, W, W, W]),
        m!("list" 39 "SetComputeRoot32BitConstants" Frame [This, W, W, N(&U32, 2), W]),
        m!("list" 40 "SetGraphicsRoot32BitConstants" Frame [This, W, W, N(&U32, 2), W]),
        m!("list" 41 "SetComputeRootConstantBufferView" Frame [This, W, W]),
        m!("list" 42 "SetGraphicsRootConstantBufferView" Frame [This, W, W]),
        m!("list" 43 "SetComputeRootShaderResourceView" Frame [This, W, W]),
        m!("list" 44 "SetGraphicsRootShaderResourceView" Frame [This, W, W]),
        m!("list" 45 "SetComputeRootUnorderedAccessView" Frame [This, W, W]),
        m!("list" 46 "SetGraphicsRootUnorderedAccessView" Frame [This, W, W]),
        m!("list" 47 "IASetIndexBuffer" Frame [This, S(&IBV)]),
        m!("list" 48 "IASetVertexBuffers" Frame [This, W, W, N(&VBV, 2)]),
        m!("list" 50 "OMSetRenderTargets" Frame [This, W, RtvArray, W, DsvPtr]),
        m!("list" 51 "ClearDepthStencilView" Frame [This, Dsv, W, F, W, W, N(&RECT, 5)]),
        m!("list" 52 "ClearRenderTargetView" Frame [This, Rtv, S(&F4), W, N(&RECT, 3)]),
        m!("list" 59 "ExecuteIndirect" Frame [This, Obj, W, Obj, W, Obj, W]),
        m!("list" 60 "CopyMemoryX" Frame [This, W, W, W, W]),
        m!("list" 68 "OMSetDepthBounds" Frame [This, F, F]),
        m!("list" 69 "WriteValueBottomOfPipe32X" Frame [This, W, W, W, W]),
        m!("list" 70 "WriteValueBottomOfPipe64X" Frame [This, W, W, W, W]),
        m!("list" 71 "WaitOnMemory32X" Frame [This, W, W, W]),
        m!("list" 72 "WaitOnMemory64X" Frame [This, W, W, W]),
        m!("list" 73 "SetPixelShaderDepthOrderX" Frame [This, Ign]),
        m!("list" 78 "DispatchX" Frame [This, W, W, W, W]),
        m!("list" 83 "CopyTextureRegionX" Frame [This, S(&COPY_LOC), W, W, W, S(&COPY_LOC), S(&BOX), W]),
        m!("list" 84 "CopyResourceX" Frame [This, Obj, Obj, W]),
        m!("list" 98 "DispatchMeshX" Frame [This, W, W, W, W]),
        m!("list" 99 "SetDriverHintX" Frame [This, W, W]),
        m!("list" 124 "RSSetShadingRate" Frame [This, Ign, Ign]),
        m!("list" 127 "DispatchMesh" Frame [This, W, W, W]),
        m!("list" 129 "PipelineSyncTopX" Frame [This, W, W, W, W]),
        m!("list" 130 "PipelineSyncBottomX" Frame [This, W, W, W, W]),
        m!("list" 137 "ResetX" Frame [This, Obj, Obj, W]),
        // Only in the newer layout, by their slot there.
        m!("list+" 142 "NewerState470" Frame [This, Ign]),
        m!("list+" 146 "Barrier" Frame [This, W, N(&BARRIER_GROUP, 1)]),
        m!("list+" 148 "AllocateUploadX" Frame [This, W, W]),
];

const DXGI_D: [Method; 3] = unknown!("dxgi_device");
const DXGI_A: [Method; 3] = unknown!("adapter");
const DXGI_F: [Method; 3] = unknown!("factory");
const DXGI_O: [Method; 3] = unknown!("output");
static DXGI: &[Method] = &[
        DXGI_D[0], DXGI_D[1], DXGI_D[2],
        m!("dxgi_device" 6 "GetParent" Journal [This, Iid, Out]),
        m!("dxgi_device" 7 "GetAdapter" Journal [This, Out]),
        DXGI_A[0], DXGI_A[1], DXGI_A[2],
        m!("adapter" 6 "GetParent" Journal [This, Iid, Out]),
        m!("adapter" 7 "EnumOutputs" Journal [This, W, Out]),
        m!("adapter" 8 "GetDesc" Journal [This, Ign]),
        DXGI_F[0], DXGI_F[1], DXGI_F[2],
        m!("factory" 7 "EnumAdapters" Journal [This, W, Out]),
        m!("factory" 12 "EnumAdapters1" Journal [This, W, Out]),
        DXGI_O[0], DXGI_O[1], DXGI_O[2],
        m!("output" 6 "GetParent" Journal [This, Iid, Out]),
        m!("output" 21 "GetDisplayModeList" Journal [This, W, W, Ign, Ign]),
];

/// The module exports the title calls (`d3d12_xs.dll`), by their slot in
/// `crate::tap_export`.
static EXPORTS: &[Method] = &[
    m!("exports" 0 "D3D12ConfigureVirtualMemoryX" Journal [S(&VMEM)]),
    m!("exports" 1 "D3D12XboxCreateDevice" Journal [Ign, S(&PARAMS), Iid, Out]),
    // The blob the host makes is the API's own form: what
    // `CreateRootSignature` is given is kept.
    m!("exports" 2 "D3D12SerializeRootSignature" Journal [S(&ROOT_DESC), W, Out, Out]),
    m!("exports" 3 "D3D12SerializeVersionedRootSignature" Journal [S(&ROOT_VDESC), Out, Out]),
    m!("exports" 4 "D3D12CreateRootSignatureDeserializer" Journal [Bytes(1), W, Iid, Out]),
];

/// Every method, in one list.
pub fn methods() -> impl Iterator<Item = &'static Method> {
    DEVICE
        .iter()
        .chain(OTHERS.iter())
        .chain(MORE.iter())
        .chain(LIST.iter())
        .chain(DXGI.iter())
        .chain(EXPORTS.iter())
}

/// The method of `family` at canonical slot `slot`.
pub fn find(family: &str, slot: u16) -> Option<&'static Method> {
    methods().find(|m| m.family == family && m.slot == slot)
}

/// The method named by `key` ([`Method::key`]).
pub fn by_key(key: &str) -> Option<&'static Method> {
    methods().find(|m| m.key() == key)
}

/// A table's layout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Layout {
    Old,
    /// Queues of newer titles: two more methods before `Signal`.
    NewerQueue,
    /// Lists of newer titles: two more before `ExecuteIndirect`, and three
    /// of their own at the end.
    NewerList,
}

/// The family and slot a method is named by, for slot `slot` of a table of
/// `family` in `layout`.
pub fn canonical(family: &'static str, layout: Layout, slot: usize) -> (&'static str, u16) {
    let slot16 = slot as u16;
    match layout {
        Layout::Old => (family, slot16),
        Layout::NewerQueue => match slot {
            14 | 15 => ("queue+", slot16),
            s if s >= 16 => (family, slot16 - 2),
            _ => (family, slot16),
        },
        Layout::NewerList => match slot {
            142 | 146 | 148 => ("list+", slot16),
            59 | 60 => ("list+", slot16),
            s if s >= 61 => (family, slot16 - 2),
            _ => (family, slot16),
        },
    }
}
