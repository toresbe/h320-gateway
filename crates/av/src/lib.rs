//! Just enough of FFmpeg's libavcodec and libswscale to transcode a video
//! call: decode H.261, H.264 or VP8 to pictures, scale them, encode them.
//!
//! Everything unsafe in the transcoder lives here and in `shim.c`, a small C
//! layer compiled against the installed libav headers, which spares us
//! generated bindings that must match the FFmpeg release.
//!
//! Pictures are I420 (4:2:0 planar) in one tightly packed buffer: `w * h`
//! octets of luma, then a quarter of that for each chroma plane.

use std::ffi::{c_char, c_int};
use std::fmt;
use std::ptr::{null, null_mut, NonNull};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H261 = 0,
    H264 = 1,
    Vp8 = 2,
}

/// An error from libav, with its own description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

mod ffi {
    use super::{c_char, c_int};

    #[repr(C)]
    pub struct Dec {
        _private: [u8; 0],
    }
    #[repr(C)]
    pub struct Enc {
        _private: [u8; 0],
    }

    extern "C" {
        pub fn h320av_error(err: c_int, buf: *mut c_char, len: usize);
        pub fn h320av_quiet();
        pub fn h320av_dec_new(
            codec: c_int,
            extra: *const u8,
            extra_len: c_int,
            out: *mut *mut Dec,
        ) -> c_int;
        pub fn h320av_dec_free(d: *mut Dec);
        pub fn h320av_dec_decode(
            d: *mut Dec,
            data: *const u8,
            len: c_int,
            damaged: *mut c_int,
        ) -> c_int;
        pub fn h320av_dec_size(d: *const Dec, w: *mut c_int, h: *mut c_int);
        pub fn h320av_dec_picture(d: *mut Dec, w: c_int, h: c_int, dst: *mut u8) -> c_int;
        pub fn h320av_enc_new(
            codec: c_int,
            w: c_int,
            h: c_int,
            fps: c_int,
            bitrate: c_int,
            gop: c_int,
            max_nal: c_int,
            out: *mut *mut Enc,
        ) -> c_int;
        pub fn h320av_enc_free(e: *mut Enc);
        pub fn h320av_enc_send(
            e: *mut Enc,
            i420: *const u8,
            pts: i64,
            duration: i64,
            intra: c_int,
        ) -> c_int;
        pub fn h320av_enc_receive(
            e: *mut Enc,
            data: *mut *const u8,
            len: *mut c_int,
            intra: *mut c_int,
        ) -> c_int;
    }
}

fn check(r: c_int) -> Result<c_int, Error> {
    if r >= 0 {
        return Ok(r);
    }
    let mut buf = [0 as c_char; 128];
    // SAFETY: av_strerror writes at most `len` octets, terminated.
    let text = unsafe {
        ffi::h320av_error(r, buf.as_mut_ptr(), buf.len());
        std::ffi::CStr::from_ptr(buf.as_ptr())
    };
    Err(Error(text.to_string_lossy().into_owned()))
}

fn int(n: usize) -> Result<c_int, Error> {
    c_int::try_from(n).map_err(|_| Error(format!("{n} is too big")))
}

/// Octets of a `w` by `h` I420 picture. Both must be even.
pub fn picture_len(w: u32, h: u32) -> usize {
    assert!(
        w > 0 && h > 0 && w % 2 == 0 && h % 2 == 0,
        "odd picture size"
    );
    w as usize * h as usize * 3 / 2
}

/// What came out of [`Decoder::decode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decoded {
    /// Pictures that came out, usually one. The last is kept.
    pub pictures: usize,
    /// One had errors the decoder covered up.
    pub damaged: bool,
}

/// A video decoder that keeps the last picture it decoded.
pub struct Decoder(NonNull<ffi::Dec>);

// SAFETY: a codec context may move between threads as long as only one uses
// it at a time, which `&mut self` ensures.
unsafe impl Send for Decoder {}

impl Decoder {
    /// `extra` is codec setup data from outside the stream: for H.264,
    /// parameter sets with Annex B start codes.
    pub fn new(codec: Codec, extra: &[u8]) -> Result<Self, Error> {
        let mut d = null_mut();
        let len = int(extra.len())?;
        // SAFETY: `extra` is read during the call only. `d` is set on
        // success.
        unsafe {
            ffi::h320av_quiet();
            check(ffi::h320av_dec_new(
                codec as c_int,
                extra.as_ptr(),
                len,
                &mut d,
            ))?;
        }
        Ok(Decoder(NonNull::new(d).expect("set on success")))
    }

    /// Decodes one coded picture.
    pub fn decode(&mut self, data: &[u8]) -> Result<Decoded, Error> {
        if data.is_empty() {
            // libav would take this for the end of the stream.
            return Ok(Decoded {
                pictures: 0,
                damaged: false,
            });
        }
        let len = int(data.len())?;
        let mut damaged = 0;
        // SAFETY: the shim copies `len` octets out of `data`.
        let n = check(unsafe {
            ffi::h320av_dec_decode(self.0.as_ptr(), data.as_ptr(), len, &mut damaged)
        })?;
        Ok(Decoded {
            pictures: n as usize,
            damaged: damaged != 0,
        })
    }

    /// Size of the last picture, once there is one.
    pub fn size(&self) -> Option<(u32, u32)> {
        let (mut w, mut h) = (0, 0);
        // SAFETY: plain reads and two out parameters.
        unsafe { ffi::h320av_dec_size(self.0.as_ptr(), &mut w, &mut h) };
        (w > 0 && h > 0).then_some((w as u32, h as u32))
    }

    /// The last picture scaled to fit `w` by `h` (both even), centred on
    /// black. Fails if there is none yet.
    pub fn picture(&mut self, w: u32, h: u32) -> Result<Vec<u8>, Error> {
        let mut out = vec![0; picture_len(w, h)];
        // SAFETY: the shim fills exactly a w by h I420 picture, which is
        // what `out` holds.
        check(unsafe {
            ffi::h320av_dec_picture(self.0.as_ptr(), w as c_int, h as c_int, out.as_mut_ptr())
        })?;
        Ok(out)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: made by h320av_dec_new, freed once.
        unsafe { ffi::h320av_dec_free(self.0.as_ptr()) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderConfig {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    /// Pictures a second, for rate control.
    pub fps: u32,
    /// Bits a second, on average and at most over any one second.
    pub bitrate: u32,
    /// Pictures from one intra picture to the next.
    pub gop: u32,
    /// H.264 only: cut pictures into NAL units of at most this many octets
    /// (0 for one per picture).
    pub max_nal: u32,
}

/// One coded picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coded {
    pub data: Vec<u8>,
    pub intra: bool,
}

/// A video encoder tuned for low delay: every picture handed in comes out
/// at once.
pub struct Encoder {
    ptr: NonNull<ffi::Enc>,
    cfg: EncoderConfig,
}

// SAFETY: as for `Decoder`.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(cfg: EncoderConfig) -> Result<Self, Error> {
        picture_len(cfg.width, cfg.height);
        let n = |v: u32| int(v as usize);
        let mut e = null_mut();
        // SAFETY: plain values; `e` is set on success.
        unsafe {
            ffi::h320av_quiet();
            check(ffi::h320av_enc_new(
                cfg.codec as c_int,
                n(cfg.width)?,
                n(cfg.height)?,
                n(cfg.fps)?,
                n(cfg.bitrate)?,
                n(cfg.gop)?,
                n(cfg.max_nal)?,
                &mut e,
            ))?;
        }
        Ok(Encoder {
            ptr: NonNull::new(e).expect("set on success"),
            cfg,
        })
    }

    pub fn config(&self) -> &EncoderConfig {
        &self.cfg
    }

    /// Encodes one picture of the configured size. `pts` must grow; it
    /// counts pictures for H.261, and 1/90000 s for the others. With
    /// `intra` the picture is coded without reference to earlier ones.
    pub fn encode(&mut self, picture: &[u8], pts: i64, intra: bool) -> Result<Vec<Coded>, Error> {
        assert_eq!(
            picture.len(),
            picture_len(self.cfg.width, self.cfg.height),
            "wrong picture size"
        );
        let duration = match self.cfg.codec {
            Codec::H261 => 1,
            _ => i64::from(90_000 / self.cfg.fps.max(1)),
        };
        let mut out = Vec::new();
        // SAFETY: `picture` has the size the shim copies. Coded data is
        // valid until the next receive, and copied before that.
        unsafe {
            let e = self.ptr.as_ptr();
            check(ffi::h320av_enc_send(
                e,
                picture.as_ptr(),
                pts,
                duration,
                c_int::from(intra),
            ))?;
            let (mut data, mut len, mut key) = (null(), 0, 0);
            while check(ffi::h320av_enc_receive(e, &mut data, &mut len, &mut key))? > 0 {
                if len > 0 {
                    out.push(Coded {
                        data: std::slice::from_raw_parts(data, len as usize).to_vec(),
                        intra: key != 0,
                    });
                }
            }
        }
        Ok(out)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: made by h320av_enc_new, freed once.
        unsafe { ffi::h320av_enc_free(self.ptr.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bright block that moves over a gradient.
    fn picture(w: u32, h: u32, n: u32) -> Vec<u8> {
        let mut p = vec![128; picture_len(w, h)];
        for y in 0..h {
            for x in 0..w {
                let block = x.abs_diff(20 + 4 * n) < 16 && y.abs_diff(h / 2) < 16;
                p[(y * w + x) as usize] = if block { 230 } else { 40 + (x * 100 / w) as u8 };
            }
        }
        p
    }

    /// Mean absolute difference in luma.
    fn luma_error(a: &[u8], b: &[u8]) -> f64 {
        let n = a.len() * 2 / 3;
        let sum: u64 = (0..n).map(|i| u64::from(a[i].abs_diff(b[i]))).sum();
        sum as f64 / n as f64
    }

    #[test]
    fn every_codec_round_trips_without_delay() {
        for codec in [Codec::H261, Codec::H264, Codec::Vp8] {
            let (w, h) = (352, 288);
            let mut enc = Encoder::new(EncoderConfig {
                codec,
                width: w,
                height: h,
                fps: 10,
                bitrate: 384_000,
                gop: 100,
                max_nal: 0,
            })
            .unwrap();
            let mut dec = Decoder::new(codec, &[]).unwrap();
            assert_eq!(dec.size(), None);
            assert!(dec.picture(w, h).is_err());
            for n in 0..20u32 {
                let p = picture(w, h, n);
                let step = if codec == Codec::H261 { 1 } else { 9000 };
                let coded = enc.encode(&p, i64::from(n) * step, n == 12).unwrap();
                assert_eq!(coded.len(), 1, "{codec:?} held picture {n} back");
                assert_eq!(coded[0].intra, n == 0 || n == 12, "{codec:?} {n}");
                let d = dec.decode(&coded[0].data).unwrap();
                assert_eq!((d.pictures, d.damaged), (1, false), "{codec:?} {n}");
                assert_eq!(dec.size(), Some((w, h)));
                let e = luma_error(&dec.picture(w, h).unwrap(), &p);
                assert!(e < 6.0, "{codec:?} picture {n} is off by {e}");
            }
        }
    }

    #[test]
    fn scaling_keeps_the_shape() {
        // 320x180 into CIF: 352x198 with black bars above and below.
        let mut enc = Encoder::new(EncoderConfig {
            codec: Codec::H264,
            width: 320,
            height: 180,
            fps: 10,
            bitrate: 1_000_000,
            gop: 10,
            max_nal: 0,
        })
        .unwrap();
        let white = [vec![200; 320 * 180], vec![128; 320 * 90]].concat();
        let coded = enc.encode(&white, 0, true).unwrap();
        let mut dec = Decoder::new(Codec::H264, &[]).unwrap();
        dec.decode(&coded[0].data).unwrap();
        let p = dec.picture(352, 288).unwrap();
        let luma = |x: usize, y: usize| p[y * 352 + x];
        assert_eq!((luma(176, 10), luma(176, 280)), (16, 16));
        for (x, y) in [(2, 144), (349, 144), (176, 60), (176, 230)] {
            assert!(luma(x, y).abs_diff(200) < 4, "({x},{y}) {}", luma(x, y));
        }
    }

    #[test]
    fn rubbish_is_an_error_or_nothing() {
        for codec in [Codec::H261, Codec::H264, Codec::Vp8] {
            let mut dec = Decoder::new(codec, &[]).unwrap();
            for len in [1usize, 7, 500] {
                let junk: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
                let _ = dec.decode(&junk);
            }
            assert!(dec.decode(&[]).is_ok());
        }
    }
}
