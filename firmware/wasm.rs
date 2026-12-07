//! One task-owned WAMR instance with a scalar-only guest interface.

use core::ffi::{CStr, c_char, c_int};
use core::marker::PhantomData;
use core::sync::atomic::{AtomicBool, Ordering};

const MAX_IMAGE_BYTES: usize = 8192;
static TAKEN: AtomicBool = AtomicBool::new(false);

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    State,
    Invalid,
    Imports,
    Start,
    Memory,
    Export,
    Signature,
    Budget,
    Bounds,
    Fuel,
    Trap,
}

fn status(code: c_int) -> Result<(), Error> {
    Err(match code {
        0 => return Ok(()),
        1 => Error::State,
        2 => Error::Invalid,
        3 => Error::Imports,
        4 => Error::Start,
        5 => Error::Memory,
        6 => Error::Export,
        7 => Error::Signature,
        8 => Error::Budget,
        9 => Error::Bounds,
        10 => Error::Fuel,
        _ => Error::Trap,
    })
}

unsafe extern "C" {
    fn hepha_wamr_init() -> c_int;
    fn hepha_wamr_destroy();
    fn hepha_wamr_load(bytes: *const u8, len: u32) -> c_int;
    fn hepha_wamr_close();
    fn hepha_wamr_call(
        name: *const c_char,
        args: *const u32,
        count: u32,
        fuel: u32,
        output: *mut u32,
    ) -> c_int;
}

pub struct Runtime {
    // The singleton and guest may only be used by their owning Rust task.
    task: PhantomData<*mut ()>,
}

impl Runtime {
    pub fn take() -> Result<Self, Error> {
        use cortex_m::peripheral::{SCB, scb::VectActive};

        if SCB::vect_active() != VectActive::ThreadMode
            || super::meldrt_wamr_stack_bottom() == 0
            || TAKEN.swap(true, Ordering::AcqRel)
        {
            return Err(Error::State);
        }
        if let Err(error) = status(unsafe { hepha_wamr_init() }) {
            TAKEN.store(false, Ordering::Release);
            return Err(error);
        }
        Ok(Self { task: PhantomData })
    }

    pub fn load(&mut self, bytes: &[u8]) -> Result<Guest<'_>, Error> {
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(Error::Invalid);
        }
        // The native bridge keeps its own copy of the bytes after this call.
        status(unsafe { hepha_wamr_load(bytes.as_ptr(), bytes.len() as u32) })?;
        Ok(Guest { _runtime: self })
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        unsafe { hepha_wamr_destroy() };
        TAKEN.store(false, Ordering::Release);
    }
}

pub struct Guest<'runtime> {
    _runtime: &'runtime mut Runtime,
}

impl Guest<'_> {
    /// Invoke an exported function with up to two i32 arguments and one i32 result.
    pub fn call(&mut self, name: &CStr, args: &[u32], fuel: u32) -> Result<u32, Error> {
        if args.len() > 2 {
            return Err(Error::Signature);
        }
        let mut value = 0;
        // All pointers remain valid for the call; the guest sees only the values.
        status(unsafe {
            hepha_wamr_call(name.as_ptr(), args.as_ptr(), args.len() as u32, fuel, &mut value)
        })?;
        Ok(value)
    }
}

impl Drop for Guest<'_> {
    fn drop(&mut self) {
        unsafe { hepha_wamr_close() };
    }
}
