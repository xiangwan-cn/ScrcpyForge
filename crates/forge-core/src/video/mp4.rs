//! Remux scrcpy H264 access units into small fragmented-MP4 segments.
//! libavformat is already part of the video stack. No decoder or encoder is
//! opened here: the original compressed NAL units are copied into MP4 samples.
use anyhow::{bail, Context, Result};
use bytes::Bytes;
use ffmpeg_next::{self as ffmpeg, ffi::*};
use std::{ffi::c_void, ptr, slice};

const MAX_PACKET: usize = 8 * 1024 * 1024;
const MAX_OUTPUT: usize = MAX_PACKET + 256 * 1024;
const MAX_CONFIG: usize = 64 * 1024;
const IO_BUFFER: usize = 32 * 1024;
const MICROSECONDS: AVRational = AVRational {
    num: 1,
    den: 1_000_000,
};

#[derive(PartialEq, Eq)]
struct H264Config {
    annexb: Vec<u8>,
    codec: String,
}

fn start_code(data: &[u8], mut offset: usize) -> Option<(usize, usize)> {
    while offset + 3 <= data.len() {
        if data[offset] == 0 && data[offset + 1] == 0 {
            if data[offset + 2] == 1 {
                return Some((offset, offset + 3));
            }
            if offset + 4 <= data.len() && data[offset + 2..offset + 4] == [0, 1] {
                return Some((offset, offset + 4));
            }
        }
        offset += 1;
    }
    None
}

impl H264Config {
    fn parse(keyframe: &[u8]) -> Result<Self> {
        if keyframe.len() > MAX_PACKET {
            bail!("direct H264 packet exceeds the preview limit");
        }
        let mut cursor = start_code(keyframe, 0);
        let mut sps = Vec::<&[u8]>::new();
        let mut pps = Vec::<&[u8]>::new();
        let mut idr = false;
        while let Some((_, begin)) = cursor {
            cursor = start_code(keyframe, begin);
            let end = cursor.map(|(start, _)| start).unwrap_or(keyframe.len());
            let mut nal = &keyframe[begin..end];
            // Drop Annex-B trailing_zero_8bits, not any bytes inside a NAL.
            while nal.last() == Some(&0) {
                nal = &nal[..nal.len() - 1];
            }
            let Some(&first) = nal.first() else { continue };
            let sets = match first & 0x1f {
                7 if nal.len() >= 4 => &mut sps,
                8 => &mut pps,
                5 => {
                    idr = true;
                    continue;
                }
                _ => continue,
            };
            if !sets.contains(&nal) {
                // Reject unconstrained parameter-set lists before allocating.
                if sets.len() >= 32 || nal.len() > MAX_CONFIG {
                    bail!("unsupported H264 parameter sets");
                }
                sets.push(nal);
            }
        }
        let first = sps.first().context("H264 keyframe is missing SPS")?;
        if pps.is_empty() || !idr {
            bail!("H264 keyframe is missing PPS or IDR");
        }
        let config_size: usize = sps.iter().chain(&pps).map(|nal| nal.len() + 4).sum();
        if config_size > MAX_CONFIG {
            bail!("H264 configuration exceeds the preview limit");
        }
        let codec = format!("avc1.{:02X}{:02X}{:02X}", first[1], first[2], first[3]);
        let mut annexb = Vec::with_capacity(config_size);
        for nal in sps.into_iter().chain(pps) {
            annexb.extend_from_slice(&[0, 0, 0, 1]);
            annexb.extend_from_slice(nal);
        }
        Ok(Self { annexb, codec })
    }
}

fn check(result: i32) -> Result<()> {
    if result < 0 {
        Err(ffmpeg::Error::from(result).into())
    } else {
        Ok(())
    }
}

#[derive(Default)]
struct OutputBytes {
    pending: Vec<u8>,
}

// SAFETY: libavformat invokes this synchronously during mux calls. The opaque
// pointer is a stable, exclusively owned Box<OutputBytes> for this instance.
// No panic may cross the C ABI, so lengths and allocations are checked.
unsafe extern "C" fn write_bytes(opaque: *mut c_void, data: *const u8, size: i32) -> i32 {
    if opaque.is_null() || data.is_null() || size < 0 {
        return AVERROR(ffmpeg::error::EINVAL);
    }
    let output = unsafe { &mut *opaque.cast::<OutputBytes>() };
    let size = size as usize;
    if size > MAX_OUTPUT.saturating_sub(output.pending.len()) {
        return AVERROR(ffmpeg::error::EFBIG);
    }
    if output.pending.try_reserve(size).is_err() {
        return AVERROR(ffmpeg::error::ENOMEM);
    }
    output
        .pending
        .extend_from_slice(unsafe { slice::from_raw_parts(data, size) });
    size as i32
}

/// Private, bounded mux state for one HTTP viewer. A new stream starts at a
/// decodable IDR and ends on incompatible configuration or lost packet order.
pub struct H264Mp4Muxer {
    format: *mut AVFormatContext,
    io: *mut AVIOContext,
    packet: *mut AVPacket,
    output: Box<OutputBytes>,
    config: H264Config,
    time_base: AVRational,
    nominal_duration: i64,
    next_time: i64,
    last_source_pts: Option<i64>,
    header_written: bool,
}

// SAFETY: all three C objects and their callback buffer are exclusively
// owned. Calls are synchronous and require &mut self; no FFmpeg worker or
// concurrent callback exists. The Box address is stable across task moves.
unsafe impl Send for H264Mp4Muxer {}

impl H264Mp4Muxer {
    pub fn new(width: u32, height: u32, fps: u32, keyframe: &[u8]) -> Result<(Self, Bytes)> {
        if width == 0 || height == 0 || width > 8192 || height > 8192 || !(1..=120).contains(&fps) {
            bail!("invalid direct video geometry or frame rate");
        }
        ffmpeg::init()?;
        let config = H264Config::parse(keyframe)?;
        let mut mux = Self {
            format: ptr::null_mut(),
            io: ptr::null_mut(),
            packet: ptr::null_mut(),
            output: Box::default(),
            config,
            time_base: MICROSECONDS,
            nominal_duration: 1_000_000 / i64::from(fps),
            next_time: 0,
            last_source_pts: None,
            header_written: false,
        };
        // SAFETY: each allocation is checked before use; ownership is recorded
        // immediately in mux and Drop releases all partially initialized state.
        unsafe {
            check(avformat_alloc_output_context2(
                &mut mux.format,
                ptr::null(),
                c"mp4".as_ptr(),
                ptr::null(),
            ))?;
            if mux.format.is_null() {
                bail!("could not create MP4 muxer");
            }

            let buffer = av_malloc(IO_BUFFER).cast::<u8>();
            if buffer.is_null() {
                bail!("could not allocate MP4 IO buffer");
            }
            mux.io = avio_alloc_context(
                buffer,
                IO_BUFFER as i32,
                1,
                (&mut *mux.output as *mut OutputBytes).cast(),
                None,
                Some(write_bytes),
                None,
            );
            if mux.io.is_null() {
                av_free(buffer.cast());
                bail!("could not create MP4 output");
            }
            (*mux.format).pb = mux.io;
            (*mux.format).flags |= AVFMT_FLAG_CUSTOM_IO;

            let stream = avformat_new_stream(mux.format, ptr::null());
            if stream.is_null() || (*stream).codecpar.is_null() {
                bail!("could not create MP4 track");
            }
            (*stream).time_base = MICROSECONDS;
            (*stream).avg_frame_rate = AVRational {
                num: fps as i32,
                den: 1,
            };
            let parameters = &mut *(*stream).codecpar;
            parameters.codec_type = AVMediaType::AVMEDIA_TYPE_VIDEO;
            parameters.codec_id = AVCodecID::AV_CODEC_ID_H264;
            parameters.width = width as i32;
            parameters.height = height as i32;
            let config = &mux.config.annexb;
            let extra =
                av_mallocz(config.len() + AV_INPUT_BUFFER_PADDING_SIZE as usize).cast::<u8>();
            if extra.is_null() {
                bail!("could not allocate H264 track configuration");
            }
            ptr::copy_nonoverlapping(config.as_ptr(), extra, config.len());
            parameters.extradata = extra;
            parameters.extradata_size = config.len() as i32;

            mux.packet = av_packet_alloc();
            if mux.packet.is_null() {
                bail!("could not allocate MP4 packet");
            }
            let mut options = ptr::null_mut();
            let result = (|| -> Result<()> {
                check(av_dict_set(
                    &mut options,
                    c"movflags".as_ptr(),
                    c"empty_moov+default_base_moof+frag_custom+skip_trailer".as_ptr(),
                    0,
                ))?;
                check(av_dict_set(
                    &mut options,
                    c"video_track_timescale".as_ptr(),
                    c"1000000".as_ptr(),
                    0,
                ))?;
                check(avformat_write_header(mux.format, &mut options))?;
                mux.header_written = true;
                Ok(())
            })();
            av_dict_free(&mut options);
            result?;
            mux.time_base = (*stream).time_base;
        }
        let init = mux.take_output()?;
        if init.is_empty() {
            bail!("MP4 initialization segment is empty");
        }
        Ok((mux, init))
    }

    pub fn mime_type(&self) -> String {
        format!("video/mp4; codecs=\"{}\"", self.config.codec)
    }

    /// Presentation time of the next emitted access unit, on this muxer's
    /// existing normalized timeline. Used only for Web diagnostics.
    pub fn next_time_us(&self) -> i64 {
        self.next_time
    }

    /// Return a fragment immediately, including for a lone/static IDR. The
    /// observed packet cadence informs sample duration, but long static gaps
    /// must not create timeline holes that stall a low-latency MSE player.
    pub fn push(&mut self, data: &[u8], pts_us: i64, keyframe: bool) -> Result<Bytes> {
        if data.is_empty() || data.len() > MAX_PACKET {
            bail!("invalid direct H264 packet length");
        }
        if keyframe && H264Config::parse(data)? != self.config {
            bail!("H264 configuration changed");
        }
        if self.last_source_pts.is_some_and(|last| pts_us < last) {
            // We don't invent DTS for reordered/B-frame sources. The browser
            // can fall back to the decoder/JPEG path for these encoders.
            bail!("H264 source timestamps reordered");
        }
        let duration = self
            .last_source_pts
            .and_then(|last| pts_us.checked_sub(last))
            .filter(|delta| *delta > 0)
            .map(|delta| delta.clamp(1_000, 100_000))
            .unwrap_or(self.nominal_duration);
        let start = self.next_time;
        self.next_time = start
            .checked_add(duration)
            .context("MP4 timestamp overflow")?;
        self.last_source_pts = Some(pts_us);

        // Allocate a padded AVPacket through FFmpeg and always unref it,
        // including on a mux error. av_write_frame does not take ownership.
        unsafe {
            check(av_new_packet(self.packet, data.len() as i32))?;
            ptr::copy_nonoverlapping(data.as_ptr(), (*self.packet).data, data.len());
            (*self.packet).stream_index = 0;
            (*self.packet).pts = start;
            (*self.packet).dts = start;
            (*self.packet).duration = duration;
            (*self.packet).flags = if keyframe { AV_PKT_FLAG_KEY } else { 0 };
            av_packet_rescale_ts(self.packet, MICROSECONDS, self.time_base);
            let result = av_write_frame(self.format, self.packet);
            av_packet_unref(self.packet);
            check(result)?;
            // frag_custom: flush this exact access unit, not an entire GOP.
            check(av_write_frame(self.format, ptr::null_mut()))?;
        }
        self.take_output()
    }

    fn take_output(&mut self) -> Result<Bytes> {
        // SAFETY: AVIOContext belongs to self; flush calls our owned callback.
        unsafe {
            avio_flush(self.io);
            check((*self.io).error)?;
        }
        Ok(Bytes::from(std::mem::take(&mut self.output.pending)))
    }
}

impl Drop for H264Mp4Muxer {
    fn drop(&mut self) {
        // SAFETY: context/packet/io are either null or uniquely owned.
        // The AVIO buffer can be replaced internally; free the current
        // pointer as required by FFmpeg's custom-IO ownership contract.
        unsafe {
            av_packet_free(&mut self.packet);
            if !self.format.is_null() {
                if self.header_written {
                    let _ = av_write_trailer(self.format);
                }
                avformat_free_context(self.format);
            }
            if !self.io.is_null() {
                av_freep((&mut (*self.io).buffer as *mut *mut u8).cast());
                avio_context_free(&mut self.io);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Synthetic 32x32 baseline H264 IDR (SPS/PPS/IDR only).
    const KEYFRAME: &[u8] = &[
        0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x0a, 0xdc, 0x96, 0xc0, 0x44, 0, 0, 3, 0, 4, 0, 0, 3, 0,
        0x52, 0x3c, 0x48, 0x9e, 0, 0, 0, 1, 0x68, 0xce, 0x0f, 0xc8, 0, 0, 0, 1, 0x65, 0x88, 0x84,
        0x3a, 0x11, 0x8a, 0, 2, 0x18, 0xf1, 0xc0, 0, 0x40, 0xf6, 0x38, 0, 8, 0x79, 0x49, 0xd7,
        0x5e,
    ];

    fn contains_box(bytes: &[u8], name: &[u8; 4]) -> bool {
        bytes.windows(4).any(|value| value == name)
    }

    #[test]
    fn remux_emits_init_and_immediate_fragments_without_a_decoder() {
        let (mut mux, init) = H264Mp4Muxer::new(32, 32, 15, KEYFRAME).unwrap();
        assert_eq!(mux.mime_type(), "video/mp4; codecs=\"avc1.42C00A\"");
        assert!(
            contains_box(&init, b"ftyp")
                && contains_box(&init, b"moov")
                && contains_box(&init, b"avcC")
        );
        for pts in [1000, 67_000, 20_000_000] {
            let fragment = mux.push(KEYFRAME, pts, true).unwrap();
            assert!(contains_box(&fragment, b"moof") && contains_box(&fragment, b"mdat"));
        }
        assert!(mux.push(KEYFRAME, 2, true).is_err());
    }

    #[test]
    fn malformed_or_non_idr_configuration_is_rejected() {
        for bytes in [b"garbage".as_slice(), &KEYFRAME[..25], &KEYFRAME[25..]] {
            assert!(H264Mp4Muxer::new(32, 32, 15, bytes).is_err());
        }
    }
}
