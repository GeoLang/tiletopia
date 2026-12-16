use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};

const ALIGNMENT: usize = 16;

fn layout_with_size_header(size: usize) -> Layout {
    Layout::from_size_align(size + ALIGNMENT, ALIGNMENT)
        .expect("a C++ allocation within the address space")
}

#[unsafe(no_mangle)]
extern "C" fn _Znwm(size: usize) -> *mut u8 {
    // meshopt calls C++ operator new and delete, and wasm32-unknown-unknown has no C++ runtime
    let layout = layout_with_size_header(size);
    unsafe {
        let header = alloc(layout);
        if header.is_null() {
            handle_alloc_error(layout);
        }
        header.cast::<usize>().write(size);
        header.add(ALIGNMENT)
    }
}

#[unsafe(no_mangle)]
unsafe extern "C" fn _ZdlPv(pointer: *mut u8) {
    if pointer.is_null() {
        return;
    }
    unsafe {
        let header = pointer.sub(ALIGNMENT);
        dealloc(
            header,
            layout_with_size_header(header.cast::<usize>().read()),
        );
    }
}
