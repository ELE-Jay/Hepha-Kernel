use super::{Error, Label, Op, Result, Workspace};

const MAX_CALL_DEPTH: usize = 16;

#[derive(Clone, Copy)]
struct Frame {
    local_base: usize,
    operand_base: usize,
    resume: u16,
    end: u16,
    results: u8,
}

impl Frame {
    const EMPTY: Self = Self { local_base: 0, operand_base: 0, resume: 0, end: 0, results: 0 };
}

struct Runner<'store> {
    store: &'store mut Workspace,
    frames: [Frame; MAX_CALL_DEPTH],
    depth: usize,
    len: usize,
    pc: u16,
}

impl Runner<'_> {
    fn push(&mut self, value: u32) -> Result<()> {
        *self.store.values.get_mut(self.len).ok_or(Error::Limit)? = value;
        self.len += 1;
        Ok(())
    }

    fn pop(&mut self, frame: Frame) -> Result<u32> {
        if self.len <= frame.operand_base {
            return Err(Error::Trap);
        }
        self.len -= 1;
        Ok(self.store.values[self.len])
    }

    fn enter(&mut self, function: u8, floor: usize) -> Result<()> {
        let function = self.store.functions[usize::from(function)];
        let base = self.len.checked_sub(usize::from(function.sig.params))
            .filter(|&base| base >= floor).ok_or(Error::Trap)?;
        let end = base + usize::from(function.locals);
        let frame = self.frames.get_mut(self.depth).ok_or(Error::Limit)?;
        self.store.values.get_mut(self.len..end).ok_or(Error::Limit)?.fill(0);
        *frame = Frame {
            local_base: base,
            operand_base: end,
            resume: self.pc,
            end: function.end,
            results: function.sig.results,
        };
        self.depth += 1;
        self.len = end;
        self.pc = function.start;
        Ok(())
    }

    fn branch(&mut self, frame: Frame, id: u8) -> Result<()> {
        let Label { target, height, results } = self.store.labels[usize::from(id)];
        let value = if results == 1 { Some(self.pop(frame)?) } else { None };
        let height = frame.operand_base + usize::from(height);
        if height > self.len {
            return Err(Error::Trap);
        }
        self.len = height;
        if let Some(value) = value {
            self.push(value)?;
        }
        self.pc = target;
        Ok(())
    }

    fn i32_op(&mut self, frame: Frame, code: u8) -> Result<()> {
        let right = self.pop(frame)?;
        let out = match code {
            0x45 => u32::from(right == 0),
            0x67 => right.leading_zeros(),
            0x68 => right.trailing_zeros(),
            0x69 => right.count_ones(),
            _ => integer_binary(code, self.pop(frame)?, right)?,
        };
        self.push(out)
    }

    fn memory_op(&mut self, frame: Frame, code: u8, offset: u32) -> Result<()> {
        let value = if code >= 0x36 { Some(self.pop(frame)?) } else { None };
        let start = self.pop(frame)?.checked_add(offset).ok_or(Error::Bounds)? as usize;
        let len = match code {
            0x28 | 0x36 => 4,
            0x2c | 0x2d | 0x3a => 1,
            0x2e | 0x2f | 0x3b => 2,
            _ => return Err(Error::Trap),
        };
        let end = start.checked_add(len).ok_or(Error::Bounds)?;
        let window = self.store.memory.get_mut(start..end).ok_or(Error::Bounds)?;
        if let Some(value) = value {
            window.copy_from_slice(&value.to_le_bytes()[..len]);
            return Ok(());
        }
        let result = match code {
            0x28 => u32::from_le_bytes([window[0], window[1], window[2], window[3]]),
            0x2c => i32::from(window[0] as i8) as u32,
            0x2d => u32::from(window[0]),
            0x2e => i32::from(i16::from_le_bytes([window[0], window[1]])) as u32,
            0x2f => u32::from(u16::from_le_bytes([window[0], window[1]])),
            _ => return Err(Error::Trap),
        };
        self.push(result)
    }

    fn run(&mut self, fuel: u32) -> Result<u32> {
        for _ in 0..fuel {
            let frame = self.frames[self.depth - 1];
            if self.pc >= frame.end {
                return Err(Error::Trap);
            }
            let op = self.store.code[usize::from(self.pc)];
            self.pc += 1;
            match op {
                Op::Nop => (),
                Op::Trap => return Err(Error::Trap),
                Op::Const(value) => self.push(value)?,
                Op::Drop => { self.pop(frame)?; }
                Op::Select => {
                    let condition = self.pop(frame)?;
                    let otherwise = self.pop(frame)?;
                    let value = self.pop(frame)?;
                    self.push(if condition != 0 { value } else { otherwise })?;
                }
                Op::LocalGet(id) => self.push(self.store.values[frame.local_base + usize::from(id)])?,
                Op::LocalSet(id) => self.store.values[frame.local_base + usize::from(id)] = self.pop(frame)?,
                Op::LocalTee(id) => {
                    let value = self.pop(frame)?;
                    self.store.values[frame.local_base + usize::from(id)] = value;
                    self.push(value)?;
                }
                Op::GlobalGet(id) => self.push(self.store.globals[usize::from(id)].value)?,
                Op::GlobalSet(id) => self.store.globals[usize::from(id)].value = self.pop(frame)?,
                Op::I32(code) => self.i32_op(frame, code)?,
                Op::Mem { code, offset } => self.memory_op(frame, code, offset)?,
                Op::MemorySize => self.push(1)?,
                Op::MemoryGrow => {
                    let pages = self.pop(frame)?;
                    self.push(if pages == 0 { 1 } else { u32::MAX })?;
                }
                Op::If(target) => {
                    if self.pop(frame)? == 0 {
                        self.pc = target;
                    }
                }
                Op::Branch(label) => self.branch(frame, label)?,
                Op::BranchIf(label) => {
                    if self.pop(frame)? != 0 {
                        self.branch(frame, label)?;
                    }
                }
                Op::Call(id) => self.enter(id, frame.operand_base)?,
                Op::Return => {
                    if self.len != frame.operand_base + usize::from(frame.results) {
                        return Err(Error::Trap);
                    }
                    let result = if frame.results != 0 { Some(self.pop(frame)?) } else { None };
                    self.depth -= 1;
                    if self.depth == 0 {
                        return result.ok_or(Error::Trap);
                    }
                    self.len = frame.local_base;
                    if let Some(result) = result {
                        self.push(result)?;
                    }
                    self.pc = frame.resume;
                }
            }
        }
        Err(Error::Fuel)
    }
}

fn integer_binary(code: u8, left: u32, right: u32) -> Result<u32> {
    let signed = (left as i32, right as i32);
    let shift = right & 31;
    Ok(match code {
        0x46 => u32::from(left == right),
        0x47 => u32::from(left != right),
        0x48 => u32::from(signed.0 < signed.1),
        0x49 => u32::from(left < right),
        0x4a => u32::from(signed.0 > signed.1),
        0x4b => u32::from(left > right),
        0x4c => u32::from(signed.0 <= signed.1),
        0x4d => u32::from(left <= right),
        0x4e => u32::from(signed.0 >= signed.1),
        0x4f => u32::from(left >= right),
        0x6a => left.wrapping_add(right),
        0x6b => left.wrapping_sub(right),
        0x6c => left.wrapping_mul(right),
        0x6d => signed.0.checked_div(signed.1).ok_or(Error::Trap)? as u32,
        0x6e => left.checked_div(right).ok_or(Error::Trap)?,
        0x6f if right != 0 => signed.0.wrapping_rem(signed.1) as u32,
        0x70 => left.checked_rem(right).ok_or(Error::Trap)?,
        0x71 => left & right,
        0x72 => left | right,
        0x73 => left ^ right,
        0x74 => left << shift,
        0x75 => (signed.0 >> shift) as u32,
        0x76 => left >> shift,
        0x77 => left.rotate_left(shift),
        0x78 => left.rotate_right(shift),
        _ => return Err(Error::Trap),
    })
}

pub(super) fn call(store: &mut Workspace, function: u8, args: &[u32], fuel: u32) -> Result<u32> {
    store.values[..args.len()].copy_from_slice(args);
    let mut runner = Runner {
        store, frames: [Frame::EMPTY; MAX_CALL_DEPTH],
        depth: 0, len: args.len(), pc: 0,
    };
    runner.enter(function, 0)?;
    runner.run(fuel)
}
