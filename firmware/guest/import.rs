#![no_std]

mod panic;

#[link(wasm_import_module = "host")]
unsafe extern "C" {
    fn read_register(address: u32) -> u32;
}

// Admission must reject this module before the imported function can run.
#[unsafe(no_mangle)]
pub extern "C" fn request_register(address: u32) -> u32 {
    unsafe { read_register(address) }
}
