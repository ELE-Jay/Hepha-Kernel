use super::{Error, Export, Function, Global, PAGE_BYTES, Result, Signature, Workspace, decode};

pub(super) struct Reader<'a> {
    image: &'a [u8],
    pub(super) pos: usize,
    end: usize,
}

impl<'a> Reader<'a> {
    fn new(image: &'a [u8]) -> Self {
        Self { image, pos: 0, end: image.len() }
    }

    pub(super) fn empty(&self) -> bool {
        self.pos == self.end
    }

    pub(super) fn done(&self) -> Result<()> {
        if self.empty() { Ok(()) } else { Err(Error::Invalid) }
    }

    pub(super) fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(count).filter(|&end| end <= self.end).ok_or(Error::Invalid)?;
        let bytes = &self.image[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    pub(super) fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub(super) fn section(&mut self) -> Result<Self> {
        let len = self.unsigned()? as usize;
        let pos = self.pos;
        self.take(len)?;
        Ok(Self { image: self.image, pos, end: self.pos })
    }

    pub(super) fn unsigned(&mut self) -> Result<u32> {
        self.leb(false)
    }

    pub(super) fn signed_bits(&mut self) -> Result<u32> {
        self.leb(true)
    }

    fn leb(&mut self, signed: bool) -> Result<u32> {
        let mut value = 0;
        for shift in (0..=28).step_by(7) {
            let byte = self.byte()?;
            if shift == 28 {
                let allowed = if signed { byte <= 7 || (0x78..=0x7f).contains(&byte) } else { byte <= 15 };
                if !allowed {
                    return Err(Error::Invalid);
                }
            }
            value |= u32::from(byte & 127) << shift;
            if byte & 128 == 0 {
                if signed && shift < 28 && byte & 64 != 0 {
                    value |= u32::MAX << (shift + 7);
                }
                return Ok(value);
            }
        }
        Err(Error::Invalid)
    }

    fn name(&mut self) -> Result<(usize, usize, &'a str)> {
        let len = self.unsigned()? as usize;
        let start = self.pos;
        let bytes = self.take(len)?;
        Ok((start, self.pos, core::str::from_utf8(bytes).map_err(|_| Error::Invalid)?))
    }

    pub(super) fn count(&mut self, max: usize) -> Result<usize> {
        let count = self.unsigned()? as usize;
        if count > max { Err(Error::Limit) } else { Ok(count) }
    }
}

fn i32_type(reader: &mut Reader<'_>) -> Result<()> {
    if reader.byte()? == 0x7f { Ok(()) } else { Err(Error::Unsupported) }
}

fn const_value(reader: &mut Reader<'_>) -> Result<u32> {
    if reader.byte()? != 0x41 {
        return Err(Error::Unsupported);
    }
    let value = reader.signed_bits()?;
    if reader.byte()? != 0x0b {
        return Err(Error::Invalid);
    }
    Ok(value)
}

fn limits(reader: &mut Reader<'_>) -> Result<(u32, Option<u32>)> {
    let flags = reader.unsigned()?;
    if flags > 1 {
        return Err(Error::Unsupported);
    }
    let min = reader.unsigned()?;
    let max = if flags == 1 { Some(reader.unsigned()?) } else { None };
    if max.is_some_and(|max| max < min) {
        return Err(Error::Invalid);
    }
    Ok((min, max))
}

fn signatures(reader: &mut Reader<'_>, types: &mut [Signature]) -> Result<usize> {
    let count = reader.count(types.len())?;
    for item in &mut types[..count] {
        if reader.byte()? != 0x60 {
            return Err(Error::Invalid);
        }
        let params = reader.count(super::MAX_LOCALS)?;
        for _ in 0..params {
            i32_type(reader)?;
        }
        let results = reader.count(1)?;
        if results != 0 {
            i32_type(reader)?;
        }
        *item = Signature { params: params as u8, results: results as u8 };
    }
    Ok(count)
}

fn globals(reader: &mut Reader<'_>, store: &mut Workspace) -> Result<()> {
    store.global_count = reader.count(store.globals.len())?;
    for global in &mut store.globals[..store.global_count] {
        i32_type(reader)?;
        let mutable = match reader.byte()? {
            0 => false,
            1 => true,
            _ => return Err(Error::Invalid),
        };
        *global = Global { value: const_value(reader)?, mutable };
    }
    Ok(())
}

fn exports(reader: &mut Reader<'_>, store: &mut Workspace, memory: bool, table: bool) -> Result<()> {
    let count = reader.count(store.exports.len())?;
    for i in 0..count {
        let (start, end, name) = reader.name()?;
        if matches!(name, "__post_instantiate" | "__wasm_call_ctors") {
            return Err(Error::Start);
        }
        if store.exports[..i].iter().any(|item| {
            let prior = &reader.image[usize::from(item.start)..usize::from(item.end)];
            prior == name.as_bytes()
        }) {
            return Err(Error::Invalid);
        }
        let kind = reader.byte()?;
        let index = reader.unsigned()? as usize;
        let function = match kind {
            0 if index < store.function_count => Some(index as u8),
            1 if index == 0 && table => None,
            2 if index == 0 && memory => None,
            3 if index < store.global_count => None,
            _ => return Err(Error::Invalid),
        };
        store.exports[i] = Export { start: start as u16, end: end as u16, function };
    }
    store.export_count = count;
    Ok(())
}

fn data(reader: &mut Reader<'_>, store: &mut Workspace, memory: bool) -> Result<()> {
    let segments = reader.unsigned()?;
    for _ in 0..segments {
        if !memory {
            return Err(Error::Invalid);
        }
        match reader.unsigned()? {
            0 => (),
            2 if reader.unsigned()? == 0 => (),
            _ => return Err(Error::Unsupported),
        }
        let start = const_value(reader)? as usize;
        let len = reader.unsigned()? as usize;
        let end = start.checked_add(len).filter(|&end| end <= PAGE_BYTES).ok_or(Error::Bounds)?;
        store.memory[start..end].copy_from_slice(reader.take(len)?);
    }
    Ok(())
}

pub(super) fn parse(image: &[u8], store: &mut Workspace) -> Result<()> {
    let mut reader = Reader::new(image);
    if reader.take(8)? != b"\0asm\x01\0\0\0" {
        return Err(Error::Invalid);
    }
    let mut types = [Signature::EMPTY; super::MAX_FUNCTIONS];
    let mut type_count = 0;
    let mut last = 0;
    let mut memory = false;
    let mut table = false;
    let mut code = false;
    while !reader.empty() {
        let id = reader.byte()?;
        let mut section = reader.section()?;
        if id == 0 {
            section.name()?;
            continue;
        }
        if id <= last {
            return Err(Error::Invalid);
        }
        last = id;
        match id {
            1 => type_count = signatures(&mut section, &mut types)?,
            2 => {
                if section.unsigned()? != 0 {
                    return Err(Error::Imports);
                }
            }
            3 => {
                store.function_count = section.count(store.functions.len())?;
                for function in &mut store.functions[..store.function_count] {
                    let sig = *types[..type_count].get(section.unsigned()? as usize).ok_or(Error::Invalid)?;
                    *function = Function { sig, ..Function::EMPTY };
                }
            }
            4 => {
                table = section.count(1)? != 0;
                // Bare Clang modules can contain an unused funcref table.
                if table && (section.byte()? != 0x70 || limits(&mut section)? != (1, Some(1))) {
                    return Err(Error::Unsupported);
                }
            }
            5 => {
                memory = section.count(1)? != 0;
                if memory && limits(&mut section)? != (1, Some(1)) {
                    return Err(Error::Unsupported);
                }
            }
            6 => globals(&mut section, store)?,
            7 => exports(&mut section, store, memory, table)?,
            8 => return Err(Error::Start),
            9 => {
                if section.unsigned()? != 0 {
                    return Err(Error::Unsupported);
                }
            }
            10 => {
                if section.unsigned()? as usize != store.function_count {
                    return Err(Error::Invalid);
                }
                for id in 0..store.function_count {
                    decode::function(&mut section.section()?, store, id, memory)?;
                }
                code = true;
            }
            11 => data(&mut section, store, memory)?,
            _ => return Err(Error::Unsupported),
        }
        section.done()?;
    }
    if !memory || !code || store.function_count == 0 {
        return Err(Error::Invalid);
    }
    Ok(())
}
