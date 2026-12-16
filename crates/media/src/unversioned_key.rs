//! What the index stores of [`crate::mpegts`] and [`crate::matroska`] know a source without a
//! [`ByteSource::content_version`] by.
//!
//! Fork-only (mOqOm/craft-libs `disccraft-*` branches, not part of storytold/craft-libs#2536 or
//! #2542): upstream uses the stores only for sources with a content version. Here a source without
//! one uses them too, as before content versions, so that an app whose readers cannot give a
//! version yet does not read a whole recording at every open. Such a source is known by its length,
//! its first and last 64 KiB and the spans read here; an edit that changes none of them and that
//! the check of a saved index against the file does not see is not seen.

use crate::source::ByteSource;

/// How many places between a file's start and its end are read.
const SAMPLES: u64 = 7;
/// How many bytes are read at each of them.
const SAMPLE_BYTES: u64 = 4096;
/// The first bytes of what [`stand_in`] gives: no content version a source gives is hashed with
/// them in the same place, and the keys made from it have a prefix of their own as well.
const TAG: &[u8] = b"craft-media: no content version";

/// What stands in for the content version of a source without one, `len` bytes long, in the key of
/// its index: [`TAG`], then [`SAMPLES`] spans of up to [`SAMPLE_BYTES`] spread evenly between its
/// start and its end (at 1/8, 2/8 … 7/8 of its length). `None` when one of them cannot be read: the
/// store is not used then.
pub(crate) fn stand_in<S: ByteSource + ?Sized>(src: &S, len: u64) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(TAG.len() + (SAMPLES * SAMPLE_BYTES) as usize);
    out.extend_from_slice(TAG);
    for k in 1..=SAMPLES {
        let at = u64::try_from(u128::from(len) * u128::from(k) / u128::from(SAMPLES + 1)).ok()?;
        let n = usize::try_from(SAMPLE_BYTES.min(len.saturating_sub(at))).ok()?;
        let start = out.len();
        out.resize(start + n, 0);
        src.read_at(at, out.get_mut(start..)?).ok()?;
    }
    Some(out)
}

/// The spans [`stand_in`] reads of a source `len` bytes long, as (offset, length).
#[cfg(test)]
pub(crate) fn sampled(len: u64) -> Vec<(u64, u64)> {
    (1..=SAMPLES)
        .map(|k| {
            let at = (u128::from(len) * u128::from(k) / u128::from(SAMPLES + 1)) as u64;
            (at, SAMPLE_BYTES.min(len - at))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stand_in_follows_the_sampled_spans_only() {
        let data: Vec<u8> = (0..1_000_000u32).map(|i| (i % 251) as u8).collect();
        let base = stand_in(&data[..], data.len() as u64).unwrap();
        assert!(base.starts_with(TAG));
        assert_eq!(base.len(), TAG.len() + 7 * 4096);
        let spans = sampled(data.len() as u64);
        let mut changed = data.clone();
        changed[spans[3].0 as usize + 10] ^= 1;
        assert_ne!(stand_in(&changed[..], data.len() as u64).unwrap(), base);
        // a byte between two spans
        let mut changed = data.clone();
        changed[(spans[3].0 + spans[3].1 + 10) as usize] ^= 1;
        assert_eq!(stand_in(&changed[..], data.len() as u64).unwrap(), base);
        // small and empty sources
        assert!(stand_in(&[1u8, 2, 3][..], 3).unwrap().starts_with(TAG));
        assert_eq!(stand_in(&[0u8; 0][..], 0).unwrap(), TAG);
        // a source shorter than it says
        assert!(stand_in(&data[..10], 1_000_000).is_none());
    }
}
