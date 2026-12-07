use super::{Error, Label, MAX_LOCALS, MAX_VALUES, Op, Result, Workspace, binary::Reader};

const MAX_NESTING: usize = 24;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Function,
    Block,
    Loop,
    If,
    Else,
}

#[derive(Clone, Copy)]
struct Control {
    kind: Kind,
    height: usize,
    results: u8,
    label: u8,
    if_at: u16,
    unreachable: bool,
}

impl Control {
    const EMPTY: Self = Self {
        kind: Kind::Function,
        height: 0,
        results: 0,
        label: 0,
        if_at: 0,
        unreachable: false,
    };
}

struct Decoder<'store> {
    store: &'store mut Workspace,
    controls: [Control; MAX_NESTING],
    depth: usize,
    height: usize,
    locals: usize,
    memory: bool,
}

impl Decoder<'_> {
    fn emit(&mut self, op: Op) -> Result<u16> {
        let at = self.store.code_len;
        *self.store.code.get_mut(at).ok_or(Error::Limit)? = op;
        self.store.code_len += 1;
        Ok(at as u16)
    }

    fn label(&mut self, target: u16, height: usize, results: u8) -> Result<u8> {
        let at = self.store.label_count;
        *self.store.labels.get_mut(at).ok_or(Error::Limit)? = Label {
            target,
            height: height as u16,
            results,
        };
        self.store.label_count += 1;
        Ok(at as u8)
    }

    fn open(&mut self, kind: Kind, results: u8, if_at: u16) -> Result<()> {
        if self.depth == self.controls.len() {
            return Err(Error::Limit);
        }
        let branch_results = if kind == Kind::Loop { 0 } else { results };
        let label = self.label(self.store.code_len as u16, self.height, branch_results)?;
        self.controls[self.depth] = Control {
            kind, height: self.height, results, label, if_at, unreachable: false,
        };
        self.depth += 1;
        Ok(())
    }

    fn top(&self) -> Control {
        self.controls[self.depth - 1]
    }

    fn pop(&mut self, count: u8) -> Result<()> {
        let control = self.top();
        let count = usize::from(count);
        let available = self.height - control.height;
        if available < count && !control.unreachable {
            return Err(Error::Invalid);
        }
        self.height -= available.min(count);
        Ok(())
    }

    fn push(&mut self, count: u8) -> Result<()> {
        self.height += usize::from(count);
        if self.height + self.locals > MAX_VALUES {
            return Err(Error::Limit);
        }
        Ok(())
    }

    fn effect(&mut self, operand_count: u8, results: u8, op: Op) -> Result<()> {
        self.pop(operand_count)?;
        self.push(results)?;
        self.emit(op)?;
        Ok(())
    }

    fn end_stack(&mut self) -> Result<()> {
        let frame = self.top();
        self.pop(frame.results)?;
        if self.height != frame.height {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    fn unreachable(&mut self) {
        let current = &mut self.controls[self.depth - 1];
        self.height = current.height;
        current.unreachable = true;
    }

    fn else_arm(&mut self) -> Result<()> {
        let control = self.top();
        if control.kind != Kind::If {
            return Err(Error::Invalid);
        }
        self.end_stack()?;
        self.emit(Op::Branch(control.label))?;
        self.store.code[usize::from(control.if_at)] = Op::If(self.store.code_len as u16);
        self.controls[self.depth - 1] = Control { kind: Kind::Else, unreachable: false, ..control };
        Ok(())
    }

    fn close(&mut self) -> Result<bool> {
        let control = self.top();
        if control.kind == Kind::If && control.results != 0 {
            return Err(Error::Invalid);
        }
        self.end_stack()?;
        self.depth -= 1;
        if control.kind == Kind::Function {
            let at = self.emit(Op::Return)?;
            self.store.labels[usize::from(control.label)].target = at;
            return Ok(true);
        }
        self.emit(Op::Nop)?;
        let next = self.store.code_len as u16;
        if control.kind != Kind::Loop {
            self.store.labels[usize::from(control.label)].target = next;
        }
        if control.kind == Kind::If {
            self.store.code[usize::from(control.if_at)] = Op::If(next);
        }
        self.push(control.results)?;
        Ok(false)
    }

    fn branch(&mut self, relative: usize, conditional: bool) -> Result<()> {
        if relative >= self.depth {
            return Err(Error::Invalid);
        }
        let target = self.controls[self.depth - 1 - relative].label;
        let arity = self.store.labels[usize::from(target)].results;
        if conditional {
            self.pop(1)?;
            self.effect(arity, arity, Op::BranchIf(target))?;
        } else {
            self.pop(arity)?;
            self.emit(Op::Branch(target))?;
            self.unreachable();
        }
        Ok(())
    }

    fn memory_op(&mut self, reader: &mut Reader<'_>, code: u8) -> Result<()> {
        if !self.memory {
            return Err(Error::Invalid);
        }
        let align = reader.unsigned()?;
        let offset = reader.unsigned()?;
        let natural = match code {
            0x28 | 0x36 => 2,
            0x2c | 0x2d | 0x3a => 0,
            0x2e | 0x2f | 0x3b => 1,
            _ => return Err(Error::Unsupported),
        };
        if align > natural {
            return Err(Error::Invalid);
        }
        let store = code >= 0x36;
        self.effect(if store { 2 } else { 1 }, u8::from(!store), Op::Mem { code, offset })
    }

    fn decode(&mut self, reader: &mut Reader<'_>) -> Result<()> {
        loop {
            let code = reader.byte()?;
            match code {
                0x00 => {
                    self.emit(Op::Trap)?;
                    self.unreachable();
                }
                0x01 => { self.emit(Op::Nop)?; }
                0x02..=0x04 => {
                    let results = match reader.byte()? {
                        0x40 => 0,
                        0x7f => 1,
                        _ => return Err(Error::Unsupported),
                    };
                    let kind = match code {
                        0x02 => Kind::Block,
                        0x03 => Kind::Loop,
                        _ => Kind::If,
                    };
                    if kind == Kind::If {
                        self.pop(1)?;
                    }
                    let at = self.emit(if kind == Kind::If { Op::If(0) } else { Op::Nop })?;
                    self.open(kind, results, at)?;
                }
                0x05 => self.else_arm()?,
                0x0b => {
                    if self.close()? {
                        return reader.done();
                    }
                }
                0x0c | 0x0d => self.branch(reader.unsigned()? as usize, code == 0x0d)?,
                0x0f => self.branch(self.depth - 1, false)?,
                0x10 => {
                    let id = reader.unsigned()? as usize;
                    let sig = self.store.functions[..self.store.function_count]
                        .get(id).ok_or(Error::Invalid)?.sig;
                    self.effect(sig.params, sig.results, Op::Call(id as u8))?;
                }
                0x1a => self.effect(1, 0, Op::Drop)?,
                0x1b => self.effect(3, 1, Op::Select)?,
                0x20..=0x22 => {
                    let id = reader.unsigned()?;
                    if id as usize >= self.locals {
                        return Err(Error::Invalid);
                    }
                    let id = id as u8;
                    match code {
                        0x20 => self.effect(0, 1, Op::LocalGet(id))?,
                        0x21 => self.effect(1, 0, Op::LocalSet(id))?,
                        _ => self.effect(1, 1, Op::LocalTee(id))?,
                    }
                }
                0x23 | 0x24 => {
                    let id = reader.unsigned()? as usize;
                    let global = self.store.globals[..self.store.global_count].get(id).ok_or(Error::Invalid)?;
                    if code == 0x23 {
                        self.effect(0, 1, Op::GlobalGet(id as u8))?;
                    } else {
                        if !global.mutable {
                            return Err(Error::Invalid);
                        }
                        self.effect(1, 0, Op::GlobalSet(id as u8))?;
                    }
                }
                0x28 | 0x2c..=0x2f | 0x36 | 0x3a | 0x3b => self.memory_op(reader, code)?,
                0x3f | 0x40 => {
                    if !self.memory || reader.byte()? != 0 {
                        return Err(Error::Invalid);
                    }
                    if code == 0x3f {
                        self.effect(0, 1, Op::MemorySize)?;
                    } else {
                        self.effect(1, 1, Op::MemoryGrow)?;
                    }
                }
                0x41 => self.effect(0, 1, Op::Const(reader.signed_bits()?))?,
                0x45 | 0x67..=0x69 => self.effect(1, 1, Op::I32(code))?,
                0x46..=0x4f | 0x6a..=0x78 => self.effect(2, 1, Op::I32(code))?,
                _ => return Err(Error::Unsupported),
            }
        }
    }
}

pub(super) fn function(reader: &mut Reader<'_>, store: &mut Workspace, id: usize, memory: bool) -> Result<()> {
    let sig = store.functions[id].sig;
    let mut locals = usize::from(sig.params);
    let groups = reader.count(MAX_LOCALS)?;
    for _ in 0..groups {
        locals += reader.count(MAX_LOCALS)?;
        if locals > MAX_LOCALS {
            return Err(Error::Limit);
        }
        if reader.byte()? != 0x7f {
            return Err(Error::Unsupported);
        }
    }
    let start = store.code_len as u16;
    let mut decoder = Decoder {
        store, controls: [Control::EMPTY; MAX_NESTING],
        depth: 0, height: 0, locals, memory,
    };
    decoder.open(Kind::Function, sig.results, 0)?;
    decoder.decode(reader)?;
    let end = store.code_len as u16;
    store.functions[id] = super::Function { sig, locals: locals as u8, start, end };
    Ok(())
}
