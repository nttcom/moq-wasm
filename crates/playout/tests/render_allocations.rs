//! `render_audio` runs on the device's audio thread, so it must not touch the heap.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use playout::{AudioChunk, CaptureTime, LivePlayout, LocalTime};

thread_local! {
    static RENDERING: Cell<bool> = const { Cell::new(false) };
    static HEAP_CALLS: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

fn count() {
    if RENDERING.get() {
        HEAP_CALLS.set(HEAP_CALLS.get() + 1);
    }
}

// SAFETY: every call goes to `System` unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        count();
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn rendering_through_sound_and_silence_neither_allocates_nor_frees() {
    // Arrange
    let mut playout = LivePlayout::default();
    let mut out = [0.0f32; 480];

    // Act: 30 s of sound with a silent mark now and then
    for step in 0..3_000i64 {
        let t = 1_000_000_000 + step * 10_000;
        if step % 2 == 0 {
            let index = step / 2;
            let chunk = if index % 40 == 30 {
                AudioChunk::silent(48_000, 1, 960)
            } else {
                AudioChunk::new(vec![0.5; 960], 48_000, 1)
            };
            playout.push_audio(
                CaptureTime::from_micros(t),
                chunk,
                LocalTime::from_micros(t),
            );
        }
        RENDERING.set(true);
        playout.render_audio(&mut out, LocalTime::from_micros(t));
        RENDERING.set(false);
    }

    // Assert
    assert_eq!(HEAP_CALLS.get(), 0);
}
