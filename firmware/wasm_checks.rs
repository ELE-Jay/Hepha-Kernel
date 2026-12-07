use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

use hepha_kernel::wasm::{Error, Runtime};

pub const MODEL: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/model.wasm"));
const IMPORT: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/import.wasm"));
const COUNTER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/counter.wasm"));
const STARTUP_HOOK: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/startup-hook.wasm"));

// A module with one empty () -> () function designated as its start function.
const START_SECTION: &[u8] = &[
    0, b'a', b's', b'm', 1, 0, 0, 0, 1, 4, 1, 0x60, 0, 0, 3, 2, 1, 0,
    8, 1, 0, 10, 4, 1, 2, 0, 0x0b,
];

// Direct Wasm instructions let the test issue an invalid guest address
// with defined trap semantics, independently of the source-language compiler.
const MEMORY_PROBE: &[u8] = &[
    0, b'a', b's', b'm', 1, 0, 0, 0,
    1, 12, 2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 2, 0x7f, 0x7f, 1, 0x7f,
    3, 5, 4, 0, 1, 0, 0, // function signatures
    5, 4, 1, 1, 1, 1, // one fixed page
    7, 30, 4,
    4, b'l', b'o', b'a', b'd', 0, 0,
    5, b's', b't', b'o', b'r', b'e', 0, 1,
    4, b'g', b'r', b'o', b'w', 0, 2,
    4, b's', b'p', b'i', b'n', 0, 3,
    10, 42, 4,
    7, 0, 0x20, 0, 0x2d, 0, 0, 0x0b, // i32.load8_u
    15, 0, 0x20, 0, 0x20, 1, 0x3a, 0, 0, 0x20, 1, 0x41, 0xff, 1, 0x71, 0x0b,
    6, 0, 0x20, 0, 0x40, 0, 0x0b, // memory.grow
    9, 0, 0x03, 0x40, 0x0c, 0, 0x0b, 0x41, 0, 0x0b, // loop and branch to itself
];

const SCRATCH: u32 = 65520;
const CHECK_FUEL: u32 = 64;
pub const FIRST_FUEL: u32 = 12000;
pub const REFINE_FUEL: u32 = 500000;
pub const PASSED: u32 = 0xfff;
const CANARY: u32 = 0x0e11a11e;
static HOST_CANARY: AtomicU32 = AtomicU32::new(CANARY);

pub fn run(runtime: &mut Runtime<'_>) -> u32 {
    let mut checks = 0;
    let mut record = |index, passed| {
        if passed {
            checks |= 1u32 << index;
        }
    };

    record(3, runtime.load(IMPORT).err() == Some(Error::Imports));
    record(
        8,
        runtime.load(START_SECTION).err() == Some(Error::Start)
            && runtime.load(STARTUP_HOOK).err() == Some(Error::Start),
    );
    record(
        0,
        runtime.load(MODEL).expect("load the inference guest")
            .call("classify", &[1], FIRST_FUEL) == Ok(super::model::classify(1)),
    );
    {
        let mut guest = runtime.load(MEMORY_PROBE).expect("load the memory probe");
        record(1, guest.call("store", &[SCRATCH, 0xa5], CHECK_FUEL) == Ok(0xa5)
            && guest.call("load", &[SCRATCH], CHECK_FUEL) == Ok(0xa5));
        record(4, guest.call("grow", &[1], CHECK_FUEL) == Ok(u32::MAX));
        record(2, guest.call("store", &[65536, 0x7a], CHECK_FUEL) == Err(Error::Bounds)
            && HOST_CANARY.load(Relaxed) == CANARY);
        record(11, guest.call("load", &[SCRATCH], CHECK_FUEL) == Err(Error::State));
    }
    {
        let mut guest = runtime.load(MEMORY_PROBE).expect("reload the memory probe");
        record(6, guest.call("load", &[SCRATCH], CHECK_FUEL) == Ok(0));
        record(5, guest.call("spin", &[u32::MAX], CHECK_FUEL) == Err(Error::Fuel));
    }
    {
        let mut guest = runtime.load(MODEL).expect("recover from the guest trap");
        record(7, guest.call("refine", &[2], REFINE_FUEL) == Ok(super::model::refine(2))
            && HOST_CANARY.load(Relaxed) == CANARY);
    }

    let counted = {
        let mut guest = runtime.load(COUNTER).expect("load the independent counter guest");
        record(10, guest.call("sum3", &[1, 2], CHECK_FUEL) == Err(Error::Signature)
            && guest.call("add", &[1], 0) == Err(Error::Budget));
        guest.call("add", &[7], CHECK_FUEL) == Ok(7)
            && guest.call("add", &[5], CHECK_FUEL) == Ok(12)
    };
    let mut guest = runtime.load(COUNTER).expect("reload the independent counter guest");
    record(9, counted && guest.call("add", &[0], CHECK_FUEL) == Ok(0));
    checks
}
