//! A descriptor slot as a view description (not the old core's bytes): what
//! the start image's slot table and the window's `R_SLOTS` records carry,
//! so that a player writes each slot through the core under test with the
//! create-view call named by its kind.

/// One slot: its handle (the title's CPU descriptor address) and what it
/// holds.
#[derive(Clone, Debug, PartialEq)]
pub struct Slot {
    pub handle: u64,
    pub view: SlotView,
}

/// What a slot holds, by the create call that makes it.
#[derive(Clone, Debug, PartialEq)]
pub enum SlotView {
    /// Zero bytes (only in `R_SLOTS`: a slot the title cleared).
    Empty,
    /// `CreateConstantBufferView`: GPU address, size.
    Constant { address: u64, size: u32 },
    /// `CreateShaderResourceView`: resource object, description (none: null).
    Shader { resource: u64, desc: Option<[u32; 10]> },
    /// `CreateUnorderedAccessView`: resource, counter resource, description.
    Unordered { resource: u64, counter: u64, desc: Option<[u32; 10]> },
    /// `CreateSampler`.
    Sampler([u32; 13]),
    /// `CreateSamplerX` (the console's sampler description).
    ConsoleSampler([u32; 27]),
    /// `CreatePlacedShaderResourceViewX` / `...UnorderedAccessViewX`: the
    /// resource description and the view description (filler words zero).
    Placed { unordered: bool, resource: [u32; 14], desc: [u32; 16] },
    /// `CreateRenderTargetView`: resource, description (none: null).
    RenderTarget { resource: u64, desc: Option<[u32; 6]> },
    /// `CreateDepthStencilView`.
    DepthStencil { resource: u64, desc: Option<[u32; 6]> },
    /// A view of a resource released since: the slot names nothing alive
    /// (a player may leave it as it is). The old core's entry and generation.
    Stale { entry: u32, generation: u32 },
    /// Bytes that are no record of the old core (other data in heap memory):
    /// the old core reads a null descriptor there. The first 16 of them.
    Null([u8; 16]),
    /// A record of the old core's that the recorder could not decode: the
    /// first 16 bytes. Must not happen (counted as unknown encodings).
    Unknown([u8; 16]),
}

pub const K_EMPTY: u8 = 0;
pub const K_CONSTANT: u8 = 1;
pub const K_SHADER: u8 = 2;
pub const K_UNORDERED: u8 = 3;
pub const K_SAMPLER: u8 = 4;
pub const K_CONSOLE_SAMPLER: u8 = 5;
pub const K_PLACED: u8 = 6;
pub const K_RTV: u8 = 7;
pub const K_DSV: u8 = 8;
pub const K_NULL: u8 = 9;
pub const K_STALE: u8 = 0xfe;
pub const K_UNKNOWN: u8 = 0xff;

fn words<const N: usize>(out: &mut Vec<u8>, w: &[u32; N]) {
    for v in w {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

fn opt<const N: usize>(out: &mut Vec<u8>, d: &Option<[u32; N]>) {
    out.push(u8::from(d.is_some()));
    words(out, &d.unwrap_or([0; N]));
}

impl Slot {
    /// Appends the slot's record: handle u64, kind u8, the kind's payload.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.handle.to_le_bytes());
        match &self.view {
            SlotView::Empty => out.push(K_EMPTY),
            SlotView::Constant { address, size } => {
                out.push(K_CONSTANT);
                out.extend_from_slice(&address.to_le_bytes());
                out.extend_from_slice(&size.to_le_bytes());
            }
            SlotView::Shader { resource, desc } => {
                out.push(K_SHADER);
                out.extend_from_slice(&resource.to_le_bytes());
                opt(out, desc);
            }
            SlotView::Unordered { resource, counter, desc } => {
                out.push(K_UNORDERED);
                out.extend_from_slice(&resource.to_le_bytes());
                out.extend_from_slice(&counter.to_le_bytes());
                opt(out, desc);
            }
            SlotView::Sampler(d) => {
                out.push(K_SAMPLER);
                words(out, d);
            }
            SlotView::ConsoleSampler(d) => {
                out.push(K_CONSOLE_SAMPLER);
                words(out, d);
            }
            SlotView::Placed { unordered, resource, desc } => {
                out.push(K_PLACED);
                out.push(u8::from(*unordered));
                words(out, resource);
                words(out, desc);
            }
            SlotView::RenderTarget { resource, desc } | SlotView::DepthStencil { resource, desc } => {
                out.push(if matches!(self.view, SlotView::RenderTarget { .. }) { K_RTV } else { K_DSV });
                out.extend_from_slice(&resource.to_le_bytes());
                opt(out, desc);
            }
            SlotView::Stale { entry, generation } => {
                out.push(K_STALE);
                out.extend_from_slice(&entry.to_le_bytes());
                out.extend_from_slice(&generation.to_le_bytes());
            }
            SlotView::Null(b) => {
                out.push(K_NULL);
                out.extend_from_slice(b);
            }
            SlotView::Unknown(b) => {
                out.push(K_UNKNOWN);
                out.extend_from_slice(b);
            }
        }
    }

    /// Reads one slot record from `b` at `*at`, moving `*at` past it.
    pub fn decode(b: &[u8], at: &mut usize) -> Option<Slot> {
        let mut take = |n: usize| -> Option<&[u8]> {
            let s = b.get(*at..at.checked_add(n)?)?;
            *at += n;
            Some(s)
        };
        let u64_ = |s: &[u8]| u64::from_le_bytes(s.try_into().unwrap());
        let handle = u64_(take(8)?);
        let kind = take(1)?[0];
        fn ws<const N: usize>(s: &[u8]) -> [u32; N] {
            std::array::from_fn(|k| u32::from_le_bytes(s[k * 4..k * 4 + 4].try_into().unwrap()))
        }
        let view = match kind {
            K_EMPTY => SlotView::Empty,
            K_CONSTANT => {
                let s = take(12)?;
                SlotView::Constant { address: u64_(&s[..8]), size: u32::from_le_bytes(s[8..12].try_into().unwrap()) }
            }
            K_SHADER => {
                let s = take(8 + 1 + 40)?;
                SlotView::Shader { resource: u64_(&s[..8]), desc: (s[8] != 0).then(|| ws::<10>(&s[9..])) }
            }
            K_UNORDERED => {
                let s = take(16 + 1 + 40)?;
                SlotView::Unordered {
                    resource: u64_(&s[..8]),
                    counter: u64_(&s[8..16]),
                    desc: (s[16] != 0).then(|| ws::<10>(&s[17..])),
                }
            }
            K_SAMPLER => SlotView::Sampler(ws::<13>(take(52)?)),
            K_CONSOLE_SAMPLER => SlotView::ConsoleSampler(ws::<27>(take(108)?)),
            K_PLACED => {
                let s = take(1 + 56 + 64)?;
                SlotView::Placed { unordered: s[0] != 0, resource: ws::<14>(&s[1..57]), desc: ws::<16>(&s[57..]) }
            }
            K_RTV | K_DSV => {
                let s = take(8 + 1 + 24)?;
                let (resource, desc) = (u64_(&s[..8]), (s[8] != 0).then(|| ws::<6>(&s[9..])));
                if kind == K_RTV {
                    SlotView::RenderTarget { resource, desc }
                } else {
                    SlotView::DepthStencil { resource, desc }
                }
            }
            K_STALE => {
                let s = take(8)?;
                let w = ws::<2>(s);
                SlotView::Stale { entry: w[0], generation: w[1] }
            }
            K_NULL => SlotView::Null(take(16)?.try_into().unwrap()),
            K_UNKNOWN => SlotView::Unknown(take(16)?.try_into().unwrap()),
            _ => return None,
        };
        Some(Slot { handle, view })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_reads_back() {
        let all = [
            SlotView::Empty,
            SlotView::Constant { address: 0x1234_5000, size: 256 },
            SlotView::Shader { resource: 7, desc: Some([1; 10]) },
            SlotView::Shader { resource: 7, desc: None },
            SlotView::Unordered { resource: 1, counter: 2, desc: Some([3; 10]) },
            SlotView::Sampler([4; 13]),
            SlotView::ConsoleSampler([5; 27]),
            SlotView::Placed { unordered: true, resource: [6; 14], desc: [7; 16] },
            SlotView::RenderTarget { resource: 8, desc: Some([9; 6]) },
            SlotView::DepthStencil { resource: 8, desc: None },
            SlotView::Stale { entry: 3, generation: 4 },
            SlotView::Null([0xcd; 16]),
            SlotView::Unknown([0xab; 16]),
        ];
        let mut b = Vec::new();
        for (k, v) in all.iter().enumerate() {
            Slot { handle: k as u64 * 32, view: v.clone() }.encode(&mut b);
        }
        let mut at = 0;
        for (k, v) in all.iter().enumerate() {
            let s = Slot::decode(&b, &mut at).unwrap();
            assert_eq!(s, Slot { handle: k as u64 * 32, view: v.clone() });
        }
        assert_eq!(at, b.len());
    }
}
