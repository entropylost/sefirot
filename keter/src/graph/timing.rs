use std::ptr;

use cuda_device_sys::*;
use parking_lot::Mutex;

use crate::prelude::*;

struct Event(CUevent);
// SAFETY: CUDA events can be used from any thread.
unsafe impl Send for Event {}

/// Events which are not in use. All of them belong to the context of `DEVICE`.
static POOL: Mutex<Vec<Event>> = Mutex::new(Vec::new());

// TODO: It should be possible to do this without blocking, I think?

/// Runs the commands in order, returning how long each took in milliseconds.
///
/// This records an event between each pair of commands and only waits at the end, so that the
/// stream stays busy and the times do not include launching commands from the host.
pub(super) fn execute_timed(commands: Vec<Command<'static, 'static>>) -> Vec<f32> {
    let stream = DEVICE.default_stream().native_handle() as CUstream;
    let mut context = DEVICE.native_handle() as CUcontext;
    let count = commands.len() + 1;

    let mut pool = POOL.lock();
    // SAFETY: The context and stream come from `DEVICE`, which is never dropped, and the events
    // are only read after waiting for the stream.
    unsafe {
        check(cuCtxPushCurrent_v2(context));
        while pool.len() < count {
            let mut event: CUevent = ptr::null_mut();
            check(cuEventCreate(&mut event, 0));
            pool.push(Event(event));
        }
        let events = &pool[..count];

        let scope = DEVICE.default_stream().scope();
        check(cuEventRecord(events[0].0, stream));
        for (command, end) in commands.into_iter().zip(&events[1..]) {
            scope.submit([command]);
            check(cuEventRecord(end.0, stream));
        }
        // Waits for the stream and for host callbacks, which finish downloads. This has to be done
        // even if there are no commands, as earlier ones might still be running.
        scope.synchronize();

        let times = events
            .windows(2)
            .map(|event| {
                let mut time = 0.0;
                check(cuEventElapsedTime_v2(&mut time, event[0].0, event[1].0));
                time
            })
            .collect();
        check(cuCtxPopCurrent_v2(&mut context));
        times
    }
}

#[track_caller]
fn check(result: CUresult) {
    assert!(
        result == cudaError_enum_CUDA_SUCCESS,
        "CUDA call failed: {result:?}"
    );
}
