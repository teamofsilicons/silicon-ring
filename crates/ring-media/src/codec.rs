//! Opus and voice activity detection, from the copies libwebrtc already carries: the calls'
//! own codec, so nothing else is built or shipped for them.

use std::{ffi::c_int, ptr::NonNull};

use anyhow::{Result, bail};

use crate::audio::RECORD_RATE;

#[repr(C)]
struct OpusEncoder {
    _opaque: [u8; 0],
}

#[repr(C)]
struct OpusDecoder {
    _opaque: [u8; 0],
}

#[repr(C)]
struct VadInst {
    _opaque: [u8; 0],
}

// SAFETY: these match libopus's `opus.h` and libwebrtc's `webrtc_vad.h`, which are stable C APIs.
// `opus_encoder_ctl` is variadic in C and must be declared so: on Apple arm64 variadic arguments
// travel on the stack.
unsafe extern "C" {
    fn opus_encoder_create(
        rate: i32,
        channels: c_int,
        application: c_int,
        error: *mut c_int,
    ) -> *mut OpusEncoder;
    fn opus_encode(
        encoder: *mut OpusEncoder,
        pcm: *const i16,
        frame_size: c_int,
        data: *mut u8,
        max_bytes: i32,
    ) -> i32;
    fn opus_encoder_ctl(encoder: *mut OpusEncoder, request: c_int, ...) -> c_int;
    fn opus_encoder_destroy(encoder: *mut OpusEncoder);

    fn opus_decoder_create(rate: i32, channels: c_int, error: *mut c_int) -> *mut OpusDecoder;
    fn opus_decode(
        decoder: *mut OpusDecoder,
        data: *const u8,
        length: i32,
        pcm: *mut i16,
        frame_size: c_int,
        fec: c_int,
    ) -> c_int;
    fn opus_decoder_destroy(decoder: *mut OpusDecoder);

    fn WebRtcVad_Create() -> *mut VadInst;
    fn WebRtcVad_Init(vad: *mut VadInst) -> c_int;
    fn WebRtcVad_set_mode(vad: *mut VadInst, mode: c_int) -> c_int;
    fn WebRtcVad_Process(
        vad: *mut VadInst,
        rate: c_int,
        frame: *const i16,
        samples: usize,
    ) -> c_int;
    fn WebRtcVad_Free(vad: *mut VadInst);
}

const OPUS_APPLICATION_VOIP: c_int = 2048;
const OPUS_SET_BITRATE: c_int = 4002;
const OPUS_SET_VBR: c_int = 4006;
const OPUS_SET_BANDWIDTH: c_int = 4008;
const OPUS_SET_COMPLEXITY: c_int = 4010;
const OPUS_SET_VBR_CONSTRAINT: c_int = 4020;
const OPUS_SET_SIGNAL: c_int = 4024;
const OPUS_GET_LOOKAHEAD: c_int = 4027;
const OPUS_SIGNAL_VOICE: c_int = 3001;
const OPUS_BANDWIDTH_FULLBAND: c_int = 1105;

/// Quieter than this (about -66 dBFS) is an empty line, whatever the detector makes of it.
const EMPTY: u16 = 16;

/// The most one Opus packet can hold (RFC 6716).
const MAX_PACKET: usize = 1275 * 3 + 7;

/// A mono speech encoder at [`RECORD_RATE`], with a variable bitrate around `bitrate`.
pub struct Encoder {
    raw: NonNull<OpusEncoder>,
    packet: Vec<u8>,
}

// SAFETY: the encoder is a plain allocation with no thread affinity, used through `&mut`.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(bitrate: i32, complexity: i32) -> Result<Self> {
        let mut error = 0;
        // SAFETY: `error` outlives the call; the result is checked before use.
        let raw = unsafe {
            opus_encoder_create(RECORD_RATE as i32, 1, OPUS_APPLICATION_VOIP, &mut error)
        };
        let Some(raw) = NonNull::new(raw).filter(|_| error == 0) else {
            bail!("Opus encoder not created (error {error})");
        };
        let encoder = Self {
            raw,
            packet: vec![0; MAX_PACKET],
        };
        for (request, value) in [
            (OPUS_SET_BITRATE, bitrate),
            (OPUS_SET_VBR, 1),
            (OPUS_SET_VBR_CONSTRAINT, 0),
            (OPUS_SET_COMPLEXITY, complexity),
            (OPUS_SET_SIGNAL, OPUS_SIGNAL_VOICE),
            // Otherwise a low bitrate narrows the sound and switches coding modes, and ffmpeg's
            // decoder answers some of those switches with a burst of noise.
            (OPUS_SET_BANDWIDTH, OPUS_BANDWIDTH_FULLBAND),
        ] {
            // SAFETY: a live encoder, and each of these requests takes one `opus_int32`.
            let status = unsafe { opus_encoder_ctl(raw.as_ptr(), request, value) };
            if status != 0 {
                bail!("Opus encoder option {request} refused (error {status})");
            }
        }
        Ok(encoder)
    }

    /// Changes the bitrate from the next frame on.
    pub fn set_bitrate(&mut self, bitrate: i32) -> Result<()> {
        // SAFETY: a live encoder; the request takes one `opus_int32`.
        let status = unsafe { opus_encoder_ctl(self.raw.as_ptr(), OPUS_SET_BITRATE, bitrate) };
        if status != 0 {
            bail!("Opus bitrate {bitrate} refused (error {status})");
        }
        Ok(())
    }

    /// Samples at the start of the decoded stream that a player must skip.
    pub fn lookahead(&self) -> Result<u16> {
        let mut samples: i32 = 0;
        // SAFETY: a live encoder; the request writes one `opus_int32`.
        let status =
            unsafe { opus_encoder_ctl(self.raw.as_ptr(), OPUS_GET_LOOKAHEAD, &mut samples) };
        if status != 0 {
            bail!("Opus lookahead unknown (error {status})");
        }
        Ok(u16::try_from(samples)?)
    }

    /// Encodes one frame (2.5 to 60 ms of samples) into one packet.
    pub fn encode(&mut self, frame: &[i16]) -> Result<&[u8]> {
        // SAFETY: both buffers are valid for the lengths given, and libopus checks the frame size.
        let written = unsafe {
            opus_encode(
                self.raw.as_ptr(),
                frame.as_ptr(),
                frame.len() as c_int,
                self.packet.as_mut_ptr(),
                self.packet.len() as i32,
            )
        };
        if written < 0 {
            bail!("Opus encoding failed (error {written})");
        }
        Ok(&self.packet[..written as usize])
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: created by `opus_encoder_create` and destroyed once.
        unsafe { opus_encoder_destroy(self.raw.as_ptr()) }
    }
}

/// A mono decoder at [`RECORD_RATE`].
pub struct Decoder {
    raw: NonNull<OpusDecoder>,
    pcm: Vec<i16>,
}

// SAFETY: as for `Encoder`.
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new() -> Result<Self> {
        let mut error = 0;
        // SAFETY: `error` outlives the call; the result is checked before use.
        let raw = unsafe { opus_decoder_create(RECORD_RATE as i32, 1, &mut error) };
        let Some(raw) = NonNull::new(raw).filter(|_| error == 0) else {
            bail!("Opus decoder not created (error {error})");
        };
        Ok(Self {
            raw,
            // 120 ms, the most one packet can hold.
            pcm: vec![0; RECORD_RATE as usize * 120 / 1000],
        })
    }

    pub fn decode(&mut self, packet: &[u8]) -> Result<&[i16]> {
        // SAFETY: both buffers are valid for the lengths given.
        let samples = unsafe {
            opus_decode(
                self.raw.as_ptr(),
                packet.as_ptr(),
                packet.len() as i32,
                self.pcm.as_mut_ptr(),
                self.pcm.len() as c_int,
                0,
            )
        };
        if samples < 0 {
            bail!("Opus decoding failed (error {samples})");
        }
        Ok(&self.pcm[..samples as usize])
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: created by `opus_decoder_create` and destroyed once.
        unsafe { opus_decoder_destroy(self.raw.as_ptr()) }
    }
}

/// libwebrtc's voice activity detector, at its least aggressive: it would rather hear speech in a
/// noise than miss a quiet word.
pub struct Vad(NonNull<VadInst>);

// SAFETY: as for `Encoder`.
unsafe impl Send for Vad {}

impl Vad {
    pub fn new() -> Result<Self> {
        // SAFETY: the result is checked before use, and freed by `Drop` from here on.
        let Some(raw) = NonNull::new(unsafe { WebRtcVad_Create() }) else {
            bail!("voice detector not created");
        };
        let vad = Self(raw);
        // SAFETY: a live detector.
        if unsafe { WebRtcVad_Init(raw.as_ptr()) } != 0
            || unsafe { WebRtcVad_set_mode(raw.as_ptr(), 0) } != 0
        {
            bail!("voice detector not initialised");
        }
        Ok(vad)
    }

    /// Whether a 10, 20 or 30 ms frame at [`RECORD_RATE`] holds speech. A frame it cannot judge
    /// counts as speech. The detector follows the background noise, so give it every frame.
    pub fn speech(&mut self, frame: &[i16]) -> bool {
        // SAFETY: the frame is valid for its length, which the detector checks.
        let speech = unsafe {
            WebRtcVad_Process(
                self.0.as_ptr(),
                RECORD_RATE as c_int,
                frame.as_ptr(),
                frame.len(),
            ) != 0
        };
        speech && frame.iter().any(|s| s.unsigned_abs() >= EMPTY)
    }
}

impl Drop for Vad {
    fn drop(&mut self) {
        // SAFETY: created by `WebRtcVad_Create` and freed once.
        unsafe { WebRtcVad_Free(self.0.as_ptr()) }
    }
}
