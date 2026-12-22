/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! An event loop for running without a windowing system.

use std::sync::{Arc, Condvar, Mutex};
use std::time;

use servo::EventLoopWaker;

/// The [`HeadlessEventLoop`] is used when running in headless mode. The event
/// loop just loops over a condvar to simulate a real windowing system event loop.
#[derive(Default)]
pub(crate) struct HeadlessEventLoop {
    guard: Arc<Mutex<bool>>,
    condvar: Condvar,
}

impl HeadlessEventLoop {
    /// Call `spin` whenever the event loop is woken up, until it returns `false`.
    pub(crate) fn run(&self, mut spin: impl FnMut() -> bool) {
        loop {
            self.sleep();
            if !spin() {
                break;
            }
        }
    }

    fn sleep(&self) {
        // To avoid sleeping when we should be processing events, do two things:
        // * before sleeping, check whether our signalling flag has been set
        // * wait on a condition variable with a maximum timeout, to allow
        //   being woken up by any signals that occur while sleeping.
        // The flag is cleared before spinning, so that a wake-up that arrives while
        // spinning makes the next sleep return at once instead of being lost.
        let mut guard = self.guard.lock().unwrap();
        if !*guard {
            guard = self
                .condvar
                .wait_timeout(guard, time::Duration::from_millis(5))
                .unwrap()
                .0;
        }
        *guard = false;
    }
}

#[derive(Clone)]
pub(crate) struct HeadlessEventLoopWaker(pub(crate) Arc<HeadlessEventLoop>);

impl EventLoopWaker for HeadlessEventLoopWaker {
    fn wake(&self) {
        // Set the signalling flag and notify the condition variable.
        // This ensures that any sleep operation is interrupted,
        // and any non-sleeping operation will have a change to check
        // the flag before going to sleep.
        let mut flag = self.0.guard.lock().unwrap();
        *flag = true;
        self.0.condvar.notify_all();
    }

    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }
}
