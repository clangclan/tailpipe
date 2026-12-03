//! Solid-block internal records (spec §3.3).
//!
//! `RecordType(1) | FileID(4) | FileOffset(8) | DataLength(4) | RecordData`

use anyhow::{Result, ensure};

use crate::proto::{REC_HDR_LEN, rec};

/// Write a record header at `buf[pos..pos+17]`.
pub fn put_header(buf: &mut [u8], pos: usize, rtype: u8, fid: u32, offset: u64, data_len: u32) {
    let h = &mut buf[pos..pos + REC_HDR_LEN];
    h[0] = rtype;
    h[1..5].copy_from_slice(&fid.to_le_bytes());
    h[5..13].copy_from_slice(&offset.to_le_bytes());
    h[13..17].copy_from_slice(&data_len.to_le_bytes());
}

/// Append a complete small record (header + data) at `*pos`.
pub fn put_record(buf: &mut [u8], pos: &mut usize, rtype: u8, fid: u32, offset: u64, data: &[u8]) {
    put_header(buf, *pos, rtype, fid, offset, data.len() as u32);
    *pos += REC_HDR_LEN;
    buf[*pos..*pos + data.len()].copy_from_slice(data);
    *pos += data.len();
}

pub fn open_data(expected_size: u64, mtime_ns: i64) -> [u8; 16] {
    let mut d = [0u8; 16];
    d[..8].copy_from_slice(&expected_size.to_le_bytes());
    d[8..].copy_from_slice(&mtime_ns.to_le_bytes());
    d
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record<'a> {
    pub rtype: u8,
    pub fid: u32,
    pub offset: u64,
    pub data: &'a [u8],
}

pub struct RecordIter<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> RecordIter<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        RecordIter { buf, pos: 0 }
    }
}

impl<'a> Iterator for RecordIter<'a> {
    type Item = Result<Record<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.buf.len() {
            return None;
        }
        let r = (|| {
            ensure!(self.buf.len() - self.pos >= REC_HDR_LEN, "truncated record header");
            let h = &self.buf[self.pos..self.pos + REC_HDR_LEN];
            let rtype = h[0];
            ensure!((rec::FILE_OPEN..=rec::FILE_ABORT).contains(&rtype), "unknown record type 0x{rtype:02x}");
            let fid = u32::from_le_bytes(h[1..5].try_into().unwrap());
            let offset = u64::from_le_bytes(h[5..13].try_into().unwrap());
            let len = u32::from_le_bytes(h[13..17].try_into().unwrap()) as usize;
            let start = self.pos + REC_HDR_LEN;
            ensure!(self.buf.len() - start >= len, "record data overruns block");
            self.pos = start + len;
            Ok(Record { rtype, fid, offset, data: &self.buf[start..start + len] })
        })();
        if r.is_err() {
            self.pos = self.buf.len();
        }
        Some(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_and_parse() {
        let mut buf = vec![0u8; 256];
        let mut pos = 0;
        put_record(&mut buf, &mut pos, rec::FILE_OPEN, 7, 0, &open_data(5, 99));
        put_record(&mut buf, &mut pos, rec::FILE_CHUNK, 7, 0, b"hello");
        put_record(&mut buf, &mut pos, rec::FILE_COMMIT, 7, 5, &123u64.to_le_bytes());
        put_record(&mut buf, &mut pos, rec::DIR_CREATE, 8, 0, &[]);
        let recs: Vec<_> = RecordIter::new(&buf[..pos]).collect::<Result<_>>().unwrap();
        assert_eq!(recs.len(), 4);
        assert_eq!(recs[1], Record { rtype: rec::FILE_CHUNK, fid: 7, offset: 0, data: b"hello" });
        assert_eq!(recs[2].offset, 5);
        assert_eq!(recs[3].data.len(), 0);
        // A cut block must fail instead of reading past the end.
        let bad: Vec<_> = RecordIter::new(&buf[..pos - 1]).collect();
        assert!(bad.last().unwrap().is_err());
    }
}
