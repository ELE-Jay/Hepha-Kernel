//! Hepha's bounded interpreter for i32 WebAssembly modules.
#![forbid(unsafe_code)]

mod binary;
mod decode;
mod execute;

pub const PAGE_BYTES: usize = 65536;
pub const MAX_IMAGE_BYTES: usize = 8192;
pub const MAX_FUEL: u32 = 500000;
const MAX_FUNCTIONS: usize = 32;
const MAX_EXPORTS: usize = 32;
const MAX_GLOBALS: usize = 16;
const MAX_LOCALS: usize = 64;
const MAX_CODE: usize = 768;
const MAX_LABELS: usize = 128;
const MAX_VALUES: usize = 384;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Unsupported,
    Limit,
    Imports,
    Start,
    Export,
    Signature,
    Budget,
    State,
    Bounds,
    Fuel,
    Trap,
}

type Result<T> = core::result::Result<T, Error>;

#[derive(Clone, Copy)]
struct Signature {
    params: u8,
    results: u8,
}

impl Signature {
    const EMPTY: Self = Self { params: 0, results: 0 };
}

#[derive(Clone, Copy)]
struct Function {
    sig: Signature,
    locals: u8,
    start: u16,
    end: u16,
}

impl Function {
    const EMPTY: Self = Self { sig: Signature::EMPTY, locals: 0, start: 0, end: 0 };
}

#[derive(Clone, Copy)]
struct Export {
    start: u16,
    end: u16,
    function: Option<u8>,
}

impl Export {
    const EMPTY: Self = Self { start: 0, end: 0, function: None };
}

#[derive(Clone, Copy)]
struct Global {
    value: u32,
    mutable: bool,
}

impl Global {
    const EMPTY: Self = Self { value: 0, mutable: false };
}

#[derive(Clone, Copy)]
struct Label {
    target: u16,
    height: u16,
    results: u8,
}

impl Label {
    const EMPTY: Self = Self { target: 0, height: 0, results: 0 };
}

#[derive(Clone, Copy)]
enum Op {
    Nop,
    Trap,
    Const(u32),
    Drop,
    Select,
    LocalGet(u8),
    LocalSet(u8),
    LocalTee(u8),
    GlobalGet(u8),
    GlobalSet(u8),
    I32(u8),
    Mem { code: u8, offset: u32 },
    MemorySize,
    MemoryGrow,
    If(u16),
    Branch(u8),
    BranchIf(u8),
    Call(u8),
    Return,
}

/// Fixed storage owned by the caller. One instance borrows it at a time.
pub struct Workspace {
    memory: [u8; PAGE_BYTES],
    globals: [Global; MAX_GLOBALS],
    functions: [Function; MAX_FUNCTIONS],
    exports: [Export; MAX_EXPORTS],
    code: [Op; MAX_CODE],
    labels: [Label; MAX_LABELS],
    values: [u32; MAX_VALUES],
    global_count: usize,
    function_count: usize,
    export_count: usize,
    code_len: usize,
    label_count: usize,
}

impl Workspace {
    pub const fn new() -> Self {
        Self {
            memory: [0; PAGE_BYTES],
            globals: [Global::EMPTY; MAX_GLOBALS],
            functions: [Function::EMPTY; MAX_FUNCTIONS],
            exports: [Export::EMPTY; MAX_EXPORTS],
            code: [Op::Nop; MAX_CODE],
            labels: [Label::EMPTY; MAX_LABELS],
            values: [0; MAX_VALUES],
            global_count: 0,
            function_count: 0,
            export_count: 0,
            code_len: 0,
            label_count: 0,
        }
    }

    fn reset(&mut self) {
        self.memory.fill(0);
        self.global_count = 0;
        self.function_count = 0;
        self.export_count = 0;
        self.code_len = 0;
        self.label_count = 0;
    }
}

impl Default for Workspace {
    fn default() -> Self {
        Self::new()
    }
}

pub struct Runtime<'storage> {
    storage: &'storage mut Workspace,
}

impl<'storage> Runtime<'storage> {
    pub fn new(storage: &'storage mut Workspace) -> Self {
        Self { storage }
    }

    pub fn load<'runtime, 'image>(
        &'runtime mut self,
        bytes: &'image [u8],
    ) -> Result<Guest<'runtime, 'image>> {
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(Error::Limit);
        }
        self.storage.reset();
        binary::parse(bytes, self.storage)?;
        Ok(Guest { bytes, storage: self.storage, running: true })
    }
}

pub struct Guest<'runtime, 'image> {
    bytes: &'image [u8],
    storage: &'runtime mut Workspace,
    running: bool,
}

impl Guest<'_, '_> {
    /// Invoke an exported function with up to two i32 arguments and one result.
    pub fn call(&mut self, name: &str, args: &[u32], fuel: u32) -> Result<u32> {
        if !self.running {
            return Err(Error::State);
        }
        if fuel == 0 || fuel > MAX_FUEL {
            return Err(Error::Budget);
        }
        let entry = self.storage.exports[..self.storage.export_count].iter()
            .find(|item| self.bytes[usize::from(item.start)..usize::from(item.end)] == *name.as_bytes())
            .and_then(|item| item.function)
            .ok_or(Error::Export)?;
        let sig = self.storage.functions[usize::from(entry)].sig;
        if args.len() > 2 || args.len() != usize::from(sig.params) || sig.results != 1 {
            return Err(Error::Signature);
        }
        let result = execute::call(self.storage, entry, args, fuel);
        if result.is_err() {
            self.running = false;
        }
        result
    }
}

#[cfg(test)]
mod tests;
