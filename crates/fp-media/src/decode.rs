//! Thin RAII wrappers over FFmpeg packets, frames and decoders.

use crate::{Error, Result, check};
use fp_ffmpeg_sys as ff;
use std::ffi::{CStr, CString};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Hardware decoder sessions this process holds (native V4L2 decoders and
/// FFmpeg hardware decoders). The driver admits only a few at a time, Steam
/// holding some, so one a closed video never gave back leaves later videos
/// in software ("Hardware decoder busy").
pub(crate) static HW_SESSIONS: AtomicUsize = AtomicUsize::new(0);

/// See [`HW_SESSIONS`].
pub fn hardware_sessions() -> usize {
    HW_SESSIONS.load(Ordering::Relaxed)
}

/// An owned `AVPacket`.
pub struct Packet(pub(crate) *mut ff::AVPacket);
// SAFETY: packets are reference counted buffers; ownership moves between threads.
unsafe impl Send for Packet {}

impl Packet {
    pub fn new() -> Packet {
        // SAFETY: allocation; checked by users through as_ptr non-null.
        Packet(unsafe { ff::av_packet_alloc() })
    }
    pub fn as_ptr(&self) -> *mut ff::AVPacket {
        self.0
    }
    pub fn stream_index(&self) -> usize {
        // SAFETY: valid packet.
        unsafe { (*self.0).stream_index.max(0) as usize }
    }
    /// Moves the contents into a fresh packet, leaving this one empty.
    pub fn take(&mut self) -> Packet {
        let p = Packet::new();
        // SAFETY: both packets are valid.
        unsafe { ff::av_packet_move_ref(p.0, self.0) };
        p
    }
    pub fn size(&self) -> usize {
        // SAFETY: valid packet.
        unsafe { (*self.0).size.max(0) as usize }
    }
}

impl Default for Packet {
    fn default() -> Self {
        Packet::new()
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        // SAFETY: we own the packet.
        unsafe { ff::av_packet_free(&mut self.0) };
    }
}

/// An owned `AVFrame`.
pub struct Frame(pub(crate) *mut ff::AVFrame);
// SAFETY: as for Packet.
unsafe impl Send for Frame {}

impl Frame {
    pub fn new() -> Frame {
        // SAFETY: allocation.
        Frame(unsafe { ff::av_frame_alloc() })
    }
    pub fn as_ptr(&self) -> *mut ff::AVFrame {
        self.0
    }
    /// Gives the underlying reference away and allocates a fresh empty frame.
    pub fn take_raw(&mut self) -> *mut ff::AVFrame {
        std::mem::replace(&mut self.0, unsafe { ff::av_frame_alloc() })
    }
}

impl Default for Frame {
    fn default() -> Self {
        Frame::new()
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        // SAFETY: we own the frame.
        unsafe { ff::av_frame_free(&mut self.0) };
    }
}

/// Hardware decoding preference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HwDecode {
    /// V4L2 hardware decoder when one exists for the codec, else software.
    #[default]
    Auto,
    Off,
}

/// Hardware (V4L2 stateful) decoder name for a codec, if FFmpeg has one.
fn v4l2_name(codec: ff::AVCodecID) -> Option<&'static CStr> {
    match codec {
        ff::AV_CODEC_ID_HEVC => Some(c"hevc_v4l2m2m"),
        ff::AV_CODEC_ID_H264 => Some(c"h264_v4l2m2m"),
        ff::AV_CODEC_ID_VP9 => Some(c"vp9_v4l2m2m"),
        ff::AV_CODEC_ID_VP8 => Some(c"vp8_v4l2m2m"),
        ff::AV_CODEC_ID_MPEG4 => Some(c"mpeg4_v4l2m2m"),
        _ => None,
    }
}

/// One way of decoding a stream, in the order [`candidates`] tries them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Candidate {
    /// Our own V4L2 decoder ([`crate::v4l2`]).
    NativeV4l2,
    /// An FFmpeg decoder by name, and whether it is hardware.
    Named(&'static CStr, bool),
    /// FFmpeg's default decoder for the codec (software).
    Default,
}

/// Decoders to try for a stream: the native V4L2 path, FFmpeg's V4L2
/// wrapper (it has none for AV1), dav1d for AV1, then FFmpeg's default
/// software decoder.
///
/// FFmpeg's wrapper is for 8-bit 4:2:0 only (`eight_bit`). It never gave a
/// right 10-bit picture on the Frame: the old iris driver handed it the low 8
/// bits of each sample, and the one in SteamOS 0.5.11 (kernel 7.2) refuses
/// it capture buffers for 8K 10-bit HEVC, then returns a frame whose rows are
/// too short, and copying that aborted the whole app.
fn candidates(
    video: bool,
    codec: ff::AVCodecID,
    hw: HwDecode,
    native: bool,
    eight_bit: bool,
) -> Vec<Candidate> {
    let mut c = Vec::new();
    if video && hw == HwDecode::Auto {
        if native && crate::v4l2::Codec::from_ffmpeg(codec).is_some() {
            c.push(Candidate::NativeV4l2);
        }
        if eight_bit && let Some(n) = v4l2_name(codec) {
            c.push(Candidate::Named(n, true));
        }
    }
    if codec == ff::AV_CODEC_ID_AV1 {
        c.push(Candidate::Named(c"libdav1d", false));
    }
    c.push(Candidate::Default);
    c
}

/// Runs `f` with the calling thread allowed on every CPU, so the threads it
/// starts inherit that: a software decoder sizes its pool from the CPUs it
/// may use and starts its workers when opened. Steam launches games on the
/// Frame's five big cores only (`STEAM_LAUNCH_WRAPPER_AFFINITY_LIST=0xf8`),
/// where 8K60 AV1 decodes at 61 fps with nothing else running and falls
/// behind once the compositor and renderer share them; the other three add
/// ~7%. SteamVR's tracking there runs at nice -10, so it still comes first.
fn on_all_cpus<T>(f: impl FnOnce() -> T) -> T {
    #[cfg(target_os = "linux")]
    // SAFETY: plain affinity calls on the calling thread with owned sets.
    unsafe {
        let size = std::mem::size_of::<libc::cpu_set_t>();
        let mut old: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, size, &mut old) == 0 {
            let mut all: libc::cpu_set_t = std::mem::zeroed();
            let cpus = libc::sysconf(libc::_SC_NPROCESSORS_CONF).clamp(1, 1024) as usize;
            for cpu in 0..cpus {
                libc::CPU_SET(cpu, &mut all);
            }
            if libc::sched_setaffinity(0, size, &all) == 0 {
                let r = f();
                libc::sched_setaffinity(0, size, &old);
                return r;
            }
        }
    }
    f()
}

/// Whether a stream's pixel format is 8-bit 4:2:0 (or not known yet), what
/// the Frame's hardware decoders hand back as NV12.
fn eight_bit_420(format: i32) -> bool {
    [
        ff::AV_PIX_FMT_NONE,
        ff::AV_PIX_FMT_YUV420P,
        ff::AV_PIX_FMT_YUVJ420P,
    ]
    .contains(&format)
}

/// Whether every plane of `frame` has data and rows at least as long as its
/// format and width need: what `av_frame_copy` asserts (aborting the process)
/// rather than checks.
///
/// # Safety
/// `frame` must point to a valid `AVFrame`.
unsafe fn planes_complete(frame: *const ff::AVFrame) -> bool {
    // SAFETY: the caller passes a valid frame.
    unsafe {
        let mut need = [0i32; 4];
        if ff::av_image_fill_linesizes(need.as_mut_ptr(), (*frame).format, (*frame).width) < 0 {
            return false;
        }
        need.iter().enumerate().all(|(i, &n)| {
            n == 0
                || (!(*frame).data[i].is_null() && (*frame).linesize[i].unsigned_abs() >= n as u32)
        })
    }
}

/// Replaces a frame that references a hardware decoder's buffer with a copy
/// in ordinary memory, giving the buffer straight back to the decoder.
/// FFmpeg's V4L2 decoders hand out their CAPTURE buffers themselves, and the
/// player holds more frames (queue, picture on screen) than the 8 buffers
/// they get: with the picture standing still (paused, or the video closing)
/// the decoder then waits forever for a free one ("All capture buffers
/// returned to userspace"), the video never finishes closing and its
/// hardware session stays taken, so later videos decode in software.
fn copy_out(frame: &mut Frame) -> Result<()> {
    // SAFETY: frame holds a decoded picture; the copy is allocated with its
    // format and size before av_frame_copy fills it.
    unsafe {
        let src = frame.0;
        if (*src).format == ff::AV_PIX_FMT_DRM_PRIME {
            return Ok(()); // descriptors, not pixels (never requested)
        }
        if !planes_complete(src) {
            return Err(Error::Unsupported(format!(
                "hardware decoder returned an incomplete frame (format {}, {}x{})",
                (*src).format,
                (*src).width,
                (*src).height
            )));
        }
        let mut dst = ff::av_frame_alloc();
        if dst.is_null() {
            return Err(Error::Unsupported("out of memory for a frame".into()));
        }
        (*dst).format = (*src).format;
        (*dst).width = (*src).width;
        (*dst).height = (*src).height;
        let copied = check(ff::av_frame_get_buffer(dst, 0), "frame copy buffer")
            .and_then(|_| check(ff::av_frame_copy(dst, src), "frame copy"))
            .and_then(|_| check(ff::av_frame_copy_props(dst, src), "frame copy props"));
        if let Err(e) = copied {
            ff::av_frame_free(&mut dst);
            return Err(e);
        }
        ff::av_frame_unref(src);
        ff::av_frame_move_ref(src, dst);
        ff::av_frame_free(&mut dst);
    }
    Ok(())
}

/// Packets kept while the native decoder starts up, replayed into the
/// fallback decoder if it fails before its first frame.
#[cfg(target_os = "linux")]
const STARTUP_PACKETS: usize = 240;

#[cfg(target_os = "linux")]
struct Native {
    dec: crate::v4l2::V4l2Decoder,
    /// Owned copy of the stream parameters, for opening a fallback.
    par: *mut ff::AVCodecParameters,
    hw: HwDecode,
    /// Packets sent before the first frame (None once frames flow or the
    /// startup window is exceeded).
    startup: Option<Vec<Packet>>,
}

#[cfg(target_os = "linux")]
impl Drop for Native {
    fn drop(&mut self) {
        // SAFETY: we own the parameters copy.
        unsafe { ff::avcodec_parameters_free(&mut self.par) };
    }
}

pub struct Decoder {
    /// FFmpeg decoder; null while the native decoder is active.
    ctx: *mut ff::AVCodecContext,
    #[cfg(target_os = "linux")]
    native: Option<Box<Native>>,
    /// Packets to feed the FFmpeg decoder before new ones (after a fallback).
    replay: std::collections::VecDeque<Packet>,
    pub name: String,
    pub hardware: bool,
    /// Why a hardware decoder that was tried is not the one decoding: its
    /// open failed, or it failed once running.
    pub hardware_error: Option<String>,
    pub time_base: ff::AVRational,
}

// SAFETY: one thread drives a decoder at a time.
unsafe impl Send for Decoder {}

impl Drop for Decoder {
    fn drop(&mut self) {
        if self.hardware && !self.ctx.is_null() {
            HW_SESSIONS.fetch_sub(1, Ordering::Relaxed);
        }
        // SAFETY: we own the context (null-safe).
        unsafe { ff::avcodec_free_context(&mut self.ctx) };
    }
}

impl Decoder {
    /// Opens a decoder for `stream`. Video tries the hardware decoders first
    /// when `hw` allows; AV1 uses dav1d in software.
    pub(crate) fn open(stream: *mut ff::AVStream, hw: HwDecode) -> Result<Decoder> {
        // SAFETY: stream belongs to an open input.
        let (par, time_base) = unsafe { ((*stream).codecpar, (*stream).time_base) };
        Self::open_with(par, time_base, hw, crate::v4l2::enabled())
    }

    fn open_with(
        par: *const ff::AVCodecParameters,
        time_base: ff::AVRational,
        hw: HwDecode,
        native: bool,
    ) -> Result<Decoder> {
        // SAFETY: par is valid for the call.
        let (codec_id, kind, format) =
            unsafe { ((*par).codec_id, (*par).codec_type, (*par).format) };
        let mut last_err = Error::Unsupported(format!("no decoder for codec id {codec_id}"));
        let mut hardware_error = None;
        let video = kind == ff::AVMEDIA_TYPE_VIDEO;
        for cand in candidates(video, codec_id, hw, native, eight_bit_420(format)) {
            let hardware = matches!(cand, Candidate::NativeV4l2 | Candidate::Named(_, true));
            let r = match cand {
                Candidate::NativeV4l2 => Self::open_native(par, time_base, hw),
                Candidate::Named(name, hardware) => {
                    // SAFETY: lookup returns a static descriptor or null.
                    let c = unsafe { ff::avcodec_find_decoder_by_name(name.as_ptr()) };
                    if c.is_null() {
                        continue;
                    }
                    Self::try_open(c, par, time_base, hardware)
                }
                Candidate::Default => {
                    // SAFETY: as above.
                    let c = unsafe { ff::avcodec_find_decoder(codec_id) };
                    if c.is_null() {
                        continue;
                    }
                    Self::try_open(c, par, time_base, false)
                }
            };
            match r {
                Ok(mut d) => {
                    if !d.hardware {
                        d.hardware_error = hardware_error;
                    }
                    return Ok(d);
                }
                Err(e) => {
                    log::info!("decoder unavailable: {e}");
                    // The first hardware failure says most (the wrapper
                    // tried next fails the same way, less clearly).
                    if hardware && hardware_error.is_none() {
                        hardware_error = Some(e.to_string());
                    }
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    #[cfg(target_os = "linux")]
    fn open_native(
        par: *const ff::AVCodecParameters,
        time_base: ff::AVRational,
        hw: HwDecode,
    ) -> Result<Decoder> {
        let dec = crate::v4l2::V4l2Decoder::open(par, time_base)?;
        // SAFETY: copies the parameters into a fresh allocation we own.
        let own = unsafe {
            let mut p = ff::avcodec_parameters_alloc();
            if p.is_null() || ff::avcodec_parameters_copy(p, par) < 0 {
                ff::avcodec_parameters_free(&mut p);
                return Err(Error::Unsupported("codec parameters copy".into()));
            }
            p
        };
        let name = format!("v4l2 ({})", dec.device);
        Ok(Decoder {
            ctx: std::ptr::null_mut(),
            native: Some(Box::new(Native {
                dec,
                par: own,
                hw,
                startup: Some(Vec::new()),
            })),
            replay: Default::default(),
            name,
            hardware: true,
            hardware_error: None,
            time_base,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn open_native(
        _par: *const ff::AVCodecParameters,
        _time_base: ff::AVRational,
        _hw: HwDecode,
    ) -> Result<Decoder> {
        Err(Error::Unsupported("V4L2 needs Linux".into()))
    }

    fn try_open(
        codec: *const ff::AVCodec,
        par: *const ff::AVCodecParameters,
        time_base: ff::AVRational,
        hardware: bool,
    ) -> Result<Decoder> {
        // SAFETY: standard decoder setup; ctx freed by Decoder::drop or here.
        unsafe {
            let name = CStr::from_ptr((*codec).name).to_string_lossy().into_owned();
            let ctx = ff::avcodec_alloc_context3(codec);
            if ctx.is_null() {
                return Err(Error::Unsupported("avcodec_alloc_context3".into()));
            }
            let mut dec = Decoder {
                ctx,
                #[cfg(target_os = "linux")]
                native: None,
                replay: Default::default(),
                name,
                hardware,
                hardware_error: None,
                time_base,
            };
            if hardware {
                HW_SESSIONS.fetch_add(1, Ordering::Relaxed); // until Drop
            }
            check(
                ff::avcodec_parameters_to_context(ctx, par),
                "decoder parameters",
            )?;
            (*ctx).pkt_timebase = time_base;
            if !hardware {
                (*ctx).thread_count = 0; // auto
                (*ctx).thread_type = (ff::FF_THREAD_FRAME | ff::FF_THREAD_SLICE) as i32;
            }
            let mut opts: *mut ff::AVDictionary = std::ptr::null_mut();
            if hardware {
                // An 8K capture buffer is 48 MiB and the player's frame queue
                // holds its own copies, so a few beyond the driver's minimum
                // are enough (24 used to exhaust the decoder's memory).
                let k = CString::new("num_capture_buffers").unwrap_or_default();
                let v = CString::new("8").unwrap_or_default();
                ff::av_dict_set(&mut opts, k.as_ptr(), v.as_ptr(), 0);
            }
            let video = (*par).codec_type == ff::AVMEDIA_TYPE_VIDEO;
            let r = if video && !hardware {
                on_all_cpus(|| ff::avcodec_open2(ctx, codec, &mut opts))
            } else {
                ff::avcodec_open2(ctx, codec, &mut opts)
            };
            ff::av_dict_free(&mut opts);
            check(
                r,
                if hardware {
                    "open hardware decoder"
                } else {
                    "open decoder"
                },
            )?;
            dec.time_base = time_base;
            Ok(dec)
        }
    }

    pub fn as_ptr(&self) -> *mut ff::AVCodecContext {
        self.ctx
    }

    /// Replaces a failed native decoder with the next candidates (FFmpeg's
    /// V4L2 wrapper, then software), replaying startup packets into it.
    /// A stream the driver refused to start gets the native decoder once
    /// more first, with the picture buffer it declares lowered (see
    /// [`crate::hevc_sps`]).
    #[cfg(target_os = "linux")]
    fn fall_back(&mut self, why: &Error) -> Result<()> {
        let Some(mut native) = self.native.take() else {
            return Ok(());
        };
        let from_start = native.startup.is_some();
        // What the failed decoder took, then what was still to be replayed.
        let mut startup: std::collections::VecDeque<Packet> =
            native.startup.take().unwrap_or_default().into();
        startup.append(&mut self.replay);
        let hw = native.hw;
        let refused = native.dec.start_refused();
        let retry = native.dec.can_retry_capped();
        let interrupt = native.dec.interrupt_flag();
        // Close the failed device session before opening the next decoder:
        // FFmpeg's V4L2 wrapper needs a session of its own, and the driver
        // refuses one more while Steam holds others, so it went to software.
        // SAFETY: copies the parameters into a fresh allocation, handed to
        // the retried decoder or freed below.
        let mut par = unsafe { ff::avcodec_parameters_alloc() };
        if par.is_null() || unsafe { ff::avcodec_parameters_copy(par, native.par) } < 0 {
            // SAFETY: null-safe free of our own allocation.
            unsafe { ff::avcodec_parameters_free(&mut par) };
            return Err(Error::Unsupported("codec parameters copy".into()));
        }
        drop(native);
        if retry {
            match crate::v4l2::V4l2Decoder::open_capped(par, self.time_base) {
                Ok(mut dec) => {
                    log::warn!(
                        "{}: {why}; trying again with a smaller declared picture buffer",
                        self.name
                    );
                    if let Some(flag) = interrupt {
                        dec.set_interrupt(flag);
                    }
                    self.native = Some(Box::new(Native {
                        dec,
                        par,
                        hw,
                        startup: from_start.then(Vec::new),
                    }));
                    self.replay = startup;
                    return Ok(());
                }
                Err(e) => log::info!("decoder unavailable: {e}"),
            }
        }
        log::warn!(
            "{}: {why}; falling back to FFmpeg decoding{}",
            self.name,
            if from_start {
                ""
            } else {
                " (resumes at the next keyframe)"
            }
        );
        // A stream the driver refused to start is refused through FFmpeg's
        // V4L2 wrapper too, which then only reports errors and never a
        // picture: software for those.
        let hw = if refused { HwDecode::Off } else { hw };
        let next = Self::open_with(par, self.time_base, hw, false);
        // SAFETY: our copy; open_with copied what it needs.
        unsafe { ff::avcodec_parameters_free(&mut par) };
        let mut next = next?;
        std::mem::swap(&mut self.ctx, &mut next.ctx);
        self.name = std::mem::take(&mut next.name);
        self.hardware = next.hardware;
        self.hardware_error = (!next.hardware).then(|| why.to_string());
        self.replay = startup;
        log::info!("now decoding with {}", self.name);
        Ok(())
    }

    /// Sends a packet to the native decoder, keeping a reference to it while
    /// the decoder is still starting up.
    #[cfg(target_os = "linux")]
    fn send_native(n: &mut Native, pkt: *const ff::AVPacket) -> Result<bool> {
        let accepted = n.dec.send(pkt)?;
        if accepted
            && !pkt.is_null()
            && let Some(s) = n.startup.as_mut()
        {
            if s.len() < STARTUP_PACKETS {
                let copy = Packet::new();
                // SAFETY: adds a reference to the caller's packet.
                if unsafe { ff::av_packet_ref(copy.as_ptr(), pkt) } >= 0 {
                    s.push(copy);
                }
            } else {
                n.startup = None;
            }
        }
        Ok(accepted)
    }

    /// Sends a packet (or end of stream when `pkt` is null). Returns false if
    /// the decoder is full and frames must be received first.
    pub(crate) fn send(&mut self, pkt: *const ff::AVPacket) -> Result<bool> {
        #[cfg(target_os = "linux")]
        while let Some(n) = self.native.as_mut() {
            // A retried native decoder first takes what the refused one had.
            let sent = match self.replay.front() {
                Some(p) => Self::send_native(n, p.as_ptr()).map(|accepted| (accepted, true)),
                None => Self::send_native(n, pkt).map(|accepted| (accepted, false)),
            };
            match sent {
                Ok((true, true)) => {
                    self.replay.pop_front();
                }
                Ok((accepted, false)) => return Ok(accepted),
                // Full while replaying: receive frames, then send again.
                Ok((false, true)) => return Ok(false),
                // To the next decoder, native once more or FFmpeg's.
                Err(e) => self.fall_back(&e)?,
            }
        }
        while let Some(p) = self.replay.front() {
            if !self.send_ffmpeg(p.as_ptr())? {
                return Ok(false);
            }
            self.replay.pop_front();
        }
        self.send_ffmpeg(pkt)
    }

    fn send_ffmpeg(&mut self, pkt: *const ff::AVPacket) -> Result<bool> {
        if self.ctx.is_null() {
            return Err(Error::Unsupported("decoder closed after a failure".into()));
        }
        // SAFETY: ctx is open; pkt valid or null.
        let r = unsafe { ff::avcodec_send_packet(self.ctx, pkt) };
        if r == ff::AVERROR_EAGAIN || r == ff::AVERROR_EOF_ {
            return Ok(false);
        }
        if r == ff::AVERROR_INVALIDDATA_ {
            log::debug!("{}: skipping invalid packet", self.name);
            return Ok(true);
        }
        check(r, "send packet")?;
        Ok(true)
    }

    /// Receives a frame. `Ok(None)` means more input is needed, `Ok(Some(false))`
    /// means the decoder is fully drained.
    pub fn receive(&mut self, frame: &mut Frame) -> Result<Option<bool>> {
        #[cfg(target_os = "linux")]
        if let Some(n) = self.native.as_mut() {
            match n.dec.receive(frame.0) {
                Ok(r) => {
                    if r == Some(true) {
                        n.startup = None;
                    }
                    return Ok(r);
                }
                Err(e) => {
                    self.fall_back(&e)?;
                    return Ok(None);
                }
            }
        }
        if self.ctx.is_null() {
            return Err(Error::Unsupported("decoder closed after a failure".into()));
        }
        // SAFETY: ctx is open; frame valid.
        let r = unsafe { ff::avcodec_receive_frame(self.ctx, frame.0) };
        if r == ff::AVERROR_EAGAIN {
            return Ok(None);
        }
        if r == ff::AVERROR_EOF_ {
            return Ok(Some(false));
        }
        check(r, "receive frame")?;
        if self.hardware {
            copy_out(frame)?;
        }
        Ok(Some(true))
    }

    /// A flag that, once set, cuts the native decoder's waits for the
    /// device short (the player sets it when closing).
    pub(crate) fn set_interrupt(&mut self, flag: Arc<AtomicBool>) {
        #[cfg(target_os = "linux")]
        if let Some(n) = self.native.as_mut() {
            n.dec.set_interrupt(flag);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = flag;
    }

    pub fn flush(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(n) = self.native.as_mut() {
            n.dec.flush();
            if n.startup.is_some() {
                n.startup = Some(Vec::new());
            }
            self.replay.clear();
            return;
        }
        self.replay.clear();
        if !self.ctx.is_null() {
            // SAFETY: ctx is open.
            unsafe { ff::avcodec_flush_buffers(self.ctx) };
        }
    }

    /// Best-effort presentation time of a decoded frame in seconds.
    pub fn frame_time(&self, frame: &Frame) -> Option<f64> {
        // SAFETY: valid frame.
        let ts = unsafe { (*frame.0).best_effort_timestamp };
        (ts != ff::AV_NOPTS_VALUE).then(|| ts as f64 * crate::q2d(self.time_base))
    }

    pub fn frame_duration(&self, frame: &Frame) -> f64 {
        // SAFETY: valid frame.
        let d = unsafe { (*frame.0).duration };
        if d > 0 {
            d as f64 * crate::q2d(self.time_base)
        } else {
            0.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{FrameConverter, PixelLayout};
    use crate::input::Input;
    use fp_core::source::FileSource;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    fn decode_all(name: &str, max: usize) -> (String, Vec<crate::VideoFrame>) {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data")
            .join(name);
        let mut input = Input::open(
            Arc::new(FileSource::open(&path).unwrap()),
            name,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        let vi = input.best_stream(ff::AVMEDIA_TYPE_VIDEO).unwrap();
        let mut dec = Decoder::open(input.streams()[vi], HwDecode::Auto).unwrap();
        let mut conv = FrameConverter::default();
        let pkt = Packet::new();
        let mut frame = Frame::new();
        let mut out = Vec::new();
        let mut eof = false;
        while out.len() < max {
            if !eof {
                if input.read(pkt.as_ptr()).unwrap() {
                    if pkt.stream_index() != vi {
                        unsafe { ff::av_packet_unref(pkt.as_ptr()) };
                        continue;
                    }
                    dec.send(pkt.as_ptr()).unwrap();
                    unsafe { ff::av_packet_unref(pkt.as_ptr()) };
                } else {
                    eof = true;
                    dec.send(std::ptr::null()).unwrap();
                }
            }
            loop {
                match dec.receive(&mut frame).unwrap() {
                    Some(true) => {
                        let t = dec.frame_time(&frame).unwrap_or(0.0);
                        out.push(conv.convert(frame.take_raw(), t, 0.0, 0).unwrap());
                    }
                    Some(false) => return (dec.name.clone(), out),
                    None => break,
                }
            }
        }
        (dec.name.clone(), out)
    }

    #[test]
    fn candidate_order_and_fallbacks() {
        use Candidate::*;
        let hevc = ff::AV_CODEC_ID_HEVC;
        assert_eq!(
            candidates(true, hevc, HwDecode::Auto, true, true),
            vec![NativeV4l2, Named(c"hevc_v4l2m2m", true), Default]
        );
        // After the native decoder fails (or with it disabled).
        assert_eq!(
            candidates(true, hevc, HwDecode::Auto, false, true),
            vec![Named(c"hevc_v4l2m2m", true), Default]
        );
        assert_eq!(
            candidates(true, ff::AV_CODEC_ID_H264, HwDecode::Auto, true, true)[0],
            NativeV4l2
        );
        assert_eq!(
            candidates(true, hevc, HwDecode::Off, true, true),
            vec![Default]
        );
        // 10-bit skips FFmpeg's V4L2 wrapper (its frames crashed the copy);
        // the native decoder decides for itself.
        assert_eq!(
            candidates(true, hevc, HwDecode::Auto, true, false),
            vec![NativeV4l2, Default]
        );
        assert_eq!(
            candidates(true, hevc, HwDecode::Auto, false, false),
            vec![Default]
        );
        assert!(eight_bit_420(ff::AV_PIX_FMT_YUV420P));
        assert!(eight_bit_420(ff::AV_PIX_FMT_NONE));
        assert!(!eight_bit_420(ff::AV_PIX_FMT_YUV420P10LE));
        // Codecs the native decoder does not handle go to FFmpeg directly.
        assert_eq!(
            candidates(true, ff::AV_CODEC_ID_VP9, HwDecode::Auto, true, true),
            vec![Named(c"vp9_v4l2m2m", true), Default]
        );
        assert_eq!(
            candidates(true, ff::AV_CODEC_ID_AV1, HwDecode::Auto, true, true),
            vec![NativeV4l2, Named(c"libdav1d", false), Default]
        );
        // Refused by the driver, or a SteamOS without hardware AV1.
        assert_eq!(
            candidates(true, ff::AV_CODEC_ID_AV1, HwDecode::Auto, false, true),
            vec![Named(c"libdav1d", false), Default]
        );
        assert_eq!(
            candidates(false, ff::AV_CODEC_ID_AAC, HwDecode::Auto, true, true),
            vec![Default]
        );
    }

    #[test]
    fn decodes_h264() {
        let (name, frames) = decode_all("h264_aac_180_LR.mp4", 100);
        assert_eq!(name, "h264", "no V4L2 device here, so software");
        assert_eq!(frames.len(), 60);
        let f = &frames[10];
        assert_eq!(
            (f.width, f.height, f.layout),
            (640, 320, PixelLayout::I420 { bits: 8 })
        );
        assert!((frames[30].pts - 1.0).abs() < 0.04, "{}", frames[30].pts);
        let planes = f.packed_planes();
        assert_eq!(planes[0].len(), 640 * 320);
        assert_eq!(planes[1].len(), 320 * 160);
        // testsrc2 is colourful: luma must vary.
        let (mn, mx) = planes[0]
            .iter()
            .fold((255u8, 0u8), |(a, b), &v| (a.min(v), b.max(v)));
        assert!(mx - mn > 100);
    }

    #[test]
    fn failed_hardware_opens_hold_no_session() {
        // No V4L2 device here: FFmpeg's hardware decoder is tried and fails,
        // and software decodes. Nothing may stay counted afterwards (other
        // tests open decoders at the same time, so allow them to finish).
        let (name, _) = decode_all("h264_aac_180_LR.mp4", 5);
        assert_eq!(name, "h264");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while hardware_sessions() != 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(hardware_sessions(), 0);
    }

    #[test]
    fn incomplete_hardware_frames_are_refused_not_copied() {
        // SAFETY: frames allocated and freed here.
        unsafe {
            let f = ff::av_frame_alloc();
            (*f).format = ff::AV_PIX_FMT_P010LE;
            (*f).width = 256;
            (*f).height = 128;
            assert_eq!(ff::av_frame_get_buffer(f, 0), 0);
            assert!(planes_complete(f));
            // What the V4L2 wrapper handed back: rows shorter than the width.
            let full = (*f).linesize[0];
            (*f).linesize[0] = 256;
            assert!(!planes_complete(f));
            (*f).linesize[0] = full;
            let uv = (*f).data[1];
            (*f).data[1] = std::ptr::null_mut();
            assert!(!planes_complete(f));
            (*f).data[1] = uv;
            (*f).linesize[1] = 0;
            let mut frame = Frame(f); // frees it
            assert!(copy_out(&mut frame).is_err(), "refused instead of aborting");
        }
    }

    #[test]
    fn hardware_frames_are_copied_out_unchanged() {
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/h264_aac_180_LR.mp4");
        let mut input = Input::open(
            Arc::new(FileSource::open(&path).unwrap()),
            "x.mp4",
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        let vi = input.best_stream(ff::AVMEDIA_TYPE_VIDEO).unwrap();
        let mut dec = Decoder::open(input.streams()[vi], HwDecode::Off).unwrap();
        let pkt = Packet::new();
        let mut frame = Frame::new();
        while dec.receive(&mut frame).unwrap() != Some(true) {
            assert!(input.read(pkt.as_ptr()).unwrap());
            if pkt.stream_index() == vi {
                dec.send(pkt.as_ptr()).unwrap();
            }
            unsafe { ff::av_packet_unref(pkt.as_ptr()) };
        }
        let mut conv = FrameConverter::default();
        let mut copy = Frame::new();
        unsafe { ff::av_frame_ref(copy.as_ptr(), frame.as_ptr()) };
        let before = unsafe { (*frame.as_ptr()).buf[0] };
        copy_out(&mut copy).unwrap();
        unsafe {
            assert_ne!((*copy.as_ptr()).buf[0], before, "own buffer");
            assert_eq!((*copy.as_ptr()).pts, (*frame.as_ptr()).pts);
        }
        let a = conv.convert(frame.take_raw(), 0.0, 0.0, 0).unwrap();
        let b = conv.convert(copy.take_raw(), 0.0, 0.0, 0).unwrap();
        assert_eq!((a.width, a.height, a.layout), (b.width, b.height, b.layout));
        assert_eq!(a.packed_planes(), b.packed_planes());
    }

    #[test]
    fn decodes_hevc_10bit() {
        let (_, frames) = decode_all("hevc10_tb.mkv", 5);
        assert_eq!(frames[0].layout, PixelLayout::I420 { bits: 10 });
        let y = &frames[0].packed_planes()[0];
        assert_eq!(y.len(), 512 * 512 * 2);
        let max = y
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .max()
            .unwrap();
        assert!(
            max <= 1023 && max > 600,
            "10-bit values in low bits, got max {max}"
        );
    }

    #[test]
    fn decodes_av1_with_dav1d_and_vp9() {
        let (name, frames) = decode_all("av1_opus.webm", 24);
        assert_eq!(name, "libdav1d");
        assert_eq!(frames.len(), 24);
        let (_, v) = decode_all("vp9.webm", 5);
        assert_eq!(v[0].width, 320);
    }
}
