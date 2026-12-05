//! Process setup for Rust binaries on 32-bit legacy Windows (Win9x / NT 4.0).

use std::alloc::{GlobalAlloc, Layout, System};
use std::ptr;

/// Allocator for 32-bit Windows versions with a four-byte-aligned process heap.
#[derive(Debug)]
pub struct LegacyWindowsAllocator;

// On 32-bit Windows, requesting at least 16-byte alignment forces `System` to
// use its explicitly aligned allocation path, even for ordinary Rust types.
const MIN_ALIGNMENT: usize = 16;

/// Restore the masked floating-point exception mode expected by 32-bit Rust code.
pub fn mask_legacy_float_exceptions() {
    let mut control = 0u16;
    // SAFETY: `fnstcw` writes only the provided two-byte control word. The
    // x87 is present on the i586 target.
    unsafe {
        std::arch::asm!(
            "fnstcw word ptr [{control}]",
            control = in(reg) &mut control,
            options(nostack, preserves_flags),
        );
    }
    control |= 0x003f;
    // SAFETY: We mask only x87 exceptions, preserving precision and rounding.
    // Clear pending exceptions before loading the adjusted control word.
    unsafe {
        std::arch::asm!(
            "fnclex",
            "fldcw word ptr [{control}]",
            control = in(reg) &control,
            options(nostack, preserves_flags, readonly),
        );
    }
}

// SAFETY: Allocation and deallocation pass the same adjusted layout to
// `System`. The adjusted layout preserves size and supplies at least the
// caller's alignment. The default zeroing and reallocation use these methods.
unsafe impl GlobalAlloc for LegacyWindowsAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let Ok(layout) = layout.align_to(MIN_ALIGNMENT) else {
            return ptr::null_mut();
        };
        // SAFETY: `align_to` returned a valid, nonzero caller-supplied layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if let Ok(layout) = layout.align_to(MIN_ALIGNMENT) {
            // SAFETY: A successful call to `alloc` used this same adjusted layout.
            unsafe { System.dealloc(ptr, layout) };
        }
    }
}
