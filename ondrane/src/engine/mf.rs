//! Windows hardware decoding: H.264 and HEVC through the Media Foundation
//! decoders driven by a Direct3D 11 device (DXVA on the graphics card).
//! Registered in front of the software decoders; it declines streams the
//! card cannot take and hands over to software when it fails mid-stream, so
//! a file never becomes undecodable.

use std::collections::VecDeque;
use std::sync::{Arc, Once};

use filmcraft_codecs::hw::{self, NalCodec, NalStreamInfo};
use filmcraft_codecs::{CodecError, DecodedFrame, VideoDecoder};
use filmcraft_frame::{Chroma, PixelData, VideoFrame};
use filmcraft_isobmff::SampleEntry;
use filmcraft_time::Tick;
use windows::core::{Interface, GUID};
use windows::Win32::Foundation::{E_FAIL, E_NOTIMPL};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

type Result<T> = std::result::Result<T, CodecError>;

fn err(e: windows::core::Error) -> CodecError {
    CodecError::Decode(format!("Media Foundation: {e}"))
}

/// Put the Media Foundation decoders in front of the software ones.
pub fn register() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        filmcraft_codecs::register_video_decoder(factory);
        hw::set_hw_backend("Media Foundation");
    });
}

fn factory(e: &SampleEntry) -> Option<filmcraft_codecs::Result<Box<dyn VideoDecoder>>> {
    let info = NalStreamInfo::from_entry(e)?.ok()?;
    if !hw::hardware_decoding() {
        return None;
    }
    let supported = info.chroma_format_idc == 1
        && info.bit_depth_luma == info.bit_depth_chroma
        && match info.codec {
            NalCodec::H264 => info.bit_depth_luma == 8 && !info.interlaced,
            NalCodec::Hevc => matches!(info.bit_depth_luma, 8 | 10),
        };
    if !supported {
        hw::note_hw_declined();
        return None;
    }
    match MfDecoder::new(e.clone(), info) {
        Ok(d) => {
            hw::note_hw_session();
            Some(Ok(Box::new(d)))
        }
        Err(e) => {
            eprintln!("hardware decoding unavailable: {e}");
            hw::note_hw_declined();
            None
        }
    }
}

fn com_init() {
    thread_local!(static INIT: () = unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    });
    INIT.with(|_| {});
    static STARTUP: Once = Once::new();
    STARTUP.call_once(|| unsafe {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
    });
}

struct Mft {
    mft: IMFTransform,
    /// Kept alive while the decoder uses it.
    _manager: IMFDXGIDeviceManager,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// CPU-readable copy of the decoded pictures.
    staging: Option<(ID3D11Texture2D, D3D11_TEXTURE2D_DESC)>,
    /// Output picture: format, allocated size, visible size.
    p010: bool,
    coded: (u32, u32),
    provides_samples: bool,
    out_size: u32,
}

// SAFETY: the transform and device manager live in the multithreaded
// apartment (the D3D11 device is made multithread-protected) and are used by
// one thread at a time through `&mut self`.
unsafe impl Send for Mft {}

/// A Media Foundation H.264 / HEVC decoder on the graphics card.
pub struct MfDecoder {
    entry: SampleEntry,
    info: NalStreamInfo,
    mft: Option<Mft>,
    /// Software decoder taken over after a failure.
    software: Option<Box<dyn VideoDecoder>>,
    /// Parameter sets go in front of the next sample (start, reset).
    need_headers: bool,
    out: VecDeque<DecodedFrame>,
}

impl MfDecoder {
    pub fn new(entry: SampleEntry, info: NalStreamInfo) -> Result<Self> {
        com_init();
        let mft = unsafe { Mft::new(&info) }.map_err(err)?;
        Ok(Self {
            entry,
            info,
            mft: Some(mft),
            software: None,
            need_headers: true,
            out: VecDeque::new(),
        })
    }

    /// Length-prefixed sample to Annex B (start codes), parameter sets first
    /// when needed.
    fn annex_b(&mut self, sample: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(sample.len() + 64);
        if self.need_headers {
            self.need_headers = false;
            for ps in &self.info.parameter_sets {
                v.extend_from_slice(&[0, 0, 0, 1]);
                v.extend_from_slice(ps);
            }
        }
        for nal in self.info.nals(sample) {
            v.extend_from_slice(&[0, 0, 0, 1]);
            v.extend_from_slice(nal);
        }
        v
    }

    fn software_after(&mut self, why: &str) -> Result<&mut Box<dyn VideoDecoder>> {
        if self.software.is_none() {
            eprintln!("hardware decoding stopped ({why}): continuing in software");
            hw::note_hw_fallback();
            self.mft = None;
            self.software = Some(filmcraft_codecs::software_video_decoder(&self.entry)?);
        }
        self.software
            .as_mut()
            .ok_or_else(|| CodecError::Decode("no decoder".into()))
    }

    fn picture(&self, pts: i64, planes: Planes) -> DecodedFrame {
        let (x, y, w, h) = self.info.crop;
        let data = match planes {
            Planes::Nv12 { y: yp, uv, pitch } => {
                let mut yy = Vec::with_capacity((w * h) as usize);
                for row in y..y + h {
                    let at = row as usize * pitch + x as usize;
                    yy.extend_from_slice(&yp[at..at + w as usize]);
                }
                let (cw, ch) = (w.div_ceil(2) as usize, h.div_ceil(2) as usize);
                let mut u = Vec::with_capacity(cw * ch);
                let mut v = Vec::with_capacity(cw * ch);
                for row in 0..ch {
                    let at = (y as usize / 2 + row) * pitch + (x as usize / 2) * 2;
                    let line = &uv[at..at + 2 * cw];
                    u.extend(line.iter().step_by(2));
                    v.extend(line.iter().skip(1).step_by(2));
                }
                PixelData::Yuv8 {
                    planes: [Arc::new(yy), Arc::new(u), Arc::new(v)],
                    chroma: Chroma::C420,
                    alpha: None,
                }
            }
            Planes::P010 { y: yp, uv, pitch } => {
                let px = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]) >> 6;
                let mut yy = Vec::with_capacity((w * h) as usize);
                for row in y..y + h {
                    let at = row as usize * pitch + x as usize * 2;
                    yy.extend((0..w as usize).map(|i| px(&yp, at + 2 * i)));
                }
                let (cw, ch) = (w.div_ceil(2) as usize, h.div_ceil(2) as usize);
                let mut u = Vec::with_capacity(cw * ch);
                let mut v = Vec::with_capacity(cw * ch);
                for row in 0..ch {
                    let at = (y as usize / 2 + row) * pitch + (x as usize / 2) * 4;
                    for c in 0..cw {
                        u.push(px(&uv, at + 4 * c));
                        v.push(px(&uv, at + 4 * c + 2));
                    }
                }
                PixelData::Yuv16 {
                    planes: [Arc::new(yy), Arc::new(u), Arc::new(v)],
                    chroma: Chroma::C420,
                    bits: 10,
                    alpha: None,
                }
            }
        };
        DecodedFrame {
            pts,
            frame: VideoFrame {
                width: w,
                height: h,
                data,
                color: self.info.color,
                par: self.info.par,
                pts: Tick::default(),
            },
            draft: false,
        }
    }

    /// Collect every picture the transform has ready.
    fn drain(&mut self) -> windows::core::Result<()> {
        loop {
            let Some(m) = self.mft.as_mut() else {
                return Ok(());
            };
            match unsafe { m.output() } {
                Ok(Some((pts, planes))) => {
                    let f = self.picture(pts, planes);
                    hw::note_hw_frames(1);
                    self.out.push_back(f);
                }
                Ok(None) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }
}

enum Planes {
    Nv12 {
        y: Vec<u8>,
        uv: Vec<u8>,
        pitch: usize,
    },
    P010 {
        y: Vec<u8>,
        uv: Vec<u8>,
        pitch: usize,
    },
}

impl Mft {
    unsafe fn new(info: &NalStreamInfo) -> windows::core::Result<Self> {
        unsafe {
            // the graphics card
            let mut device: Option<ID3D11Device> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )?;
            let device = device.ok_or_else(|| windows::core::Error::from_hresult(E_FAIL))?;
            if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            let mut token = 0u32;
            let mut manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(|| windows::core::Error::from_hresult(E_FAIL))?;
            manager.ResetDevice(&device, token)?;

            // the decoder, on that device
            let (clsid, subtype) = match info.codec {
                NalCodec::H264 => (CLSID_MSH264DecoderMFT, MFVideoFormat_H264),
                NalCodec::Hevc => (CLSID_MSH265DecoderMFT, MFVideoFormat_HEVC),
            };
            let mft: IMFTransform = CoCreateInstance(&clsid, None, CLSCTX_INPROC_SERVER)?;
            let attrs = mft.GetAttributes()?;
            if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                return Err(windows::core::Error::from_hresult(E_NOTIMPL));
            }
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)?;

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            input.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
            let (w, h) = info.coded;
            input.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(w) << 32) | u64::from(h))?;
            input.SetUINT32(
                &MF_MT_INTERLACE_MODE,
                MFVideoInterlace_MixedInterlaceOrProgressive.0 as u32,
            )?;
            mft.SetInputType(0, &input, 0)?;
            let mut m = Self {
                mft,
                _manager: manager,
                context: device.GetImmediateContext()?,
                device,
                staging: None,
                p010: info.bit_depth_luma > 8,
                coded: info.coded,
                provides_samples: true,
                out_size: 0,
            };
            m.set_output()?;
            m.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            m.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(m)
        }
    }

    /// Choose NV12 (8-bit) or P010 (10-bit) output.
    unsafe fn set_output(&mut self) -> windows::core::Result<()> {
        unsafe {
            let want: GUID = if self.p010 {
                MFVideoFormat_P010
            } else {
                MFVideoFormat_NV12
            };
            let mut i = 0;
            loop {
                let t = self.mft.GetOutputAvailableType(0, i)?;
                if t.GetGUID(&MF_MT_SUBTYPE)? == want {
                    self.mft.SetOutputType(0, &t, 0)?;
                    if let Ok(size) = t.GetUINT64(&MF_MT_FRAME_SIZE) {
                        self.coded = ((size >> 32) as u32, size as u32);
                    }
                    break;
                }
                i += 1;
            }
            let si = self.mft.GetOutputStreamInfo(0)?;
            self.provides_samples = si.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32
                != 0;
            self.out_size = si.cbSize;
            Ok(())
        }
    }

    unsafe fn input(&mut self, data: &[u8], pts: i64) -> windows::core::Result<bool> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(data.len() as u32)?;
            let mut ptr = std::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts)?;
            match self.mft.ProcessInput(0, &sample, 0) {
                Ok(()) => Ok(true),
                Err(e) if e.code() == MF_E_NOTACCEPTING => Ok(false),
                Err(e) => Err(e),
            }
        }
    }

    /// One decoded picture, if ready.
    unsafe fn output(&mut self) -> windows::core::Result<Option<(i64, Planes)>> {
        unsafe {
            let mut bufs = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                ..Default::default()
            }];
            let buf = &mut bufs[0];
            if !self.provides_samples {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(self.out_size.max(1))?)?;
                buf.pSample = std::mem::ManuallyDrop::new(Some(sample));
            }
            let mut status = 0u32;
            let r = self.mft.ProcessOutput(0, &mut bufs, &mut status);
            let buf = &mut bufs[0];
            let sample = std::mem::ManuallyDrop::take(&mut buf.pSample);
            let _events = std::mem::ManuallyDrop::take(&mut buf.pEvents);
            match r {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.set_output()?;
                    return self.output();
                }
                Err(e) => return Err(e),
            }
            let Some(sample) = sample else {
                return Ok(None);
            };
            let pts = sample.GetSampleTime().unwrap_or(0);
            let planes = match self.read_texture(&sample) {
                Ok(p) => p,
                Err(_) => self.read_buffer(&sample)?,
            };
            let (y, uv, pitch) = planes;
            Ok(Some((
                pts,
                if self.p010 {
                    Planes::P010 { y, uv, pitch }
                } else {
                    Planes::Nv12 { y, uv, pitch }
                },
            )))
        }
    }

    /// Copy the decoded texture to a CPU-readable one and read its planes
    /// (much faster than locking the media buffer).
    unsafe fn read_texture(
        &mut self,
        sample: &IMFSample,
    ) -> windows::core::Result<(Vec<u8>, Vec<u8>, usize)> {
        unsafe {
            let dxgi: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
            let mut raw = std::ptr::null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)?;
            let tex = ID3D11Texture2D::from_raw(raw);
            let index = dxgi.GetSubresourceIndex()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            tex.GetDesc(&mut desc);
            let fits = self.staging.as_ref().is_some_and(|(_, d)| {
                d.Width == desc.Width && d.Height == desc.Height && d.Format == desc.Format
            });
            if !fits {
                let sd = D3D11_TEXTURE2D_DESC {
                    Width: desc.Width,
                    Height: desc.Height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: desc.Format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging = None;
                self.device.CreateTexture2D(&sd, None, Some(&mut staging))?;
                let staging = staging.ok_or_else(|| windows::core::Error::from_hresult(E_FAIL))?;
                self.staging = Some((staging, sd));
            }
            let Some((staging, sd)) = self.staging.as_ref() else {
                return Err(windows::core::Error::from_hresult(E_FAIL));
            };
            self.context
                .CopySubresourceRegion(staging, 0, 0, 0, 0, &tex, index, None);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let pitch = mapped.RowPitch as usize;
            let rows = sd.Height as usize;
            let all = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * rows * 3 / 2);
            let (y, uv) = all.split_at(pitch * rows);
            let out = (y.to_vec(), uv.to_vec(), pitch);
            self.context.Unmap(staging, 0);
            Ok(out)
        }
    }

    /// Read the planes through the media buffer (system-memory samples).
    unsafe fn read_buffer(
        &self,
        sample: &IMFSample,
    ) -> windows::core::Result<(Vec<u8>, Vec<u8>, usize)> {
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            let bpp = if self.p010 { 2 } else { 1 };
            if let Ok(b2) = buffer.cast::<IMF2DBuffer2>() {
                let mut line0 = std::ptr::null_mut();
                let mut pitch = 0i32;
                let mut start = std::ptr::null_mut();
                let mut len = 0u32;
                b2.Lock2DSize(
                    MF2DBuffer_LockFlags_Read,
                    &mut line0,
                    &mut pitch,
                    &mut start,
                    &mut len,
                )?;
                let pitch_u = pitch.unsigned_abs() as usize;
                // rows of the luma plane as allocated (may exceed the picture)
                let rows = (len as usize * 2 / 3) / pitch_u.max(1);
                let all = std::slice::from_raw_parts(line0 as *const u8, len as usize);
                let split = (rows * pitch_u).min(all.len());
                let p = (all[..split].to_vec(), all[split..].to_vec(), pitch_u);
                b2.Unlock2D()?;
                Ok(p)
            } else {
                let mut ptr = std::ptr::null_mut();
                let mut len = 0u32;
                buffer.Lock(&mut ptr, None, Some(&mut len))?;
                let all = std::slice::from_raw_parts(ptr as *const u8, len as usize);
                let pitch = self.coded.0 as usize * bpp;
                let split = (pitch * self.coded.1 as usize).min(all.len());
                let p = (all[..split].to_vec(), all[split..].to_vec(), pitch);
                buffer.Unlock()?;
                Ok(p)
            }
        }
    }
}

impl VideoDecoder for MfDecoder {
    fn decode(&mut self, sample: &[u8], pts: i64) -> filmcraft_codecs::Result<Vec<DecodedFrame>> {
        if let Some(sw) = self.software.as_mut() {
            return sw.decode(sample, pts);
        }
        com_init();
        let data = self.annex_b(sample);
        let mut fed = false;
        for _ in 0..8 {
            let r = match self.mft.as_mut() {
                Some(m) => unsafe { m.input(&data, pts) },
                None => break,
            };
            match r {
                Ok(true) => {
                    fed = true;
                    break;
                }
                // pictures are waiting: take them, then try again
                Ok(false) => {
                    if let Err(e) = self.drain() {
                        return self.software_after(&e.to_string())?.decode(sample, pts);
                    }
                }
                Err(e) => return self.software_after(&e.to_string())?.decode(sample, pts),
            }
        }
        if !fed {
            return self
                .software_after("the decoder takes no input")?
                .decode(sample, pts);
        }
        if let Err(e) = self.drain() {
            return self.software_after(&e.to_string())?.decode(sample, pts);
        }
        Ok(self.out.drain(..).collect())
    }

    fn flush(&mut self) -> Vec<DecodedFrame> {
        if let Some(sw) = self.software.as_mut() {
            return sw.flush();
        }
        if let Some(m) = self.mft.as_mut() {
            unsafe {
                let _ = m.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
            }
        }
        let _ = self.drain();
        self.out.drain(..).collect()
    }

    fn reset(&mut self) {
        if let Some(sw) = self.software.as_mut() {
            return sw.reset();
        }
        if let Some(m) = self.mft.as_mut() {
            unsafe {
                let _ = m.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
        }
        self.out.clear();
        self.need_headers = true;
    }

    fn name(&self) -> &str {
        if self.software.is_some() {
            "software (after Media Foundation)"
        } else {
            "Media Foundation"
        }
    }

    fn is_random_access(&self, sample: &[u8]) -> Option<bool> {
        self.info.is_random_access(sample)
    }

    fn is_disposable(&self, sample: &[u8]) -> bool {
        self.info.is_disposable(sample)
    }
}

#[cfg(test)]
mod tests {
    use filmcraft_media::{FrameRequest, SharedReader};
    use std::sync::Arc;

    /// Pictures decoded on the graphics card match the software decoder's.
    #[test]
    fn matches_software() {
        let Some(dir) = std::env::var_os("ONDRANE_TEST_MEDIA") else {
            return;
        };
        super::register();
        for name in ["h264_aac.mp4", "h264_ac3.mkv", "hevc10_eac3.mkv"] {
            let path = std::path::Path::new(&dir).join(name);
            if !path.is_file() {
                continue;
            }
            let open = |hw: bool| {
                filmcraft_codecs::hw::set_hardware_decoding(hw);
                let reader: SharedReader =
                    Arc::new(filmcraft_media::reader::FileReader::open(&path).unwrap());
                filmcraft_media::reader::open_reader(
                    name,
                    reader,
                    &filmcraft_codecs::reader_openers(),
                    &filmcraft_codecs::openers(),
                )
                .unwrap()
            };
            let before = filmcraft_codecs::hw::hw_stats();
            // decoders are made on first use, with the switch as it is then
            let frames = |src: &filmcraft_media::SharedSource| {
                let fr = src.info().video.as_ref().unwrap().frame_rate;
                [0, 1, 2, 10, 30, 31, 5]
                    .map(|i| src.video_frame(FrameRequest::full(fr.tick_of(i))).unwrap())
            };
            let hard = frames(&open(true));
            let soft = frames(&open(false));
            let mut worst = 0.0f64;
            for (a, b) in hard.iter().zip(&soft) {
                assert_eq!((a.width, a.height), (b.width, b.height), "{name}");
                let (a, b) = (a.to_rgba8(), b.to_rgba8());
                let diff = a
                    .iter()
                    .zip(&b)
                    .map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs() as u64)
                    .sum::<u64>() as f64
                    / a.len() as f64;
                worst = worst.max(diff);
            }
            let after = filmcraft_codecs::hw::hw_stats();
            eprintln!(
                "{name}: {} pictures on the graphics card, {} declined, {} fallbacks, worst mean difference {worst:.2}",
                after.frames - before.frames,
                after.declined - before.declined,
                after.fallbacks - before.fallbacks
            );
            assert!(worst < 3.0, "{name}: mean difference {worst}");
        }
    }
}

#[cfg(test)]
mod bench {
    use filmcraft_media::{FrameRequest, SharedReader};
    use std::sync::Arc;
    use std::time::Instant;

    /// Pictures per second, graphics card against processor (`long.mp4`).
    #[test]
    #[ignore = "benchmark: needs ONDRANE_TEST_MEDIA with long.mp4"]
    fn speed() {
        let dir = std::env::var_os("ONDRANE_TEST_MEDIA").unwrap();
        let path = std::path::Path::new(&dir).join("long.mp4");
        super::register();
        for hw in [true, false] {
            filmcraft_codecs::hw::set_hardware_decoding(hw);
            let reader: SharedReader =
                Arc::new(filmcraft_media::reader::FileReader::open(&path).unwrap());
            let src = filmcraft_media::reader::open_reader(
                "long.mp4",
                reader,
                &filmcraft_codecs::reader_openers(),
                &filmcraft_codecs::openers(),
            )
            .unwrap();
            let fr = src.info().video.as_ref().unwrap().frame_rate;
            let t = Instant::now();
            for i in 0..300 {
                let f = src.video_frame(FrameRequest::full(fr.tick_of(i))).unwrap();
                std::hint::black_box(f.to_rgba8());
            }
            let fps = 300.0 / t.elapsed().as_secs_f64();
            eprintln!("hardware {hw}: {fps:.0} pictures/s with RGBA conversion");
        }
    }
}
