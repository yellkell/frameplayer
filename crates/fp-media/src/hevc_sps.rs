//! Lowering the picture buffer an HEVC stream declares, in place.
//!
//! The Frame's iris driver in SteamOS 0.5.11 (kernel 7.2) refuses to start
//! decoding an 8192x4096 stream whose SPS declares a 6-picture buffer
//! (`sps_max_dec_pic_buffering_minus1 = 5`, hevc_nvenc's default; legal at
//! level 6.1): it asks for 8 capture buffers and STREAMON fails with ENOMEM.
//! The same stream declaring 5 pictures decodes: every picture comes out,
//! bit for bit, only up to two places early in the output order, because
//! the decoder now hands pictures out as soon as its smaller buffer fills.
//! So the V4L2 decoder retries a refused stream with the declared size
//! lowered ([`cap_dpb`]) and puts its output back in order by timestamp
//! ([`reorder_depth`]).
//!
//! Only the Exp-Golomb code of the field is rewritten, and only to a value
//! whose code has the same length, so no bit moves and the NAL keeps its
//! size.

/// The declared size the driver takes at 8192x4096, as `minus1`: 5 pictures.
pub(crate) const DPB_CAP_MINUS1: u32 = 4;

/// NAL unit type of a sequence parameter set.
const NAL_SPS: u8 = 33;
/// The fields sit near the start of the SPS; with every sub-layer's
/// profile and level present they still end well inside this many bytes.
const PREFIX: usize = 192;

/// How many decoded pictures to hold back and sort by timestamp after
/// lowering a declared buffer from `was_minus1` to [`DPB_CAP_MINUS1`]. With
/// one picture less (6 to 5) the Frame's decoder hands pictures out at most
/// two places early.
pub(crate) fn reorder_depth(was_minus1: u32) -> usize {
    2 * was_minus1.saturating_sub(DPB_CAP_MINUS1) as usize + 1
}

/// A NAL unit's bytes with the emulation prevention bytes taken out, and
/// where each remaining byte sits in the NAL.
struct Rbsp {
    bytes: Vec<u8>,
    at: Vec<usize>,
}

impl Rbsp {
    fn new(nal: &[u8]) -> Rbsp {
        let mut r = Rbsp {
            bytes: Vec::with_capacity(nal.len()),
            at: Vec::with_capacity(nal.len()),
        };
        let mut zeros = 0;
        for (i, &b) in nal.iter().enumerate() {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            r.bytes.push(b);
            r.at.push(i);
        }
        r
    }
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Bits<'_> {
    fn u(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self.data.get(self.pos >> 3)?;
            v = (v << 1) | u32::from((byte >> (7 - (self.pos & 7))) & 1);
            self.pos += 1;
        }
        Some(v)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        self.pos += n;
        (self.pos <= self.data.len() * 8).then_some(())
    }

    /// An unsigned Exp-Golomb code: its value and its length in bits.
    fn ue(&mut self) -> Option<(u32, u32)> {
        let mut zeros = 0;
        while self.u(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let rest = if zeros == 0 { 0 } else { self.u(zeros)? };
        Some(((1u32 << zeros) - 1 + rest, 2 * zeros + 1))
    }
}

/// One `sps_max_dec_pic_buffering_minus1[i]`: where its code starts in the
/// RBSP (in bits), the code's length, its value, and the
/// `sps_max_num_reorder_pics[i]` after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DpbField {
    bit: usize,
    len: u32,
    minus1: u32,
    reorder: u32,
}

/// The declared buffer sizes of an SPS (H.265 7.3.2.2), one per signalled
/// sub-layer.
fn dpb_fields(rbsp: &[u8]) -> Option<Vec<DpbField>> {
    let mut b = Bits { data: rbsp, pos: 0 };
    b.skip(16)?; // NAL unit header
    b.skip(4)?; // sps_video_parameter_set_id
    let sub_layers_minus1 = b.u(3)? as usize;
    b.skip(1)?; // sps_temporal_id_nesting_flag
    // profile_tier_level: 88 bits of general profile, 8 of general level.
    b.skip(96)?;
    let mut present = Vec::new();
    for _ in 0..sub_layers_minus1 {
        present.push((b.u(1)? == 1, b.u(1)? == 1));
    }
    if sub_layers_minus1 > 0 {
        b.skip(2 * (8 - sub_layers_minus1))?;
    }
    for (profile, level) in present {
        // sub_layer profile (88 bits) and sub_layer_level_idc (8).
        let bits = usize::from(profile) * 88 + usize::from(level) * 8;
        b.skip(bits)?;
    }
    b.ue()?; // sps_seq_parameter_set_id
    if b.ue()?.0 == 3 {
        b.skip(1)?; // separate_colour_plane_flag
    }
    b.ue()?; // pic_width_in_luma_samples
    b.ue()?; // pic_height_in_luma_samples
    if b.u(1)? == 1 {
        for _ in 0..4 {
            b.ue()?; // conformance window
        }
    }
    b.ue()?; // bit_depth_luma_minus8
    b.ue()?; // bit_depth_chroma_minus8
    b.ue()?; // log2_max_pic_order_cnt_lsb_minus4
    let every_sub_layer = b.u(1)? == 1; // sps_sub_layer_ordering_info_present_flag
    let first = if every_sub_layer {
        0
    } else {
        sub_layers_minus1
    };
    let mut fields = Vec::new();
    for _ in first..=sub_layers_minus1 {
        let bit = b.pos;
        let (minus1, len) = b.ue()?;
        let reorder = b.ue()?.0;
        b.ue()?; // sps_max_latency_increase_plus1
        fields.push(DpbField {
            bit,
            len,
            minus1,
            reorder,
        });
    }
    Some(fields)
}

/// Lowers the declared picture buffer of one SPS NAL unit (header included,
/// start code not) to `cap_minus1`. Returns the largest value it replaced,
/// or `None` when the SPS was left as it is: nothing above the cap, a code
/// of another length, fewer pictures than the stream reorders, or bytes
/// that would then need different emulation prevention.
fn cap_sps(nal: &mut [u8], cap_minus1: u32) -> Option<u32> {
    let prefix = nal.len().min(PREFIX);
    let rbsp = Rbsp::new(&nal[..prefix]);
    let fields = dpb_fields(&rbsp.bytes)?;
    let over: Vec<DpbField> = fields
        .into_iter()
        .filter(|f| f.minus1 > cap_minus1)
        .collect();
    let was = over.iter().map(|f| f.minus1).max()?;
    let cap_len = 2 * (cap_minus1 + 1).ilog2() + 1;
    if over
        .iter()
        .any(|f| f.len != cap_len || f.reorder > cap_minus1)
    {
        return None;
    }
    let mut patched = nal[..prefix].to_vec();
    for f in &over {
        // The code of `cap_minus1`: cap_minus1 + 1 written in `len` bits.
        for k in 0..f.len as usize {
            let bit = f.bit + k;
            let value = ((cap_minus1 + 1) >> (f.len as usize - 1 - k)) & 1;
            let byte = *rbsp.at.get(bit >> 3)?;
            let mask = 1u8 << (7 - (bit & 7));
            if value == 1 {
                patched[byte] |= mask;
            } else {
                patched[byte] &= !mask;
            }
        }
    }
    // The emulation prevention bytes must still be the same ones, and no
    // start code may have appeared.
    let after = Rbsp::new(&patched);
    let start_code = patched
        .windows(3)
        .any(|w| w[0] == 0 && w[1] == 0 && w[2] < 3);
    if after.at != rbsp.at || start_code {
        return None;
    }
    if dpb_fields(&after.bytes)?
        .iter()
        .any(|f| f.minus1 > cap_minus1)
    {
        return None;
    }
    nal[..prefix].copy_from_slice(&patched);
    Some(was)
}

/// Lowers the declared picture buffer of every SPS at the start of an
/// Annex B access unit to `cap_minus1`. Returns the largest value replaced,
/// if any was. Parameter sets come before the first slice, so the search
/// ends there.
pub(crate) fn cap_dpb(annexb: &mut [u8], cap_minus1: u32) -> Option<u32> {
    let mut was: Option<u32> = None;
    let mut i = 0;
    while i + 3 < annexb.len() {
        if annexb[i..i + 3] != [0, 0, 1] {
            i += 1;
            continue;
        }
        let start = i + 3;
        let nal_type = (annexb[start] >> 1) & 0x3f;
        if nal_type < 32 {
            break; // a slice: no parameter sets after it
        }
        let end = annexb[start..]
            .windows(3)
            .position(|w| w == [0, 0, 1] || w == [0, 0, 0])
            .map_or(annexb.len(), |p| start + p);
        if nal_type == NAL_SPS
            && let Some(v) = cap_sps(&mut annexb[start..end], cap_minus1)
        {
            was = Some(was.map_or(v, |w| w.max(v)));
        }
        i = end;
    }
    was
}

#[cfg(test)]
mod tests {
    use super::*;

    /// hevc_nvenc (Lavc 61.19), 8192x4096, default settings: 6 pictures.
    const NVENC_DEFAULT: [u8; 64] = [
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0xb7, 0xa0, 0x00, 0x40, 0x02, 0x00, 0x10, 0x01, 0x65, 0x99, 0xd2, 0x90, 0x84,
        0x64, 0x6f, 0xd4, 0x30, 0x16, 0xa0, 0x20, 0x20, 0x20, 0x80, 0x00, 0x01, 0xf4, 0x80, 0x00,
        0x75, 0x30, 0x30, 0x02, 0xef, 0x28, 0x80, 0x00, 0x05, 0xb8, 0xd8, 0x00, 0x00, 0x03, 0x00,
        0x98, 0x96, 0x80, 0x20,
    ];
    /// The same encoder with `-dpb_size 4`: 5 pictures.
    const NVENC_DPB4: [u8; 64] = [
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0xb7, 0xa0, 0x00, 0x40, 0x02, 0x00, 0x10, 0x01, 0x65, 0x95, 0xd2, 0x90, 0x84,
        0x64, 0x5f, 0xd0, 0xc0, 0x5a, 0x80, 0x80, 0x80, 0x82, 0x00, 0x00, 0x07, 0xd2, 0x00, 0x01,
        0xd4, 0xc0, 0xc0, 0x0b, 0xbc, 0xa2, 0x00, 0x00, 0x16, 0xe3, 0x60, 0x00, 0x00, 0x03, 0x02,
        0x62, 0x5a, 0x00, 0x80,
    ];
    /// An 8192x4096 Main 10 stream as its publisher encoded it: 5 pictures.
    const PUBLISHED: [u8; 46] = [
        0x42, 0x01, 0x01, 0x22, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0xb7, 0xa0, 0x00, 0x40, 0x02, 0x00, 0x10, 0x01, 0x36, 0x59, 0x59, 0xa4, 0x93,
        0x2b, 0xc0, 0x5a, 0x80, 0x80, 0x80, 0xf0, 0x80, 0x00, 0x01, 0xf4, 0x80, 0x00, 0x75, 0x30,
        0x04,
    ];

    fn declared(sps: &[u8]) -> Vec<(u32, u32)> {
        dpb_fields(&Rbsp::new(sps).bytes)
            .unwrap()
            .iter()
            .map(|f| (f.minus1, f.reorder))
            .collect()
    }

    #[test]
    fn reads_the_declared_buffer() {
        assert_eq!(declared(&NVENC_DEFAULT), [(5, 2)]);
        assert_eq!(declared(&NVENC_DPB4), [(4, 2)]);
        assert_eq!(declared(&PUBLISHED), [(4, 2)]);
    }

    #[test]
    fn lowers_six_pictures_to_five_and_nothing_else() {
        let mut sps = NVENC_DEFAULT;
        assert_eq!(cap_sps(&mut sps, DPB_CAP_MINUS1), Some(5));
        assert_eq!(declared(&sps), [(4, 2)]);
        // One byte differs: the code 00110 became 00101.
        let changed: Vec<usize> = (0..sps.len())
            .filter(|&i| sps[i] != NVENC_DEFAULT[i])
            .collect();
        assert_eq!(changed, [26]);
        assert_eq!((NVENC_DEFAULT[26], sps[26]), (0x99, 0x95));
        // Already there: left alone.
        assert_eq!(cap_sps(&mut sps, DPB_CAP_MINUS1), None);
        for mut ok in [NVENC_DPB4.to_vec(), PUBLISHED.to_vec()] {
            let before = ok.clone();
            assert_eq!(cap_sps(&mut ok, DPB_CAP_MINUS1), None);
            assert_eq!(ok, before);
        }
    }

    #[test]
    fn refuses_what_it_cannot_do_in_place() {
        // Below what the stream reorders.
        let mut sps = NVENC_DEFAULT;
        assert_eq!(cap_sps(&mut sps, 1), None);
        // A code of another length (2 pictures: 3 bits, 6 pictures: 5 bits).
        assert_eq!(cap_sps(&mut sps, 2), None);
        assert_eq!(sps, NVENC_DEFAULT);
        // Cut short, or not an SPS at all.
        assert_eq!(cap_sps(&mut NVENC_DEFAULT[..20].to_vec(), 4), None);
        assert_eq!(cap_sps(&mut [], 4), None);
    }

    #[test]
    fn finds_the_sps_in_an_access_unit() {
        // AUD, VPS (stand-in), SPS, PPS (stand-in), a slice whose payload
        // happens to look like an SPS start.
        let mut au = Vec::new();
        au.extend([0, 0, 0, 1, 0x46, 0x01, 0x50]);
        au.extend([0, 0, 0, 1, 0x40, 0x01, 0x0c, 0x01]);
        au.extend([0, 0, 0, 1]);
        let sps_at = au.len();
        au.extend(NVENC_DEFAULT);
        au.extend([0, 0, 1, 0x44, 0x01, 0xc1]);
        au.extend([0, 0, 1, 0x26, 0x01, 0xaf]);
        let slice_copy = au.len() + 3;
        au.extend([0, 0, 1]);
        au.extend(NVENC_DEFAULT);
        let before = au.clone();
        assert_eq!(cap_dpb(&mut au, DPB_CAP_MINUS1), Some(5));
        assert_eq!(au[sps_at + 26], 0x95);
        assert_eq!(au[slice_copy + 26], 0x99, "nothing after the first slice");
        assert_eq!(au.len(), before.len());
        assert_eq!(cap_dpb(&mut au, DPB_CAP_MINUS1), None);
        // No parameter sets: untouched.
        let mut slice_only = vec![0, 0, 1, 0x02, 0x01, 0xd0, 0x10];
        assert_eq!(cap_dpb(&mut slice_only, DPB_CAP_MINUS1), None);
        assert_eq!(cap_dpb(&mut [], DPB_CAP_MINUS1), None);
    }

    #[test]
    fn holds_back_enough_pictures_to_sort() {
        assert_eq!(reorder_depth(5), 3);
        assert_eq!(reorder_depth(6), 5);
        assert_eq!(reorder_depth(4), 1);
    }
}
