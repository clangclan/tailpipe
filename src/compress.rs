//! Adaptive compression (spec §5.2) with per-thread zstd contexts (spec §5.1).

use anyhow::{Context, Result, ensure};

/// Extensions whose content is already compressed (stage 1 bypass).
pub const INCOMPRESSIBLE_EXTS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "jpg", "jpeg", "webp", "heic", "png", "zip", "7z", "rar", "gz", "zst", "xz", "mp3",
    "flac", "aac", "woff2",
];

const PROBE_LEN: usize = 16 * 1024;
/// Stage 2: compressed probe must be below 15.2/16 of the sample (>= 5 % saving).
const PROBE_RATIO: f64 = 0.95;
/// Stage 3: keep the compressed block only if it is below 96 % of the raw size.
const KEEP_RATIO: f64 = 0.96;
/// Blocks smaller than this are sent raw (not worth a zstd frame).
const MIN_COMPRESS_LEN: usize = 256;

pub fn is_incompressible(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => {
            let ext = ext.to_ascii_lowercase();
            INCOMPRESSIBLE_EXTS.contains(&ext.as_str())
        }
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Stage 1: every byte of file data comes from an already-compressed format.
    BypassExtension,
    /// Stage 2: the 16 KiB probe did not compress by at least 5 %.
    BypassProbe,
    /// Stage 3: the full block did not compress by at least 4 %.
    BypassRatio,
    /// Too small to bother.
    BypassSmall,
    Compressed,
}

impl Decision {
    pub fn compressed(self) -> bool {
        self == Decision::Compressed
    }
}

pub struct Compressor {
    main: zstd::bulk::Compressor<'static>,
    probe: zstd::bulk::Compressor<'static>,
    out: Box<[u8]>,
    probe_out: Vec<u8>,
}

impl Compressor {
    pub fn new(level: i32, buf_len: usize) -> Result<Self> {
        Ok(Compressor {
            main: zstd::bulk::Compressor::new(level).context("create zstd compressor")?,
            probe: zstd::bulk::Compressor::new(1).context("create zstd probe compressor")?,
            out: crate::pool::new_buf(buf_len),
            probe_out: Vec::with_capacity(zstd::zstd_safe::compress_bound(PROBE_LEN)),
        })
    }

    /// Change the zstd level for the following blocks (adaptive zstd).
    pub fn set_level(&mut self, level: i32) -> Result<()> {
        self.main.set_compression_level(level).context("set zstd level")
    }

    /// Decide and (maybe) compress `buf[..raw_len]`. When compressed, `buf` is swapped with
    /// the internal output buffer and the compressed length is returned; otherwise `buf` is
    /// untouched and `raw_len` is returned.
    pub fn process(
        &mut self,
        buf: &mut Box<[u8]>,
        raw_len: usize,
        all_incompressible: bool,
    ) -> Result<(Decision, usize)> {
        if raw_len < MIN_COMPRESS_LEN {
            return Ok((Decision::BypassSmall, raw_len));
        }
        if all_incompressible {
            return Ok((Decision::BypassExtension, raw_len));
        }
        let sample = &buf[..raw_len.min(PROBE_LEN)];
        self.probe_out.clear();
        let n = self.probe.compress_to_buffer(sample, &mut self.probe_out).context("zstd probe")?;
        if n as f64 > sample.len() as f64 * PROBE_RATIO {
            return Ok((Decision::BypassProbe, raw_len));
        }
        let n = match self.main.compress_to_buffer(&buf[..raw_len], &mut *self.out) {
            Ok(n) => n,
            // Output larger than the buffer cannot happen (buffer = compress_bound), but if it
            // does the data is clearly incompressible.
            Err(_) => return Ok((Decision::BypassRatio, raw_len)),
        };
        if n as f64 >= raw_len as f64 * KEEP_RATIO {
            return Ok((Decision::BypassRatio, raw_len));
        }
        std::mem::swap(buf, &mut self.out);
        Ok((Decision::Compressed, n))
    }
}

pub struct Decompressor {
    d: zstd::bulk::Decompressor<'static>,
    out: Box<[u8]>,
}

impl Decompressor {
    pub fn new(buf_len: usize) -> Result<Self> {
        Ok(Decompressor { d: zstd::bulk::Decompressor::new()?, out: crate::pool::new_buf(buf_len) })
    }

    /// Decompress `buf[..payload_len]` into exactly `raw_len` bytes, swapping buffers.
    pub fn process(&mut self, buf: &mut Box<[u8]>, payload_len: usize, raw_len: usize) -> Result<()> {
        ensure!(raw_len <= self.out.len(), "raw length {raw_len} exceeds slab");
        let n = self.d.decompress_to_buffer(&buf[..payload_len], &mut self.out[..raw_len]).context("zstd decode")?;
        ensure!(n == raw_len, "decompressed {n} bytes, header says {raw_len}");
        std::mem::swap(buf, &mut self.out);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::{buf_len_for, new_buf};

    fn lcg_bytes(n: usize, seed: u64) -> Vec<u8> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (x >> 33) as u8
            })
            .collect()
    }

    #[test]
    fn extension_detection() {
        assert!(is_incompressible("a/b/movie.MKV"));
        assert!(is_incompressible("x.tar.gz"));
        assert!(!is_incompressible("notes.txt"));
        assert!(!is_incompressible("dir.mp4/file"));
        assert!(!is_incompressible(".png"));
    }

    #[test]
    fn compressible_roundtrip_and_random_bypass() {
        let slab = 1 << 20;
        let bl = buf_len_for(slab);
        let mut c = Compressor::new(1, bl).unwrap();
        let mut d = Decompressor::new(bl).unwrap();

        let text: Vec<u8> = b"fn main() { println!(\"hello\"); }\n".iter().cycle().take(slab).copied().collect();
        let mut buf = new_buf(bl);
        buf[..slab].copy_from_slice(&text);
        let (dec, n) = c.process(&mut buf, slab, false).unwrap();
        assert_eq!(dec, Decision::Compressed);
        assert!(n < slab / 10);
        d.process(&mut buf, n, slab).unwrap();
        assert_eq!(&buf[..slab], &text[..]);

        let rnd = lcg_bytes(slab, 42);
        buf[..slab].copy_from_slice(&rnd);
        let (dec, n) = c.process(&mut buf, slab, false).unwrap();
        assert_eq!(dec, Decision::BypassProbe);
        assert_eq!(n, slab);
        assert_eq!(&buf[..slab], &rnd[..]);

        let (dec, _) = c.process(&mut buf, slab, true).unwrap();
        assert_eq!(dec, Decision::BypassExtension);
    }

    #[test]
    fn set_level_changes_the_output_and_still_decodes() {
        let slab = 1 << 20;
        let bl = buf_len_for(slab);
        let text: Vec<u8> = (0..slab).map(|i| b"abcdefgh ijk lmnop 0123\n"[(i * i / 7) % 24]).collect();
        let mut c = Compressor::new(1, bl).unwrap();
        let mut d = Decompressor::new(bl).unwrap();
        let mut sizes = Vec::new();
        for level in [1, 9, 1] {
            c.set_level(level).unwrap();
            let mut buf = new_buf(bl);
            buf[..slab].copy_from_slice(&text);
            let (dec, n) = c.process(&mut buf, slab, false).unwrap();
            assert_eq!(dec, Decision::Compressed);
            d.process(&mut buf, n, slab).unwrap();
            assert_eq!(&buf[..slab], &text[..]);
            sizes.push(n);
        }
        assert!(sizes[1] < sizes[0], "level 9 should compress better: {sizes:?}");
        assert_eq!(sizes[0], sizes[2], "back at level 1: {sizes:?}");
    }

    #[test]
    fn corrupt_payload_is_rejected() {
        let bl = buf_len_for(1 << 16);
        let mut d = Decompressor::new(bl).unwrap();
        let mut buf = new_buf(bl);
        buf[..8].copy_from_slice(b"garbage!");
        assert!(d.process(&mut buf, 8, 100).is_err());
    }
}
