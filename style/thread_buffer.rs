/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Large buffers that a thread keeps from one style traversal to the next.

use std::cell::Cell;
use std::ops::{Deref, DerefMut};
use std::thread::LocalKey;

/// The place where a thread keeps its buffer while nothing uses it.
pub type UnusedBuffer<T> = Cell<Option<Box<T>>>;

/// A buffer taken from the current thread.
///
/// Dropping it gives the buffer to the thread that drops it, which frees the
/// buffer when it ends. The user must leave the buffer empty.
pub struct ThreadBuffer<T: 'static> {
    /// Only `None` while this is dropped.
    buffer: Option<Box<T>>,
    unused: &'static LocalKey<UnusedBuffer<T>>,
}

impl<T: Default> ThreadBuffer<T> {
    /// Takes the unused buffer of this thread, or allocates one.
    pub fn take(unused: &'static LocalKey<UnusedBuffer<T>>) -> Self {
        let kept = unused.try_with(Cell::take).ok().flatten();

        Self {
            buffer: Some(kept.unwrap_or_default()),
            unused,
        }
    }
}

impl<T> Deref for ThreadBuffer<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        self.buffer.as_deref().unwrap()
    }
}

impl<T> DerefMut for ThreadBuffer<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        self.buffer.as_deref_mut().unwrap()
    }
}

impl<T> Drop for ThreadBuffer<T> {
    fn drop(&mut self) {
        let buffer = self.buffer.take();

        // A thread that is ending may have no place for it any more.
        let _ = self.unused.try_with(|unused| unused.set(buffer));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static LIVE: AtomicUsize = AtomicUsize::new(0);

    struct Counted(u8);

    impl Default for Counted {
        fn default() -> Self {
            LIVE.fetch_add(1, Ordering::SeqCst);
            Self(0)
        }
    }

    impl Drop for Counted {
        fn drop(&mut self) {
            LIVE.fetch_sub(1, Ordering::SeqCst);
        }
    }

    thread_local!(static UNUSED: UnusedBuffer<Counted> = const { Cell::new(None) });

    #[test]
    fn a_thread_reuses_its_buffer_and_frees_it_at_its_end() {
        std::thread::spawn(|| {
            let mut first = ThreadBuffer::take(&UNUSED);
            first.0 = 7;
            drop(first);

            let second = ThreadBuffer::take(&UNUSED);
            let nested = ThreadBuffer::take(&UNUSED);
            assert_eq!((second.0, nested.0), (7, 0));
            assert_eq!(LIVE.load(Ordering::SeqCst), 2);
        })
        .join()
        .unwrap();

        assert_eq!(LIVE.load(Ordering::SeqCst), 0);
    }
}
