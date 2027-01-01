//! What a folder in memory really takes, measured: names, empty files and holes must not get around its limit.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};

use driftwatch_client::unstable::Memory;

struct Counting;
static TAKEN: AtomicUsize = AtomicUsize::new(0);

/// What an allocator needs for itself counts too: glibc has a header of 8 bytes, and rounds up to 16.
fn real(layout: Layout) -> usize {
    (layout.size() + 8).next_multiple_of(16)
}

// SAFETY: it only counts, and passes everything on.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        TAKEN.fetch_add(real(layout), Ordering::SeqCst);
        // SAFETY: the caller keeps the rules of `alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        TAKEN.fetch_sub(real(layout), Ordering::SeqCst);
        // SAFETY: the caller keeps the rules of `dealloc`.
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Adds one more thing to a folder.
type Fill = fn(&Memory, usize) -> io::Result<()>;

fn long(n: usize) -> String {
    format!("{}{n:09}", "x".repeat(246))
}

/// One test, since others would count too.
#[test]
fn it_takes_no_more_than_its_limit() {
    const LIMIT: u64 = 4 << 20;
    let fills: [(&str, Fill); 6] = [
        ("empty files", |m, n| m.write(long(n), b"")),
        // Maps with one entry take the most for it.
        ("folders with one file", |m, n| {
            m.write(format!("{}/{}", long(n), long(0)), b"")
        }),
        ("folders in each other", |m, n| {
            m.write(format!("{}{}", "d/".repeat(n + 1), long(0)), b"")
        }),
        ("files of one byte", |m, n| m.write(long(n), b"x")),
        ("files of 70,000 bytes", |m, n| {
            m.write(long(n), &[1; 70_000])
        }),
        ("read functions", |m, n| {
            m.source(long(n), 1 << 40, |_, _| Ok(0))
        }),
    ];
    for (what, fill) in fills {
        let before = TAKEN.load(Ordering::SeqCst);
        let memory = Memory::new(LIMIT);
        let mut n = 0;
        while fill(&memory, n).is_ok() {
            n += 1;
        }
        let taken = (TAKEN.load(Ordering::SeqCst) - before) as u64;
        println!("{what}: {n}, {taken} bytes, counted {}", memory.used());
        assert!(memory.used() > LIMIT - (80 << 10), "{what}: not full");
        assert!(taken <= LIMIT, "{what}: {taken} bytes");
        drop(memory);
        // What this test has printed is stored too.
        let left = TAKEN.load(Ordering::SeqCst) - before;
        assert!(left < 4096, "{what}: {left} bytes are left");
    }
}
