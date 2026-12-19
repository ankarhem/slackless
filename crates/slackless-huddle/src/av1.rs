//! Pure-Rust AV1 RTP depacketizer and `rav1d` AV1 video decoder for incoming Slack Huddle
//! screen shares and video streams (official Slack clients publish `#content` screen shares in AV1).

use std::ptr::NonNull;

use rav1d::include::dav1d::common::Dav1dDataProps;
use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dSettings};
use rav1d::include::dav1d::headers::{
    DAV1D_PIXEL_LAYOUT_I400, DAV1D_PIXEL_LAYOUT_I420, DAV1D_PIXEL_LAYOUT_I422,
    DAV1D_PIXEL_LAYOUT_I444,
};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib::{
    dav1d_close, dav1d_data_create, dav1d_data_unref, dav1d_default_settings, dav1d_get_picture,
    dav1d_open, dav1d_picture_unref, dav1d_send_data,
};

use crate::video::{RtpSeqStep, RtpSeqTracker, VideoFrame};
use crate::{HuddleError, Result};

/// Platform-correct negated `EAGAIN` returned by `rav1d` (`DAV1D_ERR(EAGAIN)`):
/// `-35` on macOS/BSD (`EAGAIN = 35`), `-11` on Linux/Windows (`EAGAIN = 11`).
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
))]
const NEG_EAGAIN: i32 = -35;
#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly",
)))]
const NEG_EAGAIN: i32 = -11;

/// Reads an unsigned LEB128 integer; returns `(value, bytes_consumed)`.
fn read_leb128(buf: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0usize;
    for (i, &byte) in buf.iter().take(8).enumerate() {
        value |= ((byte & 0x7f) as usize) << (i * 7);
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

/// Writes an unsigned LEB128 integer into `out`.
fn write_leb128(out: &mut Vec<u8>, mut value: usize) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            return;
        }
    }
}

/// Appends one wire OBU to a low-overhead bitstream temporal unit, restoring the
/// `obu_has_size_field` bit and LEB128 payload size expected by `rav1d` when stripped on the wire.
fn append_sized_obu(out: &mut Vec<u8>, obu: &[u8]) {
    let Some(&first) = obu.first() else {
        return;
    };
    // If the wire OBU already carries `obu_has_size_field` (bit 1), preserve it verbatim instead
    // of prepending a duplicate LEB128 size field.
    if first & 0b0000_0010 != 0 {
        out.extend_from_slice(obu);
        return;
    }
    let header_len = if first & 0b0000_0100 != 0 { 2 } else { 1 };
    if obu.len() < header_len {
        return;
    }
    out.push(first | 0b0000_0010);
    out.extend_from_slice(&obu[1..header_len]);
    write_leb128(out, obu.len() - header_len);
    out.extend_from_slice(&obu[header_len..]);
}

/// Reassembles RFC AV1 RTP packets into complete low-overhead AV1 temporal units.
#[derive(Default)]
pub struct Av1Frames {
    unit: Vec<u8>,
    partial: Vec<u8>,
    seq_tracker: RtpSeqTracker,
    broken: bool,
    needs_keyframe: bool,
}

impl Av1Frames {
    /// Total number of RTP 16-bit sequence gaps observed on this stream.
    pub fn seq_gaps(&self) -> u64 {
        self.seq_tracker.seq_gaps()
    }

    /// Returns `true` (and clears the flag) if a mid-frame sequence gap requires a PLI keyframe.
    pub fn take_needs_keyframe(&mut self) -> bool {
        std::mem::take(&mut self.needs_keyframe)
    }

    /// Push one RTP packet payload; returns `Some(temporal_unit)` when `marker` closes a valid unit.
    pub fn push(&mut self, seq: u16, marker: bool, payload: &[u8]) -> Option<Vec<u8>> {
        let Some(&header) = payload.first() else {
            match self.seq_tracker.advance(seq) {
                RtpSeqStep::Gap(_) => self.drop_in_progress(marker),
                RtpSeqStep::LateOrDuplicate => {}
                RtpSeqStep::First | RtpSeqStep::Contiguous => {
                    if marker && self.broken {
                        self.reset();
                    }
                }
            }
            return None;
        };
        let z_continues_prev = header & 0b1000_0000 != 0;
        let n_new_cvs = header & 0b0000_1000 != 0;

        let seq_gap = match self.seq_tracker.advance(seq) {
            RtpSeqStep::First | RtpSeqStep::Contiguous => false,
            RtpSeqStep::LateOrDuplicate => return None,
            RtpSeqStep::Gap(_) => true,
        };

        // An SFU routinely skips RTP sequence numbers between complete frames (e.g. dropped
        // non-reference frames, layer switches, or padding). Only treat a gap as breaking an
        // in-progress frame or a continuation packet (`Z=1`); a clean new frame (`Z=0`) when no
        // prior frame is in progress—or any New Coded Video Sequence (`N=1`, keyframe)—recovers
        // immediately instead of discarding the new frame.
        if n_new_cvs && !z_continues_prev {
            self.reset();
        } else if seq_gap {
            if !self.unit.is_empty() || !self.partial.is_empty() || z_continues_prev {
                self.broken = true;
                self.needs_keyframe = true;
            } else {
                self.reset();
            }
        }

        if self.broken {
            if marker {
                self.reset();
            }
            return None;
        }

        if self.parse_packet(payload).is_none() {
            self.unit.clear();
            self.partial.clear();
            self.needs_keyframe = true;
            self.broken = !marker;
            return None;
        }

        if !marker {
            return None;
        }
        if !self.partial.is_empty() {
            self.reset();
            return None;
        }
        let unit = std::mem::take(&mut self.unit);
        self.reset();
        (!unit.is_empty()).then_some(unit)
    }

    pub fn reset(&mut self) {
        self.unit.clear();
        self.partial.clear();
        self.broken = false;
    }

    fn drop_in_progress(&mut self, marker: bool) {
        let had_in_progress = self.broken || !self.unit.is_empty() || !self.partial.is_empty();
        self.unit.clear();
        self.partial.clear();
        self.broken = had_in_progress && !marker;
        if had_in_progress {
            self.needs_keyframe = true;
        }
    }

    fn parse_packet(&mut self, payload: &[u8]) -> Option<()> {
        /// Hard cap on a single reassembled AV1 temporal unit (8 MiB) so missing `marker` bits
        /// or malformed RTP streams can never grow memory unboundedly.
        const MAX_AV1_UNIT_BYTES: usize = 8 * 1024 * 1024;

        let (&header, mut rest) = payload.split_first()?;
        let z_continues_prev = header & 0b1000_0000 != 0;
        let y_continues_next = header & 0b0100_0000 != 0;
        let w_count = (header & 0b0011_0000) >> 4;

        if (!z_continues_prev && !self.partial.is_empty())
            || (z_continues_prev && self.partial.is_empty())
        {
            return None;
        }

        let mut idx = 0usize;
        while !rest.is_empty() {
            idx += 1;
            let (elem, next_rest) = if w_count != 0 && idx == usize::from(w_count) {
                (rest, &[][..])
            } else {
                let (len, n) = read_leb128(rest)?;
                let body = rest.get(n..)?;
                if len > body.len() {
                    return None;
                }
                (&body[..len], &body[len..])
            };
            rest = next_rest;

            if self
                .unit
                .len()
                .saturating_add(self.partial.len())
                .saturating_add(elem.len())
                > MAX_AV1_UNIT_BYTES
            {
                return None;
            }

            let is_last = rest.is_empty();
            // The header check above ensures `self.partial` is only non-empty for the first
            // element when `z_continues_prev` is set; every non-final element in this packet is
            // flushed below, so `self.partial` is already empty at the start of each new OBU.
            self.partial.extend_from_slice(elem);

            if !(is_last && y_continues_next) {
                self.flush_partial();
            }
        }
        (idx > 0 && (w_count == 0 || idx == usize::from(w_count))).then_some(())
    }

    fn flush_partial(&mut self) {
        if self.partial.is_empty() {
            return;
        }
        let obu = std::mem::take(&mut self.partial);
        append_sized_obu(&mut self.unit, &obu);
    }
}

/// Pure-Rust AV1 decoder backed by `rav1d`, converting decoded YUV420 8-bit frames directly into
/// BGRA8888 [`VideoFrame`]s ready for GPUI `RenderImage`.
pub struct Av1Decoder {
    ctx: Option<Dav1dContext>,
}

// SAFETY: `Av1Decoder` owns its `Dav1dContext` exclusively and only accesses it through `&mut self`.
unsafe impl Send for Av1Decoder {}

impl Av1Decoder {
    pub fn new() -> Result<Self> {
        let mut settings = std::mem::MaybeUninit::<Dav1dSettings>::zeroed();
        let mut ctx: Option<Dav1dContext> = None;
        // SAFETY: `settings` and `ctx` are valid stack pointers matching dav1d's C ABI.
        let res = unsafe {
            dav1d_default_settings(NonNull::new_unchecked(settings.as_mut_ptr()));
            let mut settings = settings.assume_init();
            settings.n_threads = 2;
            settings.max_frame_delay = 1;
            dav1d_open(
                NonNull::new(&mut ctx as *mut _),
                NonNull::new(&mut settings as *mut _),
            )
        };
        if res.0 < 0 || ctx.is_none() {
            return Err(HuddleError::Codec(format!(
                "rav1d init failed (code {})",
                res.0
            )));
        }
        Ok(Self { ctx })
    }

    /// Decode one AV1 low-overhead temporal unit into a BGRA8888 [`VideoFrame`].
    pub fn decode(&mut self, unit: &[u8]) -> Result<Option<VideoFrame>> {
        if unit.is_empty() {
            return Ok(None);
        }
        // Prepend a 2-byte Temporal Delimiter OBU (`obu_type=2`, `obu_has_size_field=1`, `size=0`)
        // when stripped on the RTP wire so `rav1d` flushes the decoded picture immediately.
        let starts_with_td = ((unit[0] >> 3) & 0x0f) == 2;
        let total_len = unit.len() + if starts_with_td { 0 } else { 2 };

        // SAFETY: `Dav1dData` and `Dav1dPicture` are initialized per dav1d's FFI contract and
        // released with `dav1d_picture_unref` before returning.
        unsafe {
            struct Dav1dDataGuard(Dav1dData);
            impl Drop for Dav1dDataGuard {
                fn drop(&mut self) {
                    if self.0.sz > 0 || self.0.data.is_some() || self.0.r#ref.is_some() {
                        // SAFETY: `self.0` was allocated by `dav1d_data_create` and not yet
                        // consumed by `dav1d_send_data`.
                        unsafe { dav1d_data_unref(NonNull::new(&mut self.0 as *mut _)) };
                    }
                }
            }

            let mut data = Dav1dDataGuard(Dav1dData {
                data: None,
                sz: 0,
                r#ref: None,
                m: Dav1dDataProps::default(),
            });
            let buf = dav1d_data_create(NonNull::new(&mut data.0 as *mut _), total_len);
            if buf.is_null() {
                return Err(HuddleError::Codec("rav1d buffer allocation failed".into()));
            }
            if starts_with_td {
                std::ptr::copy_nonoverlapping(unit.as_ptr(), buf, unit.len());
            } else {
                *buf = 0x12;
                *buf.add(1) = 0x00;
                std::ptr::copy_nonoverlapping(unit.as_ptr(), buf.add(2), unit.len());
            }

            let mut out_frame = None;
            let mut send_res = dav1d_send_data(self.ctx, NonNull::new(&mut data.0 as *mut _));
            let mut drain_attempts = 0u8;
            while send_res.0 == NEG_EAGAIN && drain_attempts < 8 {
                drain_attempts += 1;
                // EAGAIN: drain any queued pictures first, then retry sending the new unit.
                while let Some(frame) = self.drain_picture()? {
                    out_frame = Some(frame);
                }
                send_res = dav1d_send_data(self.ctx, NonNull::new(&mut data.0 as *mut _));
            }
            if send_res.0 < 0 {
                return Err(HuddleError::Codec(format!(
                    "rav1d send_data error {}",
                    send_res.0
                )));
            }
            drop(data);

            while let Some(frame) = self.drain_picture()? {
                out_frame = Some(frame);
            }
            Ok(out_frame)
        }
    }

    fn drain_picture(&mut self) -> Result<Option<VideoFrame>> {
        // SAFETY: every `Dav1dPicture` field is an integer or an `Option` of a non-null pointer, so
        // all-zero bytes are the empty picture `dav1d_get_picture` fills; `self.ctx` is the
        // context opened in `new`; a returned picture stays live until the `dav1d_picture_unref`
        // after `picture_to_bgra` has read it.
        unsafe {
            let mut pic = std::mem::MaybeUninit::<Dav1dPicture>::zeroed().assume_init();
            let res = dav1d_get_picture(self.ctx, NonNull::new(&mut pic as *mut _));
            if res.0 == NEG_EAGAIN {
                return Ok(None);
            }
            if res.0 < 0 {
                return Err(HuddleError::Codec(format!(
                    "rav1d get_picture error {}",
                    res.0
                )));
            }
            let frame = picture_to_bgra(&pic);
            dav1d_picture_unref(NonNull::new(&mut pic as *mut _));
            Ok(frame)
        }
    }
}

impl Drop for Av1Decoder {
    fn drop(&mut self) {
        // SAFETY: closes the `Dav1dContext` opened in `Av1Decoder::new`.
        unsafe {
            dav1d_close(NonNull::new(&mut self.ctx as *mut _));
        }
    }
}

/// Fast integer fixed-point conversion of an 8-bit or 10-bit `Dav1dPicture` (`I420`, `I422`,
/// `I444`, or `I400`) into a BGRA8888 [`VideoFrame`] for GPUI.
///
/// # Safety
///
/// `pic` must describe live planes, as a picture from `dav1d_get_picture` does until it is
/// unreferenced: `data[0]` holds `p.h` rows of `p.w` luma samples, `stride[0]` bytes apart, and
/// for a chroma layout `data[1]` and `data[2]` each hold the subsampled rows (`p.h` and `p.w`
/// halved, rounding up, along each subsampled axis), `stride[1]` bytes apart. A sample is one
/// `u8` at 8 bits per component and one native-endian `u16` at 10; strides count bytes for both.
unsafe fn picture_to_bgra(pic: &Dav1dPicture) -> Option<VideoFrame> {
    const MAX_VIDEO_DIM: usize = 8192;
    let w = pic.p.w.max(0) as usize;
    let h = pic.p.h.max(0) as usize;
    let bpc = pic.p.bpc;
    if w == 0 || h == 0 || w > MAX_VIDEO_DIM || h > MAX_VIDEO_DIM || (bpc != 8 && bpc != 10) {
        return None;
    }
    let bgra_len = w.checked_mul(h)?.checked_mul(4)?;
    let layout = pic.p.layout;
    let (cw_shift, ch_shift, has_chroma) = match layout {
        DAV1D_PIXEL_LAYOUT_I420 => (1usize, 1usize, true),
        DAV1D_PIXEL_LAYOUT_I422 => (1usize, 0usize, true),
        DAV1D_PIXEL_LAYOUT_I444 => (0usize, 0usize, true),
        DAV1D_PIXEL_LAYOUT_I400 => (0usize, 0usize, false),
        _ => return None,
    };

    let y_ptr = pic.data[0]?.as_ptr() as *const u8;
    let u_ptr = if has_chroma {
        Some(pic.data[1]?.as_ptr() as *const u8)
    } else {
        None
    };
    let v_ptr = if has_chroma {
        Some(pic.data[2]?.as_ptr() as *const u8)
    } else {
        None
    };
    let y_stride = pic.stride[0];
    let c_stride = pic.stride[1];
    let mut bgra = vec![0u8; bgra_len];

    #[inline(always)]
    fn write_yuv_pixel(dst: &mut [u8], y: i32, u: i32, v: i32) {
        let c = y - 16;
        let d = u - 128;
        let e = v - 128;
        let yy = 298 * c + 128;
        let r = (yy + 409 * e) >> 8;
        let g = (yy - 100 * d - 208 * e) >> 8;
        let b = (yy + 516 * d) >> 8;
        dst[0] = b.clamp(0, 255) as u8;
        dst[1] = g.clamp(0, 255) as u8;
        dst[2] = r.clamp(0, 255) as u8;
        dst[3] = 255;
    }

    // Hot path: 8-bit 4:2:0 processed in 2x2 blocks sharing chroma loads (zero float math).
    if bpc == 8
        && layout == DAV1D_PIXEL_LAYOUT_I420
        && let (Some(up), Some(vp)) = (u_ptr, v_ptr)
    {
        let pairs_h = h & !1;
        let pairs_w = w & !1;
        for row in (0..pairs_h).step_by(2) {
            let y_row0 = (row as isize) * y_stride;
            let y_row1 = ((row + 1) as isize) * y_stride;
            let c_row = ((row >> 1) as isize) * c_stride;
            let out_row0 = row * w * 4;
            let out_row1 = (row + 1) * w * 4;
            for col in (0..pairs_w).step_by(2) {
                let cx = (col >> 1) as isize;
                // SAFETY: `row < h` and `col < w`, so chroma sample `(row / 2, col / 2)` lies in
                // both chroma planes.
                let (u, v) = unsafe { (*up.offset(c_row + cx), *vp.offset(c_row + cx)) };
                let d = u as i32 - 128;
                let e = v as i32 - 128;
                let r_add = 409 * e + 128;
                let g_add = -100 * d - 208 * e + 128;
                let b_add = 516 * d + 128;

                let x = col as isize;
                // SAFETY: `row + 1 < h` and `col + 1 < w`, so all four samples lie in the luma
                // plane.
                let luma = unsafe {
                    [
                        *y_ptr.offset(y_row0 + x),
                        *y_ptr.offset(y_row0 + x + 1),
                        *y_ptr.offset(y_row1 + x),
                        *y_ptr.offset(y_row1 + x + 1),
                    ]
                };
                let [c00, c01, c10, c11] = luma.map(|y| (y as i32 - 16) * 298);

                let o00 = out_row0 + col * 4;
                let o01 = o00 + 4;
                let o10 = out_row1 + col * 4;
                let o11 = o10 + 4;

                for (o, cy) in [(o00, c00), (o01, c01), (o10, c10), (o11, c11)] {
                    bgra[o] = ((cy + b_add) >> 8).clamp(0, 255) as u8;
                    bgra[o + 1] = ((cy + g_add) >> 8).clamp(0, 255) as u8;
                    bgra[o + 2] = ((cy + r_add) >> 8).clamp(0, 255) as u8;
                    bgra[o + 3] = 255;
                }
            }
        }
        // Handle any trailing odd right column and/or odd bottom row without re-converting the
        // already-completed 2x2 interior.
        if pairs_w < w {
            let col = pairs_w;
            let cx = (col >> 1) as isize;
            for row in 0..pairs_h {
                let c_row = ((row >> 1) as isize) * c_stride;
                // SAFETY: `row < h` and `col == w - 1`, so the luma sample and chroma sample
                // `(row / 2, col / 2)` lie in their planes.
                let (y, u, v) = unsafe {
                    (
                        *y_ptr.offset((row as isize) * y_stride + col as isize),
                        *up.offset(c_row + cx),
                        *vp.offset(c_row + cx),
                    )
                };
                let o = (row * w + col) * 4;
                write_yuv_pixel(&mut bgra[o..o + 4], y as i32, u as i32, v as i32);
            }
        }
        if pairs_h < h {
            let row = pairs_h;
            let y_row = (row as isize) * y_stride;
            let c_row = ((row >> 1) as isize) * c_stride;
            let out_row = row * w * 4;
            for col in 0..w {
                let cx = (col >> 1) as isize;
                // SAFETY: `row == h - 1` and `col < w`, so the luma sample and chroma sample
                // `(row / 2, col / 2)` lie in their planes.
                let (y, u, v) = unsafe {
                    (
                        *y_ptr.offset(y_row + col as isize),
                        *up.offset(c_row + cx),
                        *vp.offset(c_row + cx),
                    )
                };
                let o = out_row + col * 4;
                write_yuv_pixel(&mut bgra[o..o + 4], y as i32, u as i32, v as i32);
            }
        }
        return Some(VideoFrame::from_bgra(w as u32, h as u32, bgra));
    }

    let shift16 = (bpc - 8) as u32;
    for row in 0..h {
        let y_row = (row as isize) * y_stride;
        let c_row = ((row >> ch_shift) as isize) * c_stride;
        let out_row = row * w * 4;
        for col in 0..w {
            let (y, u, v) = if bpc == 8 {
                // SAFETY: `row < h` and `col < w`, so the sample lies in the luma plane.
                let y = unsafe { *y_ptr.offset(y_row + col as isize) } as i32;
                let (u, v) = match (u_ptr, v_ptr) {
                    (Some(up), Some(vp)) => {
                        let cx = (col >> cw_shift) as isize;
                        // SAFETY: chroma sample `(row >> ch_shift, col >> cw_shift)` lies in both
                        // chroma planes.
                        let (u, v) = unsafe { (*up.offset(c_row + cx), *vp.offset(c_row + cx)) };
                        (u as i32, v as i32)
                    }
                    _ => (128, 128),
                };
                (y, u, v)
            } else {
                // SAFETY: `row < h` and `col < w`, so the two-byte sample lies in the luma plane;
                // `read_unaligned` makes no alignment demand on the plane or its stride.
                let y16 = unsafe {
                    std::ptr::read_unaligned(y_ptr.offset(y_row + (col * 2) as isize) as *const u16)
                };
                let y = (y16 >> shift16) as i32;
                let (u, v) = match (u_ptr, v_ptr) {
                    (Some(up), Some(vp)) => {
                        let cx = ((col >> cw_shift) * 2) as isize;
                        // SAFETY: two-byte chroma sample `(row >> ch_shift, col >> cw_shift)` lies
                        // in both chroma planes; `read_unaligned` makes no alignment demand.
                        let (u16v, v16v) = unsafe {
                            (
                                std::ptr::read_unaligned(up.offset(c_row + cx) as *const u16),
                                std::ptr::read_unaligned(vp.offset(c_row + cx) as *const u16),
                            )
                        };
                        ((u16v >> shift16) as i32, (v16v >> shift16) as i32)
                    }
                    _ => (128, 128),
                };
                (y, u, v)
            };
            let o = out_row + col * 4;
            write_yuv_pixel(&mut bgra[o..o + 4], y, u, v);
        }
    }
    Some(VideoFrame::from_bgra(w as u32, h as u32, bgra))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_obu(obu_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut v = vec![obu_type << 3];
        v.extend_from_slice(payload);
        v
    }

    fn make_rtp_packet(z: bool, y: bool, elems: &[&[u8]]) -> Vec<u8> {
        let mut h = 0u8;
        if z {
            h |= 0b1000_0000;
        }
        if y {
            h |= 0b0100_0000;
        }
        let mut out = vec![h];
        for e in elems {
            write_leb128(&mut out, e.len());
            out.extend_from_slice(e);
        }
        out
    }

    #[test]
    fn av1_frames_reassembles_split_obus_and_restores_size_field() {
        let mut f = Av1Frames::default();
        let mut obu = make_obu(6, b"hello");
        let tail = obu.split_off(3);
        assert!(
            f.push(10, false, &make_rtp_packet(false, true, &[&obu]))
                .is_none()
        );
        let unit = f
            .push(11, true, &make_rtp_packet(true, false, &[&tail]))
            .expect("temporal unit");
        assert_eq!(unit, vec![(6 << 3) | 0b10, 5, b'h', b'e', b'l', b'l', b'o']);
    }

    #[test]
    fn av1_frames_recovers_after_sequence_gap_between_complete_frames() {
        let mut f = Av1Frames::default();
        let obu1 = make_obu(6, b"one");
        let u1 = f
            .push(10, true, &make_rtp_packet(false, false, &[&obu1]))
            .expect("first unit");
        assert_eq!(u1, vec![(6 << 3) | 0b10, 3, b'o', b'n', b'e']);

        // SFU skips seq 11..14 and delivers a fresh keyframe starting at seq 15 (2 packets).
        let mut obu2 = make_obu(6, b"keyframe");
        let tail = obu2.split_off(4);
        assert!(
            f.push(15, false, &make_rtp_packet(false, true, &[&obu2]))
                .is_none()
        );
        let u2 = f
            .push(16, true, &make_rtp_packet(true, false, &[&tail]))
            .expect("frame after inter-frame seq gap must not be dropped");
        assert_eq!(
            u2,
            vec![
                (6 << 3) | 0b10,
                8,
                b'k',
                b'e',
                b'y',
                b'f',
                b'r',
                b'a',
                b'm',
                b'e'
            ]
        );
    }

    #[test]
    fn append_sized_obu_preserves_already_sized_obus() {
        let already_sized = vec![(6 << 3) | 0b10, 2, b'h', b'i'];
        let mut out = Vec::new();
        append_sized_obu(&mut out, &already_sized);
        assert_eq!(out, already_sized);
    }

    #[test]
    fn av1_decoder_initializes_cleanly() {
        let _dec = Av1Decoder::new().expect("rav1d should initialize");
    }

    fn make_rtp_packet_w(z: bool, y: bool, w: u8, n: bool, elems: &[&[u8]]) -> Vec<u8> {
        let mut h = (w & 0b11) << 4;
        if z {
            h |= 0b1000_0000;
        }
        if y {
            h |= 0b0100_0000;
        }
        if n {
            h |= 0b0000_1000;
        }
        let mut out = vec![h];
        for (i, e) in elems.iter().enumerate() {
            let idx = (i + 1) as u8;
            if w == 0 || idx < w {
                write_leb128(&mut out, e.len());
            }
            out.extend_from_slice(e);
        }
        out
    }

    #[test]
    fn leb128_round_trips_multibyte_and_rejects_truncated_and_overflow() {
        for &val in &[0usize, 1, 127, 128, 300, 16_383, 16_384, 2_097_151] {
            let mut buf = Vec::new();
            write_leb128(&mut buf, val);
            assert_eq!(read_leb128(&buf), Some((val, buf.len())));
        }
        // Multi-byte lengths match expected LEB128 byte counts.
        let mut b128 = Vec::new();
        write_leb128(&mut b128, 128);
        assert_eq!(b128, vec![0x80, 0x01]);
        let mut b16384 = Vec::new();
        write_leb128(&mut b16384, 16_384);
        assert_eq!(b16384, vec![0x80, 0x80, 0x01]);

        // Empty and truncated varints return None.
        assert_eq!(read_leb128(&[]), None);
        assert_eq!(read_leb128(&[0x80]), None);
        assert_eq!(read_leb128(&[0x85, 0x80, 0xff]), None);

        // >8-byte varint overflow returns None.
        let overflow = [0x81u8; 9];
        assert_eq!(read_leb128(&overflow), None);
    }

    #[test]
    fn append_sized_obu_handles_extended_header_truncated_and_empty() {
        // Empty OBU is a no-op.
        let mut out = Vec::new();
        append_sized_obu(&mut out, &[]);
        assert!(out.is_empty());

        // Extended OBU header (`obu_extension_flag` bit 2 = 0x04) keeps 2 header bytes before size.
        let ext_header = (6u8 << 3) | 0b0000_0100;
        let ext_byte = 0b0010_1000;
        let ext_obu = vec![ext_header, ext_byte, b'a', b'b', b'c'];
        append_sized_obu(&mut out, &ext_obu);
        assert_eq!(
            out,
            vec![ext_header | 0b0000_0010, ext_byte, 3, b'a', b'b', b'c']
        );

        // Truncated extended OBU (only 1 byte present) is safely skipped.
        let mut out_trunc = Vec::new();
        append_sized_obu(&mut out_trunc, &[ext_header]);
        assert!(out_trunc.is_empty());

        // Multi-byte payload size (>127 bytes) encodes a 2-byte LEB128 length.
        let mut large_obu = vec![6u8 << 3];
        large_obu.extend(vec![0x42u8; 200]);
        let mut out_large = Vec::new();
        append_sized_obu(&mut out_large, &large_obu);
        assert_eq!(out_large[0], (6u8 << 3) | 0b10);
        assert_eq!(read_leb128(&out_large[1..]), Some((200, 2)));
        assert_eq!(out_large.len(), 1 + 2 + 200);
    }

    #[test]
    fn parse_packet_handles_w_1_2_3_multi_obu_and_trailing_y_continuation() {
        // W = 1: single OBU with no length prefix.
        let mut f = Av1Frames::default();
        let o1 = make_obu(1, b"seq");
        let u = f
            .push(1, true, &make_rtp_packet_w(false, false, 1, false, &[&o1]))
            .expect("W=1 unit");
        assert_eq!(u, vec![(1 << 3) | 0b10, 3, b's', b'e', b'q']);

        // W = 2: first OBU length-prefixed, second OBU consumes remainder.
        let o2 = make_obu(6, b"frm");
        let u = f
            .push(
                2,
                true,
                &make_rtp_packet_w(false, false, 2, false, &[&o1, &o2]),
            )
            .expect("W=2 unit");
        assert_eq!(
            u,
            vec![
                (1 << 3) | 0b10,
                3,
                b's',
                b'e',
                b'q',
                (6 << 3) | 0b10,
                3,
                b'f',
                b'r',
                b'm',
            ]
        );

        // W = 3 with trailing Y = 1 continuation into next packet (W = 1, Z = 1).
        let o3 = make_obu(3, b"hdr");
        let mut o4 = make_obu(6, b"splitbody");
        let o4_tail = o4.split_off(4);
        assert!(
            f.push(
                3,
                false,
                &make_rtp_packet_w(false, true, 3, false, &[&o1, &o3, &o4])
            )
            .is_none()
        );
        let u = f
            .push(
                4,
                true,
                &make_rtp_packet_w(true, false, 1, false, &[&o4_tail]),
            )
            .expect("W=3 + Y=1 continuation");
        let mut expected = Vec::new();
        append_sized_obu(&mut expected, &o1);
        append_sized_obu(&mut expected, &o3);
        append_sized_obu(&mut expected, &make_obu(6, b"splitbody"));
        assert_eq!(u, expected);

        // W = 2 with Y = 1 continuation on second element.
        let mut o5 = make_obu(6, b"abcdef");
        let o5_tail = o5.split_off(3);
        assert!(
            f.push(
                5,
                false,
                &make_rtp_packet_w(false, true, 2, false, &[&o1, &o5])
            )
            .is_none()
        );
        let u = f
            .push(
                6,
                true,
                &make_rtp_packet_w(true, false, 1, false, &[&o5_tail]),
            )
            .expect("W=2 + Y=1 continuation");
        let mut exp2 = Vec::new();
        append_sized_obu(&mut exp2, &o1);
        append_sized_obu(&mut exp2, &make_obu(6, b"abcdef"));
        assert_eq!(u, exp2);
    }

    #[test]
    fn av1_frames_mid_frame_gap_n_cvs_recovery_and_seq_wraparound() {
        let mut f = Av1Frames::default();
        let mut obu = make_obu(6, b"hello_world");
        let tail = obu.split_off(4);

        // Start a frame at seq 100 (Y=1, marker=false).
        assert!(
            f.push(100, false, &make_rtp_packet(false, true, &[&obu]))
                .is_none()
        );
        // Mid-frame seq gap (skip 101, arrive 102 with marker=false) -> broken = true.
        assert!(
            f.push(102, false, &make_rtp_packet(true, true, &[&tail]))
                .is_none()
        );
        assert!(f.broken);
        // Subsequent packet with marker=true discards the broken frame and resets.
        assert!(
            f.push(103, true, &make_rtp_packet(true, false, &[&tail]))
                .is_none()
        );
        assert!(!f.broken);

        // Next clean frame recovers immediately.
        let clean = make_obu(6, b"ok");
        assert!(
            f.push(104, true, &make_rtp_packet(false, false, &[&clean]))
                .is_some()
        );

        // Break a frame, then recover immediately on N=1 && Z=0 even before a marker clears `broken`.
        assert!(
            f.push(105, false, &make_rtp_packet(false, true, &[&obu]))
                .is_none()
        );
        assert!(
            f.push(107, false, &make_rtp_packet(true, false, &[&tail]))
                .is_none()
        );
        assert!(f.broken);
        // N=1 && Z=1 must NOT reset; stays broken.
        assert!(
            f.push(
                108,
                false,
                &make_rtp_packet_w(true, false, 1, true, &[&clean])
            )
            .is_none()
        );
        assert!(f.broken);
        // N=1 && Z=0 resets and delivers the new CVS keyframe cleanly!
        let cvs = f
            .push(
                109,
                true,
                &make_rtp_packet_w(false, false, 1, true, &[&clean]),
            )
            .expect("N=1 && Z=0 must recover from broken state");
        assert_eq!(cvs, vec![(6 << 3) | 0b10, 2, b'o', b'k']);

        // 16-bit RTP sequence wraparound: 65535 -> 0 mid-frame succeeds without triggering a gap.
        let mut f_wrap = Av1Frames::default();
        assert!(
            f_wrap
                .push(65535, false, &make_rtp_packet(false, true, &[&obu]))
                .is_none()
        );
        let wrapped = f_wrap
            .push(0, true, &make_rtp_packet(true, false, &[&tail]))
            .expect("65535 -> 0 must wrap seamlessly");
        let mut expected = Vec::new();
        append_sized_obu(&mut expected, &make_obu(6, b"hello_world"));
        assert_eq!(wrapped, expected);
    }

    #[test]
    fn av1_frames_protocol_violation_edge_cases() {
        let mut f = Av1Frames::default();
        let o1 = make_obu(6, b"abc");

        // Empty payload updates last_seq and returns None.
        assert!(f.push(1, false, &[]).is_none());
        assert_eq!(f.seq_tracker.last_seq(), Some(1));

        // Z=0 while partial is non-empty is a protocol violation -> marks broken and resets on marker.
        assert!(
            f.push(2, false, &make_rtp_packet(false, true, &[&o1]))
                .is_none()
        );
        assert!(
            f.push(3, true, &make_rtp_packet(false, false, &[&o1]))
                .is_none()
        );
        assert!(!f.broken);

        // Marker=true with Y=1 leaves non-empty partial -> discarded and reset.
        assert!(
            f.push(4, true, &make_rtp_packet(false, true, &[&o1]))
                .is_none()
        );
        assert!(f.partial.is_empty());
        assert!(f.unit.is_empty());

        // Truncated LEB128 in W=0 packet -> returns None, resets on marker.
        assert!(f.push(5, true, &[0x00, 0x80, 0x80]).is_none());
        assert!(!f.broken);

        // LEB128 length exceeding remaining bytes -> returns None.
        assert!(f.push(6, true, &[0x00, 50, 0x01, 0x02]).is_none());
    }

    #[test]
    fn neg_eagain_matches_platform_would_block() {
        let err = std::io::Error::from_raw_os_error(-NEG_EAGAIN);
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
    }

    #[test]
    fn picture_to_bgra_handles_i420_odd_i422_i444_i400_10bit_and_padded_strides() {
        use rav1d::include::dav1d::headers::Dav1dPixelLayout;

        struct TestPicSpec {
            w: i32,
            h: i32,
            bpc: i32,
            layout: Dav1dPixelLayout,
            y_ptr: *const u8,
            u_ptr: Option<*const u8>,
            v_ptr: Option<*const u8>,
            y_stride: isize,
            c_stride: isize,
        }

        fn build_pic(spec: TestPicSpec) -> Dav1dPicture {
            // SAFETY: every `Dav1dPicture` field is an integer or an `Option` of a non-null
            // pointer, so all-zero bytes are valid.
            let mut pic = unsafe { std::mem::MaybeUninit::<Dav1dPicture>::zeroed().assume_init() };
            pic.p.w = spec.w;
            pic.p.h = spec.h;
            pic.p.bpc = spec.bpc;
            pic.p.layout = spec.layout;
            pic.data[0] = NonNull::new(spec.y_ptr as *mut _);
            pic.data[1] = spec.u_ptr.and_then(|p| NonNull::new(p as *mut _));
            pic.data[2] = spec.v_ptr.and_then(|p| NonNull::new(p as *mut _));
            pic.stride[0] = spec.y_stride;
            pic.stride[1] = spec.c_stride;
            pic
        }

        // 1. 8-bit I420 fast path with padded strides (4x4, stride 8 / 4).
        let (w, h) = (4usize, 4usize);
        let y_stride = 8usize;
        let c_stride = 4usize;
        let mut y_buf = vec![0xAAu8; h * y_stride];
        let mut u_buf = vec![0xAAu8; (h / 2) * c_stride];
        let mut v_buf = vec![0xAAu8; (h / 2) * c_stride];
        for r in 0..h {
            for c in 0..w {
                y_buf[r * y_stride + c] = 235; // studio white Y
            }
        }
        for r in 0..(h / 2) {
            for c in 0..(w / 2) {
                u_buf[r * c_stride + c] = 128;
                v_buf[r * c_stride + c] = 128;
            }
        }
        let pic = build_pic(TestPicSpec {
            w: w as i32,
            h: h as i32,
            bpc: 8,
            layout: DAV1D_PIXEL_LAYOUT_I420,
            y_ptr: y_buf.as_ptr(),
            u_ptr: Some(u_buf.as_ptr()),
            v_ptr: Some(v_buf.as_ptr()),
            y_stride: y_stride as isize,
            c_stride: c_stride as isize,
        });
        // SAFETY: `pic` points into `y_buf`, `u_buf` and `v_buf`, sized for its dims and strides.
        let frame = unsafe { picture_to_bgra(&pic) }.expect("8-bit I420");
        let (fw, fh, bgra) = frame.into_bgra().unwrap();
        assert_eq!((fw, fh), (4, 4));
        for px in bgra.as_chunks::<4>().0 {
            assert_eq!(px, &[255, 255, 255, 255]);
        }

        // 2. Odd dimensions 5x3 I420 (exercises edge handling in 2x2 fast path without double pass).
        let (ow, oh) = (5usize, 3usize);
        let oy = vec![16u8; ow * oh]; // studio black Y=16
        let ou = vec![128u8; ow.div_ceil(2) * oh.div_ceil(2)];
        let ov = vec![128u8; ow.div_ceil(2) * oh.div_ceil(2)];
        let pic_odd = build_pic(TestPicSpec {
            w: ow as i32,
            h: oh as i32,
            bpc: 8,
            layout: DAV1D_PIXEL_LAYOUT_I420,
            y_ptr: oy.as_ptr(),
            u_ptr: Some(ou.as_ptr()),
            v_ptr: Some(ov.as_ptr()),
            y_stride: ow as isize,
            c_stride: ow.div_ceil(2) as isize,
        });
        // SAFETY: `pic_odd` points into `oy`, `ou` and `ov`, sized for 5x3 and its strides.
        let frame_odd = unsafe { picture_to_bgra(&pic_odd) }.expect("odd I420");
        let (fw, fh, bgra_odd) = frame_odd.into_bgra().unwrap();
        assert_eq!((fw, fh), (5, 3));
        for px in bgra_odd.as_chunks::<4>().0 {
            assert_eq!(px, &[0, 0, 0, 255]);
        }

        // 3. I422 (chroma half-width, full-height) with pure red chroma (Y=81, U=90, V=240).
        let y422 = [81u8; 4 * 2];
        let u422 = [90u8; 2 * 2];
        let v422 = [240u8; 2 * 2];
        let pic_422 = build_pic(TestPicSpec {
            w: 4,
            h: 2,
            bpc: 8,
            layout: DAV1D_PIXEL_LAYOUT_I422,
            y_ptr: y422.as_ptr(),
            u_ptr: Some(u422.as_ptr()),
            v_ptr: Some(v422.as_ptr()),
            y_stride: 4,
            c_stride: 2,
        });
        // SAFETY: `pic_422` points into the 4x2 luma and 2x2 chroma arrays above.
        let (_, _, bgra_422) = unsafe { picture_to_bgra(&pic_422) }
            .expect("I422")
            .into_bgra()
            .unwrap();
        assert!(bgra_422[2] > 245 && bgra_422[1] < 10 && bgra_422[0] < 10 && bgra_422[3] == 255);

        // 4. I444 (full-res chroma) with pure blue (Y=41, U=240, V=110).
        let y444 = [41u8; 2 * 2];
        let u444 = [240u8; 2 * 2];
        let v444 = [110u8; 2 * 2];
        let pic_444 = build_pic(TestPicSpec {
            w: 2,
            h: 2,
            bpc: 8,
            layout: DAV1D_PIXEL_LAYOUT_I444,
            y_ptr: y444.as_ptr(),
            u_ptr: Some(u444.as_ptr()),
            v_ptr: Some(v444.as_ptr()),
            y_stride: 2,
            c_stride: 2,
        });
        // SAFETY: `pic_444` points into the three 2x2 arrays above.
        let (_, _, bgra_444) = unsafe { picture_to_bgra(&pic_444) }
            .expect("I444")
            .into_bgra()
            .unwrap();
        assert!(bgra_444[0] > 245 && bgra_444[1] < 10 && bgra_444[2] < 10);

        // 5. I400 (grayscale, no chroma pointers).
        let y400 = [126u8; 3 * 2];
        let pic_400 = build_pic(TestPicSpec {
            w: 3,
            h: 2,
            bpc: 8,
            layout: DAV1D_PIXEL_LAYOUT_I400,
            y_ptr: y400.as_ptr(),
            u_ptr: None,
            v_ptr: None,
            y_stride: 3,
            c_stride: 0,
        });
        // SAFETY: `pic_400` points into the 3x2 `y400` and reads no chroma.
        let (_, _, bgra_400) = unsafe { picture_to_bgra(&pic_400) }
            .expect("I400")
            .into_bgra()
            .unwrap();
        assert_eq!(bgra_400[0], bgra_400[1]);
        assert_eq!(bgra_400[1], bgra_400[2]);
        assert!(bgra_400[0] > 110 && bgra_400[0] < 145);

        // 6. 10-bit I420 shift path with deliberately unaligned byte pointers (`+1` offset).
        let mut y10_raw = [0u8; 1 + 4 * 2 * 2];
        for i in 0..(4 * 2) {
            y10_raw[1 + i * 2..1 + i * 2 + 2].copy_from_slice(&(235u16 << 2).to_ne_bytes());
        }
        let mut u10_raw = [0u8; 1 + 2 * 2];
        let mut v10_raw = [0u8; 1 + 2 * 2];
        for i in 0..2 {
            u10_raw[1 + i * 2..1 + i * 2 + 2].copy_from_slice(&(128u16 << 2).to_ne_bytes());
            v10_raw[1 + i * 2..1 + i * 2 + 2].copy_from_slice(&(128u16 << 2).to_ne_bytes());
        }
        let pic_10 = build_pic(TestPicSpec {
            w: 4,
            h: 2,
            bpc: 10,
            layout: DAV1D_PIXEL_LAYOUT_I420,
            y_ptr: y10_raw.as_ptr().wrapping_add(1),
            u_ptr: Some(u10_raw.as_ptr().wrapping_add(1)),
            v_ptr: Some(v10_raw.as_ptr().wrapping_add(1)),
            y_stride: (4 * 2) as isize,
            c_stride: (2 * 2) as isize,
        });
        // SAFETY: `pic_10` points one byte into the `*_raw` arrays holding its two-byte samples.
        let (_, _, bgra_10) = unsafe { picture_to_bgra(&pic_10) }
            .expect("10-bit I420")
            .into_bgra()
            .unwrap();
        for px in bgra_10.as_chunks::<4>().0 {
            assert_eq!(px, &[255, 255, 255, 255]);
        }

        // 7. Invalid dimensions or unsupported bpc return None.
        let pic_zero = build_pic(TestPicSpec {
            w: 0,
            h: 4,
            bpc: 8,
            layout: DAV1D_PIXEL_LAYOUT_I400,
            y_ptr: y400.as_ptr(),
            u_ptr: None,
            v_ptr: None,
            y_stride: 0,
            c_stride: 0,
        });
        // SAFETY: a zero width is rejected before any plane is read.
        assert!(unsafe { picture_to_bgra(&pic_zero) }.is_none());
        let pic_12bit = build_pic(TestPicSpec {
            w: 2,
            h: 2,
            bpc: 12,
            layout: DAV1D_PIXEL_LAYOUT_I400,
            y_ptr: y400.as_ptr(),
            u_ptr: None,
            v_ptr: None,
            y_stride: 4,
            c_stride: 0,
        });
        // SAFETY: 12 bits per component is rejected before any plane is read.
        assert!(unsafe { picture_to_bgra(&pic_12bit) }.is_none());
    }

    #[test]
    fn av1_depacketizer_handles_over_255_zero_length_obu_elements_without_overflow() {
        let mut frames = Av1Frames::default();
        // Header 0x00 => Z=0, Y=0, W=0 (unlimited LEB128-prefixed OBU elements), followed by 260
        // zero-length OBU elements. Previously overflowed `idx: u8` at element 256.
        let payload = vec![0x00u8; 261];
        let _ = frames.push(1, true, &payload);
    }

    #[test]
    fn av1_frames_rejects_mid_obu_join_and_enforces_unit_size_cap() {
        // 1. Mid-OBU join (`Z=1` when `partial` is empty) must be rejected cleanly instead of
        //    emitting corrupt trailing bytes as a new OBU header.
        let mut f = Av1Frames::default();
        assert!(
            f.push(1, true, &make_rtp_packet(true, false, &[b"orphan-tail"]))
                .is_none()
        );
        // Subsequent clean frame starting at seq 2 decodes normally.
        let obu = make_obu(6, b"clean");
        let unit = f
            .push(2, true, &make_rtp_packet(false, false, &[&obu]))
            .expect("clean frame after rejected mid-OBU join must decode");
        assert_eq!(unit, vec![(6 << 3) | 0b10, 5, b'c', b'l', b'e', b'a', b'n']);

        // 2. Oversized fragmented OBU exceeding MAX_AV1_UNIT_BYTES resets cleanly without OOM.
        let mut f_cap = Av1Frames::default();
        let big = vec![0x30u8; 1024 * 1024];
        for seq in 0u16..10 {
            let pkt = make_rtp_packet(seq > 0, true, &[&big]);
            assert!(f_cap.push(seq, false, &pkt).is_none());
        }
        assert!(f_cap.partial.len() + f_cap.unit.len() <= 8 * 1024 * 1024);
    }

    #[test]
    fn av1_empty_padding_packets_do_not_corrupt_seq_tracker_on_reorder_or_gap() {
        // 1. Out-of-order / late empty padding packet arrives mid-frame: must NOT rewind
        //    `last_seq` or report a false gap, and the in-progress frame must complete cleanly.
        let mut f_ooo = Av1Frames::default();
        let mut obu = make_obu(6, b"hello_av1");
        let tail = obu.split_off(4);
        assert!(
            f_ooo
                .push(10, false, &make_rtp_packet(false, true, &[&obu]))
                .is_none()
        );
        // Late empty padding packet (seq 9 < 10) must be ignored without rewinding last_seq.
        assert!(f_ooo.push(9, false, &[]).is_none());
        assert_eq!(f_ooo.seq_gaps(), 0);
        assert!(!f_ooo.take_needs_keyframe());
        assert_eq!(f_ooo.seq_tracker.last_seq(), Some(10));

        let unit = f_ooo
            .push(11, true, &make_rtp_packet(true, false, &[&tail]))
            .expect("frame must complete cleanly after late empty padding packet");
        assert_eq!(f_ooo.seq_gaps(), 0);
        assert!(!f_ooo.take_needs_keyframe());
        assert_eq!(
            unit,
            vec![
                (6 << 3) | 0b10,
                9,
                b'h',
                b'e',
                b'l',
                b'l',
                b'o',
                b'_',
                b'a',
                b'v',
                b'1',
            ]
        );

        // 2. Gap-spanning empty padding packet (seq 10 -> [seq 11 lost] -> seq 12 empty) must
        //    record `seq_gaps == 1`, drop the in-progress frame, and request a PLI keyframe.
        let mut f_gap = Av1Frames::default();
        let mut obu2 = make_obu(6, b"broken_frame");
        let tail2 = obu2.split_off(4);
        assert!(
            f_gap
                .push(10, false, &make_rtp_packet(false, true, &[&obu2]))
                .is_none()
        );
        assert!(f_gap.push(12, false, &[]).is_none());
        assert_eq!(f_gap.seq_gaps(), 1);
        assert!(f_gap.take_needs_keyframe());
        // Orphaned continuation packet ending the broken frame is dropped cleanly.
        assert!(
            f_gap
                .push(13, true, &make_rtp_packet(true, false, &[&tail2]))
                .is_none()
        );
        // Next clean frame recovers immediately.
        let clean = make_obu(6, b"ok");
        assert!(
            f_gap
                .push(14, true, &make_rtp_packet(false, false, &[&clean]))
                .is_some()
        );
    }

    #[test]
    fn av1_empty_padding_packet_broken_and_keyframe_edge_cases() {
        // (a) Late `marker=true` empty packet must NOT clear `self.broken`.
        let mut f_late_marker = Av1Frames::default();
        let mut obu = make_obu(6, b"broken_late");
        let tail = obu.split_off(4);
        assert!(
            f_late_marker
                .push(10, false, &make_rtp_packet(false, true, &[&obu]))
                .is_none()
        );
        assert!(f_late_marker.push(12, false, &[]).is_none());
        assert!(f_late_marker.broken);
        assert!(f_late_marker.take_needs_keyframe());
        // Reordered/late empty packet with `marker=true` (seq 11 < 12) must not clear `broken`.
        assert!(f_late_marker.push(11, true, &[]).is_none());
        assert!(
            f_late_marker.broken,
            "late marker=true empty packet must not clear broken state"
        );
        // Subsequent packet in the same broken frame (seq 13, marker=true) is still dropped, then resets.
        assert!(
            f_late_marker
                .push(13, true, &make_rtp_packet(true, false, &[&tail]))
                .is_none()
        );
        assert!(!f_late_marker.broken);

        // (b) A second gap-spanning empty packet with `marker=false` keeps `self.broken == true`.
        let mut f_double_gap = Av1Frames::default();
        let mut obu2 = make_obu(6, b"double_gap");
        let _tail2 = obu2.split_off(4);
        assert!(
            f_double_gap
                .push(20, false, &make_rtp_packet(false, true, &[&obu2]))
                .is_none()
        );
        assert!(f_double_gap.push(22, false, &[]).is_none());
        assert!(f_double_gap.broken);
        assert!(f_double_gap.take_needs_keyframe());
        // Second gap-spanning empty packet while `broken` is true (with empty unit/partial) must
        // preserve `broken == true` when `marker == false`.
        assert!(f_double_gap.push(24, false, &[]).is_none());
        assert!(
            f_double_gap.broken,
            "second gap-spanning empty packet with marker=false must keep broken=true"
        );
        assert!(f_double_gap.take_needs_keyframe());

        // (c) A gap-spanning empty packet with no frame in progress does NOT trigger PLI.
        let mut f_clean_gap = Av1Frames::default();
        let complete = make_obu(6, b"done");
        assert!(
            f_clean_gap
                .push(30, true, &make_rtp_packet(false, false, &[&complete]))
                .is_some()
        );
        assert!(!f_clean_gap.broken);
        assert!(f_clean_gap.push(32, false, &[]).is_none());
        assert_eq!(f_clean_gap.seq_gaps(), 1);
        assert!(!f_clean_gap.broken);
        assert!(
            !f_clean_gap.take_needs_keyframe(),
            "clean inter-frame empty gap must not request a PLI keyframe"
        );
        let next = make_obu(6, b"next");
        assert!(
            f_clean_gap
                .push(33, true, &make_rtp_packet(false, false, &[&next]))
                .is_some()
        );
    }

    #[test]
    fn av1_oversized_non_marker_packet_clears_buffers_and_requests_keyframe() {
        let mut f = Av1Frames::default();
        let chunk = vec![0x30u8; 2 * 1024 * 1024];
        // Push 4 * 2 MiB = 8 MiB (at cap, marker = false, Y = 1).
        for seq in 0u16..4 {
            let pkt = make_rtp_packet(seq > 0, true, &[&chunk]);
            assert!(f.push(seq, false, &pkt).is_none());
        }
        assert_eq!(f.partial.len(), 8 * 1024 * 1024);
        assert!(!f.broken);
        assert!(!f.take_needs_keyframe());

        // Next continuation packet pushes total past MAX_AV1_UNIT_BYTES with marker = false.
        let overflow_pkt = make_rtp_packet(true, true, &[&[0x42u8; 64]]);
        assert!(f.push(4, false, &overflow_pkt).is_none());
        assert!(
            f.unit.is_empty(),
            "oversized non-marker packet must clear accumulated unit bytes"
        );
        assert!(
            f.partial.is_empty(),
            "oversized non-marker packet must clear partial OBU buffer"
        );
        assert!(f.broken, "marker=false parse error must mark frame broken");
        assert!(
            f.take_needs_keyframe(),
            "oversized packet drop must request a PLI keyframe"
        );

        // Trailing marker packet closes the broken frame cleanly so subsequent frames decode.
        assert!(
            f.push(5, true, &make_rtp_packet(true, false, &[b"tail"]))
                .is_none()
        );
        assert!(!f.broken);
        let clean = make_obu(6, b"ok");
        let unit = f
            .push(6, true, &make_rtp_packet(false, false, &[&clean]))
            .expect("clean frame after oversized drop must decode");
        assert_eq!(unit, vec![(6 << 3) | 0b10, 2, b'o', b'k']);
    }

    #[test]
    fn av1_truncated_w_count_and_empty_rest_packets_return_none_and_request_keyframe() {
        // 1. W=2 header with only 1 LEB128-prefixed OBU element (second element missing).
        let mut f_w2 = Av1Frames::default();
        let o1 = make_obu(6, b"only1");
        let mut trunc_w2 = vec![0b0010_0000]; // Z=0, Y=0, W=2, N=0
        write_leb128(&mut trunc_w2, o1.len());
        trunc_w2.extend_from_slice(&o1);
        assert!(f_w2.push(1, true, &trunc_w2).is_none());
        assert!(f_w2.unit.is_empty());
        assert!(f_w2.partial.is_empty());
        assert!(!f_w2.broken);
        assert!(
            f_w2.take_needs_keyframe(),
            "truncated W=2 packet with 1 OBU must request a PLI keyframe"
        );

        // Also verify marker=false on truncated W=2 clears buffers and marks broken.
        assert!(f_w2.push(2, false, &trunc_w2).is_none());
        assert!(f_w2.unit.is_empty());
        assert!(f_w2.partial.is_empty());
        assert!(f_w2.broken);
        assert!(f_w2.take_needs_keyframe());

        // 2. W=1 header with empty `rest` (1-byte payload containing only the aggregation header).
        let mut f_w1 = Av1Frames::default();
        let empty_w1 = [0b0001_0000]; // Z=0, Y=0, W=1, N=0, no OBU bytes
        assert!(f_w1.push(10, true, &empty_w1).is_none());
        assert!(f_w1.unit.is_empty());
        assert!(f_w1.partial.is_empty());
        assert!(!f_w1.broken);
        assert!(
            f_w1.take_needs_keyframe(),
            "W=1 packet with empty rest must request a PLI keyframe"
        );

        assert!(f_w1.push(11, false, &empty_w1).is_none());
        assert!(f_w1.broken);
        assert!(f_w1.take_needs_keyframe());
    }

    #[test]
    fn av1_empty_contiguous_packet_only_resets_when_both_marker_and_broken() {
        // Test A: non-broken + contiguous empty packet with `marker = true` must NOT wipe
        // an in-progress frame; packet 2 still completes the temporal unit.
        let mut f_ok = Av1Frames::default();
        let mut obu = make_obu(6, b"two_part");
        let tail = obu.split_off(4);
        assert!(
            f_ok.push(10, false, &make_rtp_packet(false, true, &[&obu]))
                .is_none()
        );
        assert!(!f_ok.broken);
        assert!(f_ok.push(11, true, &[]).is_none());
        assert!(!f_ok.partial.is_empty());
        let unit = f_ok
            .push(12, true, &make_rtp_packet(true, false, &[&tail]))
            .expect("empty marker=true packet while not broken must not wipe in-progress frame");
        let mut expected = Vec::new();
        append_sized_obu(&mut expected, &make_obu(6, b"two_part"));
        assert_eq!(unit, expected);

        // Test B: broken + contiguous empty packet with `marker = false` must keep `broken = true`
        // so subsequent non-keyframe packets remain dropped until a `marker = true` packet arrives.
        let mut f_broken = Av1Frames::default();
        let mut mid = make_obu(6, b"broken_frame");
        let _mid_tail = mid.split_off(4);
        assert!(
            f_broken
                .push(20, false, &make_rtp_packet(false, true, &[&mid]))
                .is_none()
        );
        // Sequence gap mid-frame puts depacketizer into `broken = true`.
        assert!(f_broken.push(22, false, &[]).is_none());
        assert!(f_broken.broken);
        assert!(f_broken.take_needs_keyframe());

        // Contiguous empty packet with `marker = false` must NOT clear `broken`.
        assert!(f_broken.push(23, false, &[]).is_none());
        assert!(
            f_broken.broken,
            "empty packet with marker=false must keep broken=true"
        );

        // Normal non-keyframe packet (Z=0, N=0, marker=false) is still dropped while broken.
        let non_kf = make_obu(6, b"dropped");
        assert!(
            f_broken
                .push(24, false, &make_rtp_packet(false, false, &[&non_kf]))
                .is_none()
        );
        assert!(f_broken.broken);
        assert!(f_broken.unit.is_empty());

        // A `marker = true` packet closes the broken unit (dropped) and clears `broken`.
        assert!(
            f_broken
                .push(25, true, &make_rtp_packet(false, false, &[&non_kf]))
                .is_none()
        );
        assert!(!f_broken.broken);

        // Next clean frame decodes normally.
        let ok = make_obu(6, b"ok");
        let recovered = f_broken
            .push(26, true, &make_rtp_packet(false, false, &[&ok]))
            .expect("clean frame after marker closes broken unit must decode");
        assert_eq!(recovered, vec![(6 << 3) | 0b10, 2, b'o', b'k']);

        // Test C: broken + contiguous empty packet with `marker = true` DOES reset `broken = false`.
        let mut f_reset = Av1Frames::default();
        assert!(
            f_reset
                .push(30, false, &make_rtp_packet(false, true, &[&mid]))
                .is_none()
        );
        assert!(f_reset.push(32, false, &[]).is_none());
        assert!(f_reset.broken);
        assert!(f_reset.take_needs_keyframe());
        assert!(f_reset.push(33, true, &[]).is_none());
        assert!(
            !f_reset.broken,
            "contiguous empty packet with marker=true while broken must reset broken=false"
        );
        let after_reset = f_reset
            .push(34, true, &make_rtp_packet(false, false, &[&ok]))
            .expect("frame after empty marker=true reset must decode");
        assert_eq!(after_reset, vec![(6 << 3) | 0b10, 2, b'o', b'k']);
    }

    #[test]
    fn av1_seq_gap_marks_broken_for_each_in_progress_condition_individually() {
        let obu_a = make_obu(6, b"alpha");
        let obu_b = make_obu(6, b"beta");

        // (a) `unit` non-empty, `partial` empty (`Y=0, marker=false`), then seq gap + `Z=0, N=0, marker=true`.
        let mut f_unit = Av1Frames::default();
        assert!(
            f_unit
                .push(10, false, &make_rtp_packet(false, false, &[&obu_a]))
                .is_none()
        );
        assert!(!f_unit.unit.is_empty());
        assert!(f_unit.partial.is_empty());
        assert!(
            f_unit
                .push(12, true, &make_rtp_packet(false, false, &[&obu_b]))
                .is_none()
        );
        assert!(
            f_unit.take_needs_keyframe(),
            "seq gap with non-empty unit must drop frame and request keyframe"
        );
        assert_eq!(f_unit.seq_gaps(), 1);
        assert!(!f_unit.broken);

        // (b) `unit` empty, `partial` non-empty (`Y=1, marker=false`), then seq gap + `Z=0, N=0, marker=true`.
        let mut f_partial = Av1Frames::default();
        assert!(
            f_partial
                .push(20, false, &make_rtp_packet(false, true, &[&obu_a]))
                .is_none()
        );
        assert!(f_partial.unit.is_empty());
        assert!(!f_partial.partial.is_empty());
        assert!(
            f_partial
                .push(22, true, &make_rtp_packet(false, false, &[&obu_b]))
                .is_none()
        );
        assert!(
            f_partial.take_needs_keyframe(),
            "seq gap with non-empty partial must drop frame and request keyframe"
        );
        assert_eq!(f_partial.seq_gaps(), 1);
        assert!(!f_partial.broken);

        // (c) `unit` empty, `partial` empty (clean idle state), then seq gap + `Z=1, N=0, marker=true`.
        let mut f_z_cont = Av1Frames::default();
        assert!(
            f_z_cont
                .push(30, true, &make_rtp_packet(false, false, &[&obu_a]))
                .is_some()
        );
        assert!(f_z_cont.unit.is_empty());
        assert!(f_z_cont.partial.is_empty());
        assert!(!f_z_cont.take_needs_keyframe());
        assert!(
            f_z_cont
                .push(32, true, &make_rtp_packet(true, false, &[&obu_b]))
                .is_none()
        );
        assert!(
            f_z_cont.take_needs_keyframe(),
            "seq gap arriving on Z=1 continuation must drop frame and request keyframe"
        );
        assert_eq!(f_z_cont.seq_gaps(), 1);
        assert!(!f_z_cont.broken);
    }

    #[test]
    fn av1_z_continuation_packet_with_following_obu_emits_two_separate_sized_obus() {
        let mut f = Av1Frames::default();
        let obu_a_full = make_obu(1, b"seqhdr");
        let mut obu_a_head = obu_a_full.clone();
        let obu_a_tail = obu_a_head.split_off(3);
        let obu_b = make_obu(6, b"frame");

        // Packet 1 leaves `partial` holding the first fragment of OBU A (`Y=1, Z=0`).
        assert!(
            f.push(10, false, &make_rtp_packet(false, true, &[&obu_a_head]))
                .is_none()
        );
        // Packet 2 finishes OBU A as element 1 (`Z=1`) and carries a separate OBU B as element 2.
        let unit = f
            .push(
                11,
                true,
                &make_rtp_packet(true, false, &[&obu_a_tail, &obu_b]),
            )
            .expect("Z=1 continuation followed by a second OBU must emit a temporal unit");

        let mut expected = Vec::new();
        append_sized_obu(&mut expected, &obu_a_full);
        append_sized_obu(&mut expected, &obu_b);
        assert_eq!(unit, expected);
    }

    #[test]
    fn av1_w0_header_only_zero_element_packet_is_rejected_and_requests_keyframe() {
        // 1. Fresh state: 1-byte header-only packet (`W=0`, zero OBU elements, `marker=true`)
        //    must be rejected (`None`) and set `needs_keyframe = true`.
        let mut f = Av1Frames::default();
        assert!(f.push(1, true, &[0x00]).is_none());
        assert!(
            f.take_needs_keyframe(),
            "W=0 header-only packet with zero OBU elements must request a PLI keyframe"
        );
        assert!(!f.broken);

        // 2. Same 1-byte `W=0` packet with `marker = false` must mark `broken = true` and request PLI.
        assert!(f.push(2, false, &[0x00]).is_none());
        assert!(f.broken);
        assert!(f.take_needs_keyframe());

        // 3. Mid-frame (non-empty `unit`) + 1-byte `W=0` header-only packet (`marker = true`)
        //    must reject and clear the partial frame instead of emitting it.
        let mut f_mid = Av1Frames::default();
        let obu = make_obu(6, b"part1");
        assert!(
            f_mid
                .push(10, false, &make_rtp_packet(false, false, &[&obu]))
                .is_none()
        );
        assert!(!f_mid.unit.is_empty());
        assert!(f_mid.push(11, true, &[0x00]).is_none());
        assert!(f_mid.unit.is_empty());
        assert!(
            f_mid.take_needs_keyframe(),
            "mid-frame W=0 header-only packet must reject unit and request keyframe"
        );
    }
}
