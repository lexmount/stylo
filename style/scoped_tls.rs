/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Stack-scoped thread-local storage for rayon thread pools.

#![allow(unsafe_code)]
#![deny(missing_docs)]

use crate::global_style_data::STYLO_MAX_THREADS;
use parking_lot::Mutex;
use servo_arc::Arc;
use std::cell::{Ref, RefCell, RefMut};
use std::ops::{Deref, DerefMut};
use std::thread::LocalKey;

/// One spare allocation per worker. A traversal can outlive its worker, and
/// ScopedTLS drops all worker contexts on the thread that owns the traversal.
pub(crate) type BufferSlot<T> = Arc<Mutex<Option<Box<T>>>>;

/// A traversal owns its buffer exclusively. Only handoff to and from the
/// original worker touches the slot. Callers clear traversal state before drop.
pub(crate) struct ScopedBuffer<T> {
    value: Option<Box<T>>,
    slot: BufferSlot<T>,
}

impl<T: Default + 'static> ScopedBuffer<T> {
    pub(crate) fn take(key: &'static LocalKey<BufferSlot<T>>) -> Self {
        // During TLS teardown use a private slot that dies with this buffer.
        let slot = key.try_with(Arc::clone).unwrap_or_default();
        let spare = slot.lock().take();
        Self {
            value: Some(spare.unwrap_or_default()),
            slot,
        }
    }
}

impl<T> Deref for ScopedBuffer<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.value.as_deref().unwrap()
    }
}

impl<T> DerefMut for ScopedBuffer<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.value.as_deref_mut().unwrap()
    }
}

impl<T> Drop for ScopedBuffer<T> {
    fn drop(&mut self) {
        let mut spare = self.slot.lock();
        // Nested traversals can return several buffers. Drop any excess
        // after releasing the lock.
        if spare.is_none() {
            *spare = self.value.take();
        }
    }
}

/// A scoped TLS set, that is alive during the `'scope` lifetime.
///
/// We use this on Servo to construct thread-local contexts, but clear them once
/// we're done with restyling.
///
/// Note that the cleanup is done on the thread that owns the scoped TLS, thus
/// the Send bound.
pub struct ScopedTLS<'scope, T: Send> {
    pool: Option<&'scope rayon::ThreadPool>,
    slots: [RefCell<Option<T>>; STYLO_MAX_THREADS],
}

/// The scoped TLS is `Sync` because no more than one worker thread can access a
/// given slot.
unsafe impl<'scope, T: Send> Sync for ScopedTLS<'scope, T> {}

impl<'scope, T: Send> ScopedTLS<'scope, T> {
    /// Create a new scoped TLS that will last as long as this rayon threadpool
    /// reference.
    pub fn new(pool: Option<&'scope rayon::ThreadPool>) -> Self {
        debug_assert!(pool.is_none_or(|p| p.current_num_threads() <= STYLO_MAX_THREADS));
        ScopedTLS {
            pool,
            slots: Default::default(),
        }
    }

    /// Returns the index corresponding to the calling thread in the thread pool.
    #[inline]
    pub fn current_thread_index(&self) -> usize {
        self.pool.map_or(0, |p| p.current_thread_index().unwrap())
    }

    /// Return an immutable reference to the `Option<T>` that this thread owns.
    pub fn borrow(&self) -> Ref<'_, Option<T>> {
        let idx = self.current_thread_index();
        self.slots[idx].borrow()
    }

    /// Return a mutable reference to the `Option<T>` that this thread owns.
    pub fn borrow_mut(&self) -> RefMut<'_, Option<T>> {
        let idx = self.current_thread_index();
        self.slots[idx].borrow_mut()
    }

    /// Ensure that the current data this thread owns is initialized, or
    /// initialize it using `f`.  We want ensure() to be fast and inline, and we
    /// want to inline the memmove that initializes the Option<T>.  But we don't
    /// want to inline space for the entire large T struct in our stack frame.
    /// That's why we hand `f` a mutable borrow to write to instead of just
    /// having it return a T.
    #[inline(always)]
    pub fn ensure<F: FnOnce(&mut Option<T>)>(&self, f: F) -> RefMut<'_, T> {
        let mut opt = self.borrow_mut();
        if opt.is_none() {
            f(opt.deref_mut());
        }

        RefMut::map(opt, |x| x.as_mut().unwrap())
    }

    /// Returns the slots. Safe because if we have a mut reference the tls can't be referenced by
    /// any other thread.
    pub fn slots(&mut self) -> &mut [RefCell<Option<T>>] {
        &mut self.slots
    }
}

#[cfg(test)]
mod tests {
    use super::{BufferSlot, ScopedBuffer};
    use std::sync::Arc;
    use std::thread;

    // A weak reference lets the test observe the lifetime of each allocation.
    thread_local!(static SLOT: BufferSlot<Arc<()>> = Default::default());

    #[test]
    fn nested_traversals_keep_only_one_spare_until_thread_exit() {
        let spare = thread::spawn(|| {
            let first = ScopedBuffer::take(&SLOT);
            let nested = ScopedBuffer::take(&SLOT);
            let spare = Arc::downgrade(&first);
            let excess = Arc::downgrade(&nested);
            drop(first);
            drop(nested);
            assert!(excess.upgrade().is_none());
            assert!(spare.upgrade().is_some());
            spare
        })
        .join()
        .unwrap();
        assert!(spare.upgrade().is_none());
    }

    #[test]
    fn a_remote_drop_returns_to_the_original_thread() {
        let buffer = ScopedBuffer::take(&SLOT);
        let identity = Arc::downgrade(&buffer);
        thread::spawn(move || drop(buffer)).join().unwrap();
        let reused = ScopedBuffer::take(&SLOT);
        assert!(Arc::ptr_eq(&reused, &identity.upgrade().unwrap()));
    }

    #[test]
    fn a_buffer_can_outlive_its_worker() {
        let buffer = thread::spawn(|| ScopedBuffer::take(&SLOT)).join().unwrap();
        let identity = Arc::downgrade(&buffer);
        drop(buffer);
        assert!(identity.upgrade().is_none());
    }
}
