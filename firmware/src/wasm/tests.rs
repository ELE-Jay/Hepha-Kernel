use super::{Error, Runtime, Workspace};

fn module(body: &[u8]) -> Vec<u8> {
    assert!(body.len() < 126);
    let mut bytes = Vec::from(&b"\0asm\x01\0\0\0"[..]);
    bytes.extend_from_slice(&[
        1, 5, 1, 0x60, 0, 1, 0x7f,    // one () -> i32 type
        3, 2, 1, 0,                    // one function using that type
        5, 4, 1, 1, 1, 1,              // one fixed page
        7, 7, 1, 3, b'r', b'u', b'n', 0, 0,
        10, (body.len() + 2) as u8, 1, body.len() as u8,
    ]);
    bytes.extend_from_slice(body);
    bytes
}

#[test]
fn if_else_and_result_label() {
    let mut store = Workspace::new();
    let mut runtime = Runtime::new(&mut store);
    let bytes = module(&[
        0, 0x02, 0x7f,                         // block -> i32
        0x41, 0, 0x04, 0x7f,                   // false, if -> i32
            0x41, 17,
        0x05, 0x41, 42, 0x0b,                  // else and end if
        0x0c, 0, 0x0b, 0x0b,                  // branch with result and return
    ]);
    assert_eq!(runtime.load(&bytes).unwrap().call("run", &[], 50), Ok(42));
}

#[test]
fn invalid_operands_and_noncanonical_overflow_are_rejected() {
    let mut store = Workspace::new();
    let mut runtime = Runtime::new(&mut store);
    let missing = module(&[0, 0x6a, 0x0b]);
    assert_eq!(runtime.load(&missing).err(), Some(Error::Invalid));
    let overflow = module(&[0, 0x41, 0x80, 0x80, 0x80, 0x80, 0x70, 0x0b]);
    assert_eq!(runtime.load(&overflow).err(), Some(Error::Invalid));
}

#[test]
fn recursive_calls_consume_a_bounded_stack() {
    let mut store = Workspace::new();
    let mut runtime = Runtime::new(&mut store);
    let bytes = module(&[0, 0x10, 0, 0x0b]);
    let mut guest = runtime.load(&bytes).unwrap();
    assert_eq!(guest.call("run", &[], 100), Err(Error::Limit));
    assert_eq!(guest.call("run", &[], 100), Err(Error::State));
}

#[test]
fn truncated_module_never_enters_the_interpreter() {
    let mut store = Workspace::new();
    let mut runtime = Runtime::new(&mut store);
    let bytes = module(&[0, 0x41, 42, 0x0b]);
    for size in 0..bytes.len() {
        assert!(runtime.load(&bytes[..size]).is_err(), "valid prefix at {size}");
    }
    assert_eq!(runtime.load(&bytes).unwrap().call("run", &[], 8), Ok(42));
}

#[test]
fn effective_address_uses_checked_addition() {
    let mut store = Workspace::new();
    let mut runtime = Runtime::new(&mut store);
    let bytes = module(&[0, 0x41, 0x7f, 0x2d, 0, 1, 0x0b]); // load8 from -1 + 1
    assert_eq!(runtime.load(&bytes).unwrap().call("run", &[], 8), Err(Error::Bounds));
}
