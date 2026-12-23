//! Slice methods that the minimum supported Rust version does not have.
//!
//! The nanoaudio crates share them. They are not part of the public API.
//!
//! Published nanoaudio crates import this module. Keep it in every later 0.1 release of
//! `nanoaudio-core`, also after the MSRV reaches Rust 1.88.

use core::slice;

/// Same as `<[T]>::as_chunks`, which is stable since Rust 1.88.
#[inline(always)]
pub fn as_chunks<T, const N: usize>(values: &[T]) -> (&[[T; N]], &[T]) {
    const { assert!(N != 0, "the chunk length must not be zero") };

    let count = values.len() / N;
    let (head, tail) = values.split_at(count * N);
    // SAFETY: `head` holds `count * N` values, and `[T; N]` has the layout of `N` consecutive values of `T`.
    let chunks = unsafe { slice::from_raw_parts(head.as_ptr().cast::<[T; N]>(), count) };

    (chunks, tail)
}

/// Same as `<[T]>::as_chunks_mut`, which is stable since Rust 1.88.
#[inline(always)]
pub fn as_chunks_mut<T, const N: usize>(values: &mut [T]) -> (&mut [[T; N]], &mut [T]) {
    const { assert!(N != 0, "the chunk length must not be zero") };

    let count = values.len() / N;
    let (head, tail) = values.split_at_mut(count * N);
    // SAFETY: `head` holds `count * N` values, and `[T; N]` has the layout of `N` consecutive values of `T`.
    // The borrow of `head` is exclusive, and `chunks` takes it over.
    let chunks = unsafe { slice::from_raw_parts_mut(head.as_mut_ptr().cast::<[T; N]>(), count) };

    (chunks, tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_chunks_and_tail() {
        let mut values = [1u8, 2, 3, 4, 5];

        assert_eq!(
            as_chunks::<_, 2>(&values),
            (&[[1, 2], [3, 4]][..], &[5][..])
        );

        let (chunks, tail) = as_chunks_mut::<_, 2>(&mut values);
        chunks[1][0] = 6;
        tail[0] = 7;

        assert_eq!(values, [1, 2, 6, 4, 7]);
    }

    #[test]
    fn keeps_a_short_slice_as_tail() {
        assert_eq!(as_chunks::<_, 4>(&[1u8, 2]), (&[][..], &[1, 2][..]));
    }
}
