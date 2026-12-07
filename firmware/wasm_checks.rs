use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

use crate::wasm::{Error, Runtime};

pub const MODEL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/model.wasm"));
const IMPORT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/import.wasm"));
const COUNTER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/counter.wasm"));
const STARTUP_HOOK: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/startup-hook.wasm"));
// A module with one empty () -> () function designated as its start function.
const START_SECTION: &[u8] = &[
    0, b'a', b's', b'm', 1, 0, 0, 0, 1, 4, 1, 0x60, 0, 0, 3, 2, 1, 0,
    8, 1, 0, 10, 4, 1, 2, 0, 0x0b,
];

const SCRATCH: u32 = 65520;
const CHECK_FUEL: u32 = 64;
pub const FIRST_FUEL: u32 = 12000;
pub const REFINE_FUEL: u32 = 500000;
pub const PASSED: u32 = 0xfff;
const CANARY: u32 = 0x0e11a11e;
static HOST_CANARY: AtomicU32 = AtomicU32::new(CANARY);

pub fn run(runtime: &mut Runtime) -> u32 {
    let mut checks = 0;
    let mut record = |index, passed| {
        if passed {
            checks |= 1u32 << index;
        }
    };

    record(3, runtime.load(IMPORT).err() == Some(Error::Imports));
    record(8, runtime.load(START_SECTION).err() == Some(Error::Start)
        && runtime.load(STARTUP_HOOK).err() == Some(Error::Start));

    {
        let mut guest = runtime.load(MODEL).expect("load the inference guest");
        record(0, guest.call(c"classify", &[1], FIRST_FUEL) == Ok(unsafe { super::classify(1) }));
        record(1, guest.call(c"guest_store", &[SCRATCH, 0xa5], CHECK_FUEL) == Ok(0xa5)
            && guest.call(c"guest_load", &[SCRATCH], CHECK_FUEL) == Ok(0xa5));
        record(4, guest.call(c"guest_grow", &[1], CHECK_FUEL) == Ok(u32::MAX));
        record(2, guest.call(c"guest_store", &[65536, 0x7a], CHECK_FUEL) == Err(Error::Bounds)
            && HOST_CANARY.load(Relaxed) == CANARY);
        record(11, guest.call(c"guest_load", &[SCRATCH], CHECK_FUEL) == Err(Error::State));
    }
    {
        let mut guest = runtime.load(MODEL).expect("reload the inference guest");
        record(6, guest.call(c"guest_load", &[SCRATCH], CHECK_FUEL) == Ok(0));
        record(5, guest.call(c"guest_loop", &[u32::MAX], CHECK_FUEL) == Err(Error::Fuel));
    }
    {
        let mut guest = runtime.load(MODEL).expect("recover from the guest trap");
        record(7, guest.call(c"refine", &[2], REFINE_FUEL) == Ok(unsafe { super::refine(2) })
            && HOST_CANARY.load(Relaxed) == CANARY);
    }

    let counted = {
        let mut guest = runtime.load(COUNTER).expect("load the independent counter guest");
        record(10, guest.call(c"wide", &[1], CHECK_FUEL) == Err(Error::Signature)
            && guest.call(c"add", &[1], 0) == Err(Error::Budget));
        guest.call(c"add", &[7], CHECK_FUEL) == Ok(7)
            && guest.call(c"add", &[5], CHECK_FUEL) == Ok(12)
    };
    let mut guest = runtime.load(COUNTER).expect("reload the independent counter guest");
    record(9, counted && guest.call(c"add", &[0], CHECK_FUEL) == Ok(0));
    checks
}
