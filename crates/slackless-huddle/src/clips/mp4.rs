//! Pure-Rust ISO-BMFF H.264 (+ optional AAC) `.mp4` muxer (`ftyp`/`mdat`/`moov`/`avcC`).

use crate::video::split_annex_b_nals;
use crate::{HuddleError, Result};

use super::audio::AacAudioTrack;

const UNITY_MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn checked_u32(value: usize, what: &str) -> Result<u32> {
    u32::try_from(value).map_err(|_| HuddleError::Codec(format!("{what} exceeds u32 MP4 limit")))
}

fn checked_u32_add(lhs: usize, rhs: usize, what: &str) -> Result<u32> {
    lhs.checked_add(rhs)
        .and_then(|sum| u32::try_from(sum).ok())
        .ok_or_else(|| HuddleError::Codec(format!("{what} exceeds u32 MP4 limit")))
}

fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Result<Vec<u8>> {
    let total_len = payload
        .len()
        .checked_add(8)
        .ok_or_else(|| HuddleError::Codec("MP4 box size exceeds usize limit".into()))?;
    let size = checked_u32(total_len, "MP4 box size")?;
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    Ok(out)
}

fn mp4_full_box(fourcc: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Result<Vec<u8>> {
    let body_len = payload
        .len()
        .checked_add(4)
        .ok_or_else(|| HuddleError::Codec("MP4 full box size exceeds usize limit".into()))?;
    let mut body = Vec::with_capacity(body_len);
    let vf = (u32::from(version) << 24) | (flags & 0x00FF_FFFF);
    body.extend_from_slice(&vf.to_be_bytes());
    body.extend_from_slice(payload);
    mp4_box(fourcc, &body)
}

/// Shared track specification for building either a video (`vide`) or audio (`soun`) ISO-BMFF `trak`.
struct TrakSpec<'a> {
    track_id: u32,
    movie_duration: u32,
    alternate_group: u16,
    volume: u16,
    width: u16,
    height: u16,
    media_timescale: u32,
    media_duration: u32,
    handler_type: &'a [u8; 4],
    handler_name: &'a [u8],
    media_header: Vec<u8>,
    sample_entry: Vec<u8>,
    sample_sizes: &'a [u32],
    sample_delta: u32,
    chunk_offset: u32,
    sync_samples: Option<&'a [u32]>,
}

fn build_mp4_trak(spec: &TrakSpec<'_>) -> Result<Vec<u8>> {
    let sample_count = checked_u32(spec.sample_sizes.len(), "MP4 track sample count")?;

    let mut stsd_body = Vec::new();
    stsd_body.extend_from_slice(&1u32.to_be_bytes());
    stsd_body.extend_from_slice(&spec.sample_entry);
    let stsd = mp4_full_box(b"stsd", 0, 0, &stsd_body)?;

    let mut stts_body = Vec::new();
    stts_body.extend_from_slice(&1u32.to_be_bytes());
    stts_body.extend_from_slice(&sample_count.to_be_bytes());
    stts_body.extend_from_slice(&spec.sample_delta.to_be_bytes());
    let stts = mp4_full_box(b"stts", 0, 0, &stts_body)?;

    let stss = match spec.sync_samples {
        Some(sync) => {
            let sync_count = checked_u32(sync.len(), "MP4 sync sample count")?;
            let mut stss_body = Vec::new();
            stss_body.extend_from_slice(&sync_count.to_be_bytes());
            for &idx in sync {
                stss_body.extend_from_slice(&idx.to_be_bytes());
            }
            Some(mp4_full_box(b"stss", 0, 0, &stss_body)?)
        }
        None => None,
    };

    let mut stsc_body = Vec::new();
    stsc_body.extend_from_slice(&1u32.to_be_bytes()); // entry_count = 1 chunk holds all samples
    stsc_body.extend_from_slice(&1u32.to_be_bytes()); // first_chunk
    stsc_body.extend_from_slice(&sample_count.to_be_bytes());
    stsc_body.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
    let stsc = mp4_full_box(b"stsc", 0, 0, &stsc_body)?;

    let mut stsz_body = Vec::new();
    stsz_body.extend_from_slice(&0u32.to_be_bytes()); // variable sample sizes
    stsz_body.extend_from_slice(&sample_count.to_be_bytes());
    for &sz in spec.sample_sizes {
        stsz_body.extend_from_slice(&sz.to_be_bytes());
    }
    let stsz = mp4_full_box(b"stsz", 0, 0, &stsz_body)?;

    let mut stco_body = Vec::new();
    stco_body.extend_from_slice(&1u32.to_be_bytes());
    stco_body.extend_from_slice(&spec.chunk_offset.to_be_bytes());
    let stco = mp4_full_box(b"stco", 0, 0, &stco_body)?;

    let mut stbl_body = Vec::new();
    stbl_body.extend_from_slice(&stsd);
    stbl_body.extend_from_slice(&stts);
    if let Some(stss_box) = &stss {
        stbl_body.extend_from_slice(stss_box);
    }
    stbl_body.extend_from_slice(&stsc);
    stbl_body.extend_from_slice(&stsz);
    stbl_body.extend_from_slice(&stco);
    let stbl = mp4_box(b"stbl", &stbl_body)?;

    let url_box = mp4_full_box(b"url ", 0, 1, &[])?;
    let mut dref_body = Vec::new();
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url_box);
    let dref = mp4_full_box(b"dref", 0, 0, &dref_body)?;
    let dinf = mp4_box(b"dinf", &dref)?;

    let mut minf_body = Vec::new();
    minf_body.extend_from_slice(&spec.media_header);
    minf_body.extend_from_slice(&dinf);
    minf_body.extend_from_slice(&stbl);
    let minf = mp4_box(b"minf", &minf_body)?;

    let mut mdhd_body = Vec::new();
    mdhd_body.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    mdhd_body.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    mdhd_body.extend_from_slice(&spec.media_timescale.to_be_bytes());
    mdhd_body.extend_from_slice(&spec.media_duration.to_be_bytes());
    mdhd_body.extend_from_slice(&0x55C4u16.to_be_bytes()); // und language
    mdhd_body.extend_from_slice(&0u16.to_be_bytes());
    let mdhd = mp4_full_box(b"mdhd", 0, 0, &mdhd_body)?;

    let mut hdlr_body = Vec::new();
    hdlr_body.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
    hdlr_body.extend_from_slice(spec.handler_type);
    hdlr_body.extend_from_slice(&[0u8; 12]); // reserved
    hdlr_body.extend_from_slice(spec.handler_name);
    let hdlr = mp4_full_box(b"hdlr", 0, 0, &hdlr_body)?;

    let mut mdia_body = Vec::new();
    mdia_body.extend_from_slice(&mdhd);
    mdia_body.extend_from_slice(&hdlr);
    mdia_body.extend_from_slice(&minf);
    let mdia = mp4_box(b"mdia", &mdia_body)?;

    let mut tkhd_body = Vec::new();
    tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // creation_time
    tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // modification_time
    tkhd_body.extend_from_slice(&spec.track_id.to_be_bytes());
    tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // reserved
    tkhd_body.extend_from_slice(&spec.movie_duration.to_be_bytes());
    tkhd_body.extend_from_slice(&[0u8; 8]); // reserved
    tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // layer
    tkhd_body.extend_from_slice(&spec.alternate_group.to_be_bytes());
    tkhd_body.extend_from_slice(&spec.volume.to_be_bytes());
    tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // reserved
    for m in UNITY_MATRIX {
        tkhd_body.extend_from_slice(&m.to_be_bytes());
    }
    tkhd_body.extend_from_slice(&(u32::from(spec.width) << 16).to_be_bytes());
    tkhd_body.extend_from_slice(&(u32::from(spec.height) << 16).to_be_bytes());
    let tkhd = mp4_full_box(b"tkhd", 0, 0x0000_0003, &tkhd_body)?; // enabled + in_movie

    let mut trak_body = Vec::new();
    trak_body.extend_from_slice(&tkhd);
    trak_body.extend_from_slice(&mdia);
    mp4_box(b"trak", &trak_body)
}

enum VideoTiming {
    FixedSampleDelta(u32),
    ElapsedMs(u64),
}

/// Mux Annex-B H.264 access units into a self-contained ISO-BMFF `.mp4` container.
pub fn mux_h264_mp4(width: u32, height: u32, fps: u32, frames: &[Vec<u8>]) -> Result<Vec<u8>> {
    mux_h264_aac_mp4(width, height, fps, frames, None)
}

/// Mux Annex-B H.264 video frames (and optional AAC audio) into an ISO BMFF MP4 container using
/// the exact recorded duration in milliseconds so fractional frame rates never drift A/V sync.
pub(crate) fn mux_h264_aac_mp4_with_duration(
    width: u32,
    height: u32,
    elapsed_ms: u64,
    frames: &[Vec<u8>],
    audio: Option<&AacAudioTrack>,
) -> Result<Vec<u8>> {
    let timescale: u32 = 90_000;
    mux_h264_aac_mp4_inner(
        width,
        height,
        timescale,
        VideoTiming::ElapsedMs(elapsed_ms),
        frames,
        audio,
    )
}

/// Mux Annex-B H.264 video frames (and optional AAC audio) into an ISO BMFF MP4 container.
pub fn mux_h264_aac_mp4(
    width: u32,
    height: u32,
    fps: u32,
    frames: &[Vec<u8>],
    audio: Option<&AacAudioTrack>,
) -> Result<Vec<u8>> {
    let fps = fps.max(1);
    let timescale: u32 = 90_000;
    let sample_delta: u32 = (timescale / fps).max(1);
    mux_h264_aac_mp4_inner(
        width,
        height,
        timescale,
        VideoTiming::FixedSampleDelta(sample_delta),
        frames,
        audio,
    )
}

fn mux_h264_aac_mp4_inner(
    width: u32,
    height: u32,
    timescale: u32,
    timing: VideoTiming,
    frames: &[Vec<u8>],
    audio: Option<&AacAudioTrack>,
) -> Result<Vec<u8>> {
    let mut sps: Option<Vec<u8>> = None;
    let mut pps: Option<Vec<u8>> = None;
    let mut mdat_payload = Vec::new();
    let mut sample_sizes: Vec<u32> = Vec::with_capacity(frames.len());
    let mut sync_samples: Vec<u32> = Vec::new();

    for frame in frames {
        let nals = split_annex_b_nals(frame);
        let sample_start = mdat_payload.len();
        let mut is_idr = false;
        for nal in nals {
            let Some(&nal_header) = nal.first() else {
                continue;
            };
            let nal_type = nal_header & 0x1F;
            match nal_type {
                7 => {
                    if sps.is_none() {
                        sps = Some(nal.to_vec());
                    }
                }
                8 => {
                    if pps.is_none() {
                        pps = Some(nal.to_vec());
                    }
                }
                9 => {} // Access unit delimiter; skip in MP4 sample payload
                _ => {
                    if nal_type == 5 {
                        is_idr = true;
                    }
                    let nal_len = checked_u32(nal.len(), "H.264 NAL unit length")?;
                    mdat_payload.extend_from_slice(&nal_len.to_be_bytes());
                    mdat_payload.extend_from_slice(nal);
                }
            }
        }
        let sample_len = checked_u32(
            mdat_payload.len() - sample_start,
            "H.264 video sample length",
        )?;
        if sample_len > 0 {
            sample_sizes.push(sample_len);
            if is_idr {
                let sample_index = checked_u32(sample_sizes.len(), "H.264 video sample index")?;
                sync_samples.push(sample_index);
            }
        }
    }

    let sps = sps.ok_or_else(|| HuddleError::Codec("H.264 stream missing SPS NAL unit".into()))?;
    let pps = pps.ok_or_else(|| HuddleError::Codec("H.264 stream missing PPS NAL unit".into()))?;
    if sample_sizes.is_empty() {
        return Err(HuddleError::Codec(
            "H.264 stream contains no video samples".into(),
        ));
    }
    if sync_samples.is_empty() {
        sync_samples.push(1);
    }

    let sample_delta = match timing {
        VideoTiming::FixedSampleDelta(delta) => delta,
        VideoTiming::ElapsedMs(elapsed_ms) => {
            let count = u64::try_from(sample_sizes.len().max(1)).map_err(|_| {
                HuddleError::Codec("H.264 video sample count exceeds u64 limit".into())
            })?;
            // Exact ticks per frame at 90 kHz: 30 fps = 3_000 ticks, 4 fps = 22_500 ticks.
            let ticks_per_ms = u64::from(timescale) / 1_000;
            let clamped =
                ((elapsed_ms.max(250).saturating_mul(ticks_per_ms)) / count).clamp(3_000, 22_500);
            u32::try_from(clamped).map_err(|_| {
                HuddleError::Codec("H.264 video sample delta exceeds u32 MP4 limit".into())
            })?
        }
    };

    let mut ftyp_body = Vec::new();
    ftyp_body.extend_from_slice(b"isom");
    ftyp_body.extend_from_slice(&0x0000_0200u32.to_be_bytes());
    ftyp_body.extend_from_slice(b"isomiso2avc1mp41");
    let ftyp = mp4_box(b"ftyp", &ftyp_body)?;

    let video_chunk_offset = checked_u32_add(ftyp.len(), 8, "MP4 video chunk offset")?;
    let mut audio_chunk_offset = 0u32;
    let mut audio_sizes: Vec<u32> = Vec::new();
    if let Some(a) = audio.filter(|a| !a.frames.is_empty()) {
        let audio_base = ftyp.len().checked_add(8).ok_or_else(|| {
            HuddleError::Codec("MP4 audio chunk offset exceeds usize limit".into())
        })?;
        audio_chunk_offset =
            checked_u32_add(audio_base, mdat_payload.len(), "MP4 audio chunk offset")?;
        audio_sizes.reserve(a.frames.len());
        for frame in &a.frames {
            let frame_len = checked_u32(frame.len(), "AAC audio frame length")?;
            mdat_payload.extend_from_slice(frame);
            audio_sizes.push(frame_len);
        }
    }
    let mdat = mp4_box(b"mdat", &mdat_payload)?;
    let video_sample_count = checked_u32(sample_sizes.len(), "H.264 video sample count")?;
    let total_duration = video_sample_count.saturating_mul(sample_delta);
    let audio_duration_90k = if let Some(a) = audio.filter(|_| !audio_sizes.is_empty()) {
        let sr = u64::from(a.sample_rate.max(8_000));
        let audio_frame_count = u64::try_from(audio_sizes.len())
            .map_err(|_| HuddleError::Codec("AAC audio sample count exceeds u64 limit".into()))?;
        let samples = audio_frame_count.saturating_mul(1024);
        let ticks = (samples.saturating_mul(u64::from(timescale))) / sr;
        u32::try_from(ticks).unwrap_or(u32::MAX)
    } else {
        0
    };
    let movie_duration = total_duration.max(audio_duration_90k);

    let video_trak = build_video_mp4_trak(&VideoTrakParams {
        width,
        height,
        sps: &sps,
        pps: &pps,
        sample_sizes: &sample_sizes,
        sync_samples: &sync_samples,
        timescale,
        sample_delta,
        total_duration,
        chunk_offset: video_chunk_offset,
    })?;

    let has_audio = audio.is_some() && !audio_sizes.is_empty();
    let next_track_id: u32 = if has_audio { 3 } else { 2 };
    let mut mvhd_body = Vec::new();
    mvhd_body.extend_from_slice(&0u32.to_be_bytes());
    mvhd_body.extend_from_slice(&0u32.to_be_bytes());
    mvhd_body.extend_from_slice(&timescale.to_be_bytes());
    mvhd_body.extend_from_slice(&movie_duration.to_be_bytes());
    mvhd_body.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd_body.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd_body.extend_from_slice(&[0u8; 10]); // reserved
    for m in UNITY_MATRIX {
        mvhd_body.extend_from_slice(&m.to_be_bytes());
    }
    mvhd_body.extend_from_slice(&[0u8; 24]); // pre_defined
    mvhd_body.extend_from_slice(&next_track_id.to_be_bytes());
    let mvhd = mp4_full_box(b"mvhd", 0, 0, &mvhd_body)?;

    let mut moov_body = Vec::new();
    moov_body.extend_from_slice(&mvhd);
    moov_body.extend_from_slice(&video_trak);
    if has_audio && let Some(a) = audio {
        let audio_trak =
            build_aac_mp4_trak(a, &audio_sizes, audio_chunk_offset, audio_duration_90k)?;
        moov_body.extend_from_slice(&audio_trak);
    }
    let moov = mp4_box(b"moov", &moov_body)?;

    let out_len = ftyp
        .len()
        .checked_add(mdat.len())
        .and_then(|n| n.checked_add(moov.len()))
        .ok_or_else(|| HuddleError::Codec("MP4 output size exceeds usize limit".into()))?;
    let mut out = Vec::with_capacity(out_len);
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&mdat);
    out.extend_from_slice(&moov);
    Ok(out)
}

struct VideoTrakParams<'a> {
    width: u32,
    height: u32,
    sps: &'a [u8],
    pps: &'a [u8],
    sample_sizes: &'a [u32],
    sync_samples: &'a [u32],
    timescale: u32,
    sample_delta: u32,
    total_duration: u32,
    chunk_offset: u32,
}

fn build_video_mp4_trak(p: &VideoTrakParams<'_>) -> Result<Vec<u8>> {
    let sps_len = u16::try_from(p.sps.len())
        .map_err(|_| HuddleError::Codec("H.264 SPS NAL unit exceeds u16 MP4 limit".into()))?;
    let pps_len = u16::try_from(p.pps.len())
        .map_err(|_| HuddleError::Codec("H.264 PPS NAL unit exceeds u16 MP4 limit".into()))?;
    let width_u16 = u16::try_from(p.width)
        .map_err(|_| HuddleError::Codec("video width exceeds u16 MP4 limit".into()))?;
    let height_u16 = u16::try_from(p.height)
        .map_err(|_| HuddleError::Codec("video height exceeds u16 MP4 limit".into()))?;

    let profile_idc = *p.sps.get(1).unwrap_or(&66);
    let profile_compat = *p.sps.get(2).unwrap_or(&0);
    let level_idc = *p.sps.get(3).unwrap_or(&31);
    let mut avcc_body = vec![1, profile_idc, profile_compat, level_idc, 0xFF, 0xE1];
    avcc_body.extend_from_slice(&sps_len.to_be_bytes());
    avcc_body.extend_from_slice(p.sps);
    avcc_body.push(1);
    avcc_body.extend_from_slice(&pps_len.to_be_bytes());
    avcc_body.extend_from_slice(p.pps);
    let avcc = mp4_box(b"avcC", &avcc_body)?;

    let mut avc1_body = Vec::new();
    avc1_body.extend_from_slice(&[0u8; 6]);
    avc1_body.extend_from_slice(&1u16.to_be_bytes());
    avc1_body.extend_from_slice(&[0u8; 16]);
    avc1_body.extend_from_slice(&width_u16.to_be_bytes());
    avc1_body.extend_from_slice(&height_u16.to_be_bytes());
    avc1_body.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    avc1_body.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    avc1_body.extend_from_slice(&0u32.to_be_bytes());
    avc1_body.extend_from_slice(&1u16.to_be_bytes());
    avc1_body.extend_from_slice(&[0u8; 32]);
    avc1_body.extend_from_slice(&0x0018u16.to_be_bytes());
    avc1_body.extend_from_slice(&(-1i16).to_be_bytes());
    avc1_body.extend_from_slice(&avcc);

    build_mp4_trak(&TrakSpec {
        track_id: 1,
        movie_duration: p.total_duration,
        alternate_group: 0,
        volume: 0,
        width: width_u16,
        height: height_u16,
        media_timescale: p.timescale,
        media_duration: p.total_duration,
        handler_type: b"vide",
        handler_name: b"VideoHandler\0",
        media_header: mp4_full_box(b"vmhd", 0, 1, &[0u8; 8])?,
        sample_entry: mp4_box(b"avc1", &avc1_body)?,
        sample_sizes: p.sample_sizes,
        sample_delta: p.sample_delta,
        chunk_offset: p.chunk_offset,
        sync_samples: Some(p.sync_samples),
    })
}

fn build_aac_mp4_trak(
    audio: &AacAudioTrack,
    sample_sizes: &[u32],
    chunk_offset: u32,
    movie_duration: u32,
) -> Result<Vec<u8>> {
    let audio_timescale = audio.sample_rate.max(8_000);
    let sample_delta = 1024u32;
    let audio_sample_count = checked_u32(sample_sizes.len(), "AAC audio sample count")?;
    let audio_duration = audio_sample_count.saturating_mul(sample_delta);

    let asc = audio.audio_specific_config;
    let dec_spec = vec![0x05, 0x02, asc[0], asc[1]];
    let dec_cfg_len = u8::try_from(13 + dec_spec.len())
        .map_err(|_| HuddleError::Codec("AAC DecoderConfigDescriptor exceeds u8 limit".into()))?;
    let mut dec_cfg = vec![0x04, dec_cfg_len, 0x40, 0x15, 0x00, 0x00, 0x00];
    dec_cfg.extend_from_slice(&128_000u32.to_be_bytes());
    dec_cfg.extend_from_slice(&96_000u32.to_be_bytes());
    dec_cfg.extend_from_slice(&dec_spec);
    let sl_cfg = [0x06u8, 0x01, 0x02];
    let es_desc_len = u8::try_from(3 + dec_cfg.len() + sl_cfg.len())
        .map_err(|_| HuddleError::Codec("AAC ES_Descriptor exceeds u8 limit".into()))?;
    let mut es_desc = vec![0x03, es_desc_len, 0x00, 0x02, 0x00];
    es_desc.extend_from_slice(&dec_cfg);
    es_desc.extend_from_slice(&sl_cfg);
    let esds = mp4_full_box(b"esds", 0, 0, &es_desc)?;

    let mut mp4a_body = Vec::new();
    mp4a_body.extend_from_slice(&[0u8; 6]);
    mp4a_body.extend_from_slice(&1u16.to_be_bytes());
    mp4a_body.extend_from_slice(&[0u8; 8]);
    mp4a_body.extend_from_slice(&audio.channels.to_be_bytes());
    mp4a_body.extend_from_slice(&16u16.to_be_bytes());
    mp4a_body.extend_from_slice(&0u32.to_be_bytes());
    mp4a_body.extend_from_slice(&(audio_timescale.min(u32::from(u16::MAX)) << 16).to_be_bytes());
    mp4a_body.extend_from_slice(&esds);

    build_mp4_trak(&TrakSpec {
        track_id: 2,
        movie_duration,
        alternate_group: 1,
        volume: 0x0100,
        width: 0,
        height: 0,
        media_timescale: audio_timescale,
        media_duration: audio_duration,
        handler_type: b"soun",
        handler_name: b"SoundHandler\0",
        media_header: mp4_full_box(b"smhd", 0, 0, &[0u8; 4])?,
        sample_entry: mp4_box(b"mp4a", &mp4a_body)?,
        sample_sizes,
        sample_delta,
        chunk_offset,
        sync_samples: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BoxSlice<'a> {
        fourcc: [u8; 4],
        payload: &'a [u8],
    }

    fn parse_boxes(mut data: &[u8]) -> Vec<BoxSlice<'_>> {
        let mut out = Vec::new();
        while data.len() >= 8 {
            let size = u32::from_be_bytes(data[0..4].try_into().expect("4-byte box size")) as usize;
            assert!(size >= 8 && size <= data.len(), "valid MP4 box size");
            let fourcc: [u8; 4] = data[4..8].try_into().expect("4-byte fourcc");
            out.push(BoxSlice {
                fourcc,
                payload: &data[8..size],
            });
            data = &data[size..];
        }
        assert!(data.is_empty(), "trailing unparsed MP4 bytes");
        out
    }

    fn find_box<'a>(boxes: &'a [BoxSlice<'a>], fourcc: &[u8; 4]) -> &'a BoxSlice<'a> {
        boxes
            .iter()
            .find(|b| &b.fourcc == fourcc)
            .expect("expected MP4 box present")
    }

    fn read_u32_be(data: &[u8], offset: usize) -> u32 {
        u32::from_be_bytes(
            data[offset..offset + 4]
                .try_into()
                .expect("4-byte u32 field"),
        )
    }

    #[test]
    fn mux_h264_aac_mp4_clamps_high_sample_rate_and_high_fps() {
        let frame = vec![
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, // SPS
            0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, // PPS
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, // IDR slice
        ];
        let audio = AacAudioTrack {
            sample_rate: 96_000,
            channels: 2,
            audio_specific_config: [0x10, 0x10],
            frames: vec![vec![0xAA, 0xBB, 0xCC]],
        };
        // High fps (> 90_000) must not produce 0 sample_delta, and 96 kHz must not wrap u16 in mp4a.
        let mp4 = mux_h264_aac_mp4(320, 240, 120_000, &[frame], Some(&audio)).expect("mux");
        assert_eq!(&mp4[4..8], b"ftyp");
        let mp4a_pos = mp4
            .windows(4)
            .position(|w| w == b"mp4a")
            .expect("mp4a box present");
        let samplerate_fixed = u32::from_be_bytes(
            mp4[mp4a_pos + 28..mp4a_pos + 32]
                .try_into()
                .expect("4 bytes"),
        );
        assert_eq!(samplerate_fixed >> 16, u32::from(u16::MAX));
    }

    #[test]
    fn mux_h264_aac_mp4_with_duration_ignores_stripped_nals_and_empty_frames() {
        let sps_only = vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E];
        let pps_only = vec![0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80];
        let aud_only = vec![0, 0, 0, 1, 0x09, 0xF0];
        let idr = vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00];
        let p_slice = vec![0, 0, 0, 1, 0x41, 0x9A, 0x22, 0x00];

        // 6 stripped/empty frames + 30 actual video frames (1 IDR + 29 P-frames) over 3_000 ms.
        // Expected filtered sample count = 30, sample_delta = (3_000 * 90) / 30 = 9_000 ticks,
        // video duration = 270_000 ticks (exact 3.000 s, no shrinkage/drift).
        let mut frames = vec![sps_only, pps_only, aud_only.clone(), Vec::new(), idr];
        frames.push(aud_only);
        frames.push(Vec::new());
        frames.extend(std::iter::repeat_n(p_slice, 29));
        assert_eq!(frames.len(), 36);

        let mp4 = mux_h264_aac_mp4_with_duration(320, 240, 3_000, &frames, None)
            .expect("duration mux with stripped frames must succeed");

        let top = parse_boxes(&mp4);
        let moov = parse_boxes(find_box(&top, b"moov").payload);
        let mvhd = find_box(&moov, b"mvhd").payload;
        assert_eq!(read_u32_be(mvhd, 12), 90_000);
        assert_eq!(read_u32_be(mvhd, 16), 270_000);

        let video_trak = parse_boxes(find_box(&moov, b"trak").payload);
        let tkhd = find_box(&video_trak, b"tkhd").payload;
        assert_eq!(read_u32_be(tkhd, 20), 270_000);

        let mdia = parse_boxes(find_box(&video_trak, b"mdia").payload);
        let mdhd = find_box(&mdia, b"mdhd").payload;
        assert_eq!(read_u32_be(mdhd, 12), 90_000);
        assert_eq!(read_u32_be(mdhd, 16), 270_000);

        let minf = parse_boxes(find_box(&mdia, b"minf").payload);
        let stbl = parse_boxes(find_box(&minf, b"stbl").payload);
        let stts = find_box(&stbl, b"stts").payload;
        assert_eq!(read_u32_be(stts, 4), 1);
        assert_eq!(read_u32_be(stts, 8), 30);
        assert_eq!(read_u32_be(stts, 12), 9_000);

        let stss = find_box(&stbl, b"stss").payload;
        assert_eq!(read_u32_be(stss, 4), 1);
        assert_eq!(read_u32_be(stss, 8), 1);

        // With matching ~3.008 s audio (141 frames @ 48 kHz = 270_720 ticks), video track
        // stays aligned at 270_000 ticks (no drift) while mvhd takes max(video, audio).
        let audio = AacAudioTrack {
            sample_rate: 48_000,
            channels: 1,
            audio_specific_config: [0x11, 0x88],
            frames: vec![vec![0xAA, 0xBB]; 141],
        };
        let av_mp4 = mux_h264_aac_mp4_with_duration(320, 240, 3_000, &frames, Some(&audio))
            .expect("av duration mux must succeed");
        let av_top = parse_boxes(&av_mp4);
        let av_moov = parse_boxes(find_box(&av_top, b"moov").payload);
        let av_mvhd = find_box(&av_moov, b"mvhd").payload;
        assert_eq!(read_u32_be(av_mvhd, 16), 270_720);

        let av_traks: Vec<_> = av_moov.iter().filter(|b| &b.fourcc == b"trak").collect();
        assert_eq!(av_traks.len(), 2);
        let av_video_trak = parse_boxes(av_traks[0].payload);
        assert_eq!(
            read_u32_be(find_box(&av_video_trak, b"tkhd").payload, 20),
            270_000
        );
        let av_video_mdia = parse_boxes(find_box(&av_video_trak, b"mdia").payload);
        assert_eq!(
            read_u32_be(find_box(&av_video_mdia, b"mdhd").payload, 16),
            270_000
        );
    }

    #[test]
    fn mux_h264_aac_mp4_with_duration_rejects_empty_and_non_video_only_frames() {
        let sps_only = vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E];
        let pps_only = vec![0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80];
        let aud_only = vec![0, 0, 0, 1, 0x09, 0xF0];

        let cases: Vec<Vec<Vec<u8>>> = vec![
            Vec::new(),
            vec![Vec::new(), Vec::new()],
            vec![sps_only.clone()],
            vec![sps_only.clone(), pps_only.clone()],
            vec![sps_only, pps_only, aud_only, Vec::new()],
        ];

        for frames in &cases {
            for elapsed_ms in [0_u64, 3_000_u64] {
                let err = mux_h264_aac_mp4_with_duration(320, 240, elapsed_ms, frames, None)
                    .expect_err("non-video-only stream must fail cleanly");
                assert!(matches!(err, HuddleError::Codec(_)));
            }
            let err = mux_h264_aac_mp4(320, 240, 30, frames, None)
                .expect_err("fixed-fps mux must reject non-video-only stream");
            assert!(matches!(err, HuddleError::Codec(_)));
        }
    }

    #[test]
    fn checked_mp4_integer_bounds_reject_overflow() {
        let max_u32 = usize::try_from(u32::MAX).expect("u32 fits in usize");
        assert!(matches!(
            checked_u32_add(max_u32, 1, "chunk offset"),
            Err(HuddleError::Codec(_))
        ));
        assert!(matches!(
            checked_u32_add(usize::MAX, 1, "box size"),
            Err(HuddleError::Codec(_))
        ));
        #[cfg(target_pointer_width = "64")]
        assert!(matches!(
            checked_u32(max_u32 + 1, "sample length"),
            Err(HuddleError::Codec(_))
        ));

        let valid_frame = vec![
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, // SPS
            0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, // PPS
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, // IDR
        ];
        assert!(matches!(
            mux_h264_mp4(
                u32::from(u16::MAX) + 1,
                240,
                30,
                std::slice::from_ref(&valid_frame)
            ),
            Err(HuddleError::Codec(_))
        ));

        let mut oversized_sps = vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E];
        oversized_sps.resize(4 + usize::from(u16::MAX) + 1, 0x11);
        let frames_with_huge_sps = vec![oversized_sps, valid_frame];
        assert!(matches!(
            mux_h264_mp4(320, 240, 30, &frames_with_huge_sps),
            Err(HuddleError::Codec(_))
        ));
    }
}
