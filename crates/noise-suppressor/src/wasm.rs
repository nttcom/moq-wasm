//! The C ABI the browser SDK's `AudioWorklet` calls, without bindings: the
//! worklet instantiates the wasm once per channel, writes a render quantum at
//! `samples()`, calls `process(len)` and reads the denoised samples back from
//! the same place.

use std::sync::{LazyLock, Mutex, MutexGuard};

use crate::NoiseSuppressor;

/// The most samples one `process` call takes; a render quantum is 128.
const CAPACITY: usize = 4_096;

struct Channel {
    suppressor: NoiseSuppressor,
    samples: [f32; CAPACITY],
}

static CHANNEL: LazyLock<Mutex<Channel>> = LazyLock::new(|| {
    Mutex::new(Channel {
        suppressor: NoiseSuppressor::new(),
        samples: [0.0; CAPACITY],
    })
});

fn channel() -> MutexGuard<'static, Channel> {
    CHANNEL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Where the worklet writes the samples and reads them back. The address
/// stays the same for the instance's lifetime.
#[unsafe(no_mangle)]
pub extern "C" fn samples() -> *mut f32 {
    channel().samples.as_mut_ptr()
}

/// Replaces the first `len` samples at `samples()` with the denoised ones,
/// `NoiseSuppressor::LATENCY_SAMPLES` behind. A `len` over 4096 is cut to
/// 4096.
#[unsafe(no_mangle)]
pub extern "C" fn process(len: usize) {
    let Channel {
        suppressor,
        samples,
    } = &mut *channel();
    suppressor.process(&mut samples[..len.min(CAPACITY)]);
}
