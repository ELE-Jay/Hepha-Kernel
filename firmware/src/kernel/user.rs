//! Cortex-M4 task protection, including task-owned memory and mailbox grants.

use alloc::alloc::{alloc_zeroed, dealloc};
use core::{alloc::Layout, arch::{asm, global_asm}, cell::RefCell};
use cortex_m::{
    asm as barrier,
    interrupt::{CriticalSection, Mutex},
    peripheral::{SCB, scb::VectActive},
};

use super::{Mailbox, Scheduler, Thread, arch, locked, request_if_needed};
use super::scheduler::{CAPACITY, IDLE_PRIORITY};

pub const MAILBOX_GRANTS: usize = 4;
pub const WAIT_FOREVER: u32 = u32::MAX;

#[derive(Clone, Copy)]
pub enum MailboxGrant {
    Send(&'static Mailbox),
    Receive(&'static Mailbox),
    ReadWrite(&'static Mailbox),
}

pub struct Config {
    pub stack_bytes: usize,
    pub arena_bytes: usize,
    pub argument: u32,
    pub mailboxes: [Option<MailboxGrant>; MAILBOX_GRANTS],
    pub completion: Option<Thread>,
    #[cfg(feature = "phase3-protected")]
    pub inference_workspace: u16,
}

impl Config {
    pub const fn new(stack_bytes: usize) -> Self {
        Self { stack_bytes, arena_bytes: 0, argument: 0, mailboxes: [None; MAILBOX_GRANTS],
               completion: None,
               #[cfg(feature = "phase3-protected")]
               inference_workspace: 0 }
    }
}

/// A task's zeroed private arena. The kernel passes it by value at task entry.
#[repr(C)]
pub struct Arena {
    base: *mut u8,
    len: usize,
}

impl Arena {
    pub fn bytes(&mut self) -> &mut [u8] {
        // The arena is allocated exclusively for this task and mapped read/write.
        unsafe { core::slice::from_raw_parts_mut(self.base, self.len) }
    }
}

pub type Entry = extern "C" fn(Arena, u32);

#[derive(Clone, Copy)]
pub struct Task {
    thread: Thread,
    arena: Option<Region>,
}

impl Task {
    pub fn thread(self) -> Thread {
        self.thread
    }

    /// Arena address for a privileged supervisor or board diagnostics.
    pub fn arena_address(self) -> Option<usize> {
        self.arena.map(|region| region.base)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SpawnError {
    InvalidConfig,
    NoThread,
    NoMemory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Fault {
    Memory = 0,
    Bus = 1,
    Usage = 2,
    Stack = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Returned,
    Fault { kind: Fault, status: u32, address: Option<u32> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Error {
    Denied = 1,
    TimedOut = 2,
    Invalid = 3,
    Full = 4,
}

#[derive(Clone, Copy)]
struct Region {
    base: usize,
    bytes: usize,
}

struct Allocation {
    region: Region,
    layout: Layout,
}

impl Allocation {
    fn new(layout: Layout) -> Result<Self, SpawnError> {
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(SpawnError::NoMemory);
        }
        Ok(Self { region: Region { base: ptr.expose_provenance(), bytes: layout.size() }, layout })
    }

    fn reserve(self) -> Region {
        let region = self.region;
        core::mem::forget(self);
        region
    }
}

impl Drop for Allocation {
    fn drop(&mut self) {
        unsafe { dealloc(self.region.base as *mut u8, self.layout) };
    }
}

#[derive(Clone, Copy)]
struct Domain {
    stack: Region,
    arena: Option<Region>,
    mailboxes: [Option<MailboxGrant>; MAILBOX_GRANTS],
    completion: Option<Thread>,
    pending_receive: bool,
    exit: Option<Exit>,
    #[cfg(feature = "phase3-protected")]
    inference_workspace: u16,
}

static DOMAINS: Mutex<RefCell<[Option<Domain>; CAPACITY]>> =
    Mutex::new(RefCell::new([None; CAPACITY]));

const MPU_TYPE: usize = 0xe000_ed90;
const MPU_CTRL: usize = 0xe000_ed94;
const MPU_RNR: usize = 0xe000_ed98;
const MPU_RBAR: usize = 0xe000_ed9c;
const MPU_RASR: usize = 0xe000_eda0;
const SCB_CCR: usize = 0xe000_ed14;
const SCB_SHCSR: usize = 0xe000_ed24;
const SCB_CFSR: usize = 0xe000_ed28;
const SCB_MMFAR: usize = 0xe000_ed34;
const SCB_BFAR: usize = 0xe000_ed38;
const FPU_FPCCR: usize = 0xe000_ef34;
const FLASH: Region = Region { base: 0x0800_0000, bytes: 1024 * 1024 };
const FLASH_RO_EXEC: u32 = (6 << 24) | (1 << 17);
const RAM_RW_XN: u32 = (1 << 28) | (3 << 24) | (1 << 17);
const LOW_SUBREGION_DISABLED: u32 = 1 << 8;

fn read(register: usize) -> u32 {
    unsafe { (register as *const u32).read_volatile() }
}

fn write(register: usize, value: u32) {
    unsafe { (register as *mut u32).write_volatile(value) }
}

pub(super) fn unprivileged() -> bool {
    let control: u32;
    unsafe { asm!("mrs {}, control", out(reg) control, options(nomem, nostack, preserves_flags)) };
    control & 1 != 0
}

fn privileged_thread() {
    assert!(!unprivileged() && SCB::vect_active() == VectActive::ThreadMode);
}

/// Spawn from privileged thread mode. Task slots and accepted allocations
/// are reserved through reset, as for the kernel's privileged tasks.
pub fn spawn(entry: Entry, config: Config, priority: u8) -> Result<Task, SpawnError> {
    privileged_thread();
    let entry_pc = entry as usize & !1;
    if priority == IDLE_PRIORITY || !(FLASH.base..FLASH.base + FLASH.bytes).contains(&entry_pc) {
        return Err(SpawnError::InvalidConfig);
    }
    #[cfg(feature = "phase3-protected")]
    if usize::from(config.inference_workspace) > config.arena_bytes {
        return Err(SpawnError::InvalidConfig);
    }
    let stack_layout = region_layout(config.stack_bytes, 512)?;
    let arena_layout = if config.arena_bytes == 0 { None } else {
        Some(region_layout(config.arena_bytes, 32)?)
    };
    locked(|scheduler, cs| {
        let thread = scheduler.vacant(priority).ok_or(SpawnError::NoThread)?;
        let stack = Allocation::new(stack_layout)?;
        let arena = arena_layout.map(Allocation::new).transpose()?;
        let stack = stack.reserve();
        let arena = arena.map(Allocation::reserve);
        let top = stack.base + stack.bytes;
        let bottom = stack.base + stack.bytes / 8;
        #[cfg(feature = "phase2-resources")]
        unsafe {
            let frame = top - (arch::SOFTWARE_WORDS + arch::BASIC_WORDS)*size_of::<u32>();
            for address in (bottom..frame).step_by(size_of::<u32>()) {
                (address as *mut u32).write_volatile(arch::STACK_PAINT);
            }
        }
        let args = [arena.map_or(1, |r| r.base) as u32, config.arena_bytes as u32, config.argument];
        let sp = unsafe { arch::initial_frame(top, entry as usize, exit as usize, args) };
        DOMAINS.borrow(cs).borrow_mut()[thread.index()] = Some(Domain {
            stack, arena, mailboxes: config.mailboxes, completion: config.completion,
            pending_receive: false, exit: None,
            #[cfg(feature = "phase3-protected")]
            inference_workspace: config.inference_workspace,
        });
        scheduler.add(thread, sp, bottom, top, priority);
        request_if_needed(scheduler);
        Ok(Task { thread, arena })
    })
}

pub fn outcome(task: Task) -> Option<Exit> {
    privileged_thread();
    locked(|_, cs| DOMAINS.borrow(cs).borrow()[task.thread.index()]?.exit)
}

fn region_layout(bytes: usize, min: usize) -> Result<Layout, SpawnError> {
    if bytes < min || !bytes.is_power_of_two() {
        return Err(SpawnError::InvalidConfig);
    }
    Layout::from_size_align(bytes, bytes).map_err(|_| SpawnError::InvalidConfig)
}

pub(super) fn initialize() {
    assert_eq!(read(MPU_CTRL), 0);
    let regions = (read(MPU_TYPE) >> 8) & 0xff;
    assert!(regions >= 3);
    for index in 0..regions {
        write(MPU_RNR, index);
        write(MPU_RASR, 0);
    }
    // Eight-byte exception stacks and eager FP stacking keep all exception
    // entry writes associated with the outgoing task's protection map.
    write(SCB_CCR, read(SCB_CCR) | (1 << 9));
    write(FPU_FPCCR, read(FPU_FPCCR) & !(1 << 30));
    write(SCB_SHCSR, read(SCB_SHCSR) | (7 << 16));
    barrier::dsb();
    barrier::isb();
}

fn program_region(index: u32, region: Option<Region>, attributes: u32) {
    write(MPU_RNR, index);
    if let Some(region) = region {
        write(MPU_RBAR, region.base as u32);
        write(MPU_RASR, attributes | ((region.bytes.ilog2() - 1) << 1) | 1);
    } else {
        write(MPU_RASR, 0);
    }
}

fn install(domain: Option<Domain>) {
    barrier::dsb();
    write(MPU_CTRL, 0);
    if let Some(domain) = domain {
        program_region(0, Some(FLASH), FLASH_RO_EXEC);
        program_region(1, Some(domain.stack), RAM_RW_XN | LOW_SUBREGION_DISABLED);
        program_region(2, domain.arena, RAM_RW_XN);
        write(MPU_CTRL, 0b101); // privileged accesses also use the default map
    }
    barrier::dsb();
    let level = u32::from(domain.is_some());
    unsafe {
        asm!(
            "mrs {control}, control",
            "bic {control}, {control}, #1",
            "orr {control}, {control}, {level}",
            "msr control, {control}",
            "isb",
            control = out(reg) _,
            level = in(reg) level,
            options(nostack),
        )
    };
}

impl Domain {
    fn contains(&self, address: usize, bytes: usize) -> bool {
        address >= self.stack.base + self.stack.bytes / 8
            && address.checked_add(bytes).is_some_and(|end| end <= self.stack.base + self.stack.bytes)
    }

    fn frame(&self, psp: usize, exc_return: u32) -> Option<*mut u32> {
        let words = match exc_return {
            arch::THREAD_PSP => arch::BASIC_WORDS,
            arch::THREAD_PSP_FP => arch::BASIC_WORDS + arch::LOW_FP_WORDS,
            _ => return None,
        };
        let bytes = words * size_of::<u32>();
        if psp % 8 != 0 || !self.contains(psp, bytes) {
            return None;
        }
        let frame = psp as *mut u32;
        let xpsr = unsafe { frame.add(7).read_volatile() };
        let padding = if xpsr & (1 << 9) == 0 { 0 } else { size_of::<u32>() };
        if (xpsr & ((1 << 24) | 0x1ff)) != (1 << 24) || !self.contains(psp, bytes + padding) {
            return None;
        }
        Some(frame)
    }

    fn saved_frame(&self, saved_sp: usize) -> Option<*mut u32> {
        if saved_sp % 4 != 0 || !self.contains(saved_sp, size_of::<u32>()) {
            return None;
        }
        let token = unsafe { (saved_sp as *const u32).read_volatile() };
        let words = arch::SOFTWARE_WORDS + if token == arch::THREAD_PSP_FP { arch::HIGH_FP_WORDS } else { 0 };
        self.frame(saved_sp.checked_add(words * size_of::<u32>())?, token)
    }
}

fn retire(scheduler: &mut Scheduler, domain: &mut Domain, exit: Exit) {
    domain.exit = Some(exit);
    domain.pending_receive = false;
    scheduler.finish();
    if let Some(observer) = domain.completion {
        let _ = scheduler.notify_thread(observer, None);
    }
    arch::request_switch();
}

#[unsafe(no_mangle)]
extern "C" fn hepha_check_user_save(psp: usize, exc_return: u32) -> u32 {
    locked(|scheduler, cs| {
        let current = scheduler.running().expect("user task context");
        let mut domains = DOMAINS.borrow(cs).borrow_mut();
        let domain = domains[current.index()].as_mut().expect("user task domain");
        if domain.exit.is_some() {
            return 0;
        }
        let words = arch::SOFTWARE_WORDS
            + if exc_return == arch::THREAD_PSP_FP { arch::HIGH_FP_WORDS } else { 0 };
        let bytes = words * size_of::<u32>();
        if psp.checked_sub(bytes).is_some_and(|base| domain.contains(base, bytes))
            && domain.frame(psp, exc_return).is_some()
        {
            return 1;
        }
        retire(scheduler, domain, Exit::Fault { kind: Fault::Stack, status: 0, address: Some(psp as u32) });
        0
    })
}

pub(super) fn restore_context(
    scheduler: &mut Scheduler, cs: &CriticalSection, previous: Option<Thread>, sp: usize,
) {
    let current = scheduler.running().expect("selected task");
    let mut domains = DOMAINS.borrow(cs).borrow_mut();
    let was_user = previous.is_some_and(|old| domains[old.index()].is_some());
    let domain = &mut domains[current.index()];
    if let Some(domain) = domain {
        let frame = domain.saved_frame(sp).expect("kernel-saved user frame");
        if domain.pending_receive {
            let outcome = scheduler.delivery(current).ok_or(Error::TimedOut);
            answer(frame, outcome);
            domain.pending_receive = false;
        }
    }
    if previous != Some(current) && (was_user || domain.is_some()) {
        install(*domain);
    }
}

const END: u32 = 0;
const YIELD: u32 = 1;
const SLEEP: u32 = 2;
const SEND: u32 = 3;
const RECEIVE: u32 = 4;
const WAIT_NOTIFICATION: u32 = 5;
#[cfg(feature = "phase3-protected")]
const INFERENCE: u32 = 6;

#[cfg(feature = "phase3-protected")]
#[derive(Clone, Copy)]
#[repr(C)]
pub struct InferenceCommand {
    pub token: u32,
    pub unit: u32,
    pub margin: u32,
}

#[cfg(feature = "phase3-protected")]
#[repr(u32)]
pub enum InferenceOp {
    Claim,
    Begin,
    Checkpoint,
    Resume,
    Finish,
    Clock,
}

#[cfg(feature = "phase3-protected")]
pub fn inference(op: InferenceOp, request: &InferenceCommand) -> Result<u32, Error> {
    call(INFERENCE, op as u32, (request as *const InferenceCommand) as u32)
}

fn call(mut service: u32, mut arg: u32, extra: u32) -> Result<u32, Error> {
    unsafe { asm!("svc #0", inout("r0") service, inout("r1") arg, in("r2") extra) };
    match service {
        0 => Ok(arg),
        1 => Err(Error::Denied),
        2 => Err(Error::TimedOut),
        4 => Err(Error::Full),
        _ => Err(Error::Invalid),
    }
}

pub extern "C" fn exit() -> ! {
    let _ = call(END, 0, 0);
    loop {
        core::hint::spin_loop();
    }
}

pub fn yield_now() {
    let _ = call(YIELD, 0, 0);
}

pub fn sleep(ticks: u32) -> Result<(), Error> {
    call(SLEEP, ticks, 0).map(|_| ())
}

pub fn send(grant: u32, value: u32) -> Result<(), Error> {
    call(SEND, grant, value).map(|_| ())
}

pub fn receive(grant: u32, ticks: u32) -> Result<u32, Error> {
    call(RECEIVE, grant, ticks)
}

pub fn wait_notification() {
    let _ = call(WAIT_NOTIFICATION, 0, 0);
}

fn answer(frame: *mut u32, result: Result<u32, Error>) {
    let (code, value) = match result {
        Ok(value) => (0, value),
        Err(error) => (error as u32, 0),
    };
    unsafe {
        frame.write_volatile(code);
        frame.add(1).write_volatile(value);
    }
}

#[cfg(feature = "phase3-protected")]
fn inference_service(psp: usize, exc_return: u32) -> bool {
    let dispatch = locked(|scheduler, cs| {
        let current = scheduler.running()?;
        let domains = DOMAINS.borrow(cs).borrow();
        let domain = domains[current.index()].as_ref()?;
        let frame = domain.frame(psp, exc_return)?;
        let [service, op, address] = core::array::from_fn(|i| unsafe { frame.add(i).read_volatile() });
        if service != INFERENCE {
            return None;
        }
        let Some(arena) = domain.arena.filter(|_| domain.inference_workspace != 0) else {
            return Some((frame, Err(Error::Denied)));
        };
        let address = address as usize;
        if address % align_of::<InferenceCommand>() != 0 || address < arena.base
            || !address.checked_add(size_of::<InferenceCommand>()).is_some_and(|end| end <= arena.base+arena.bytes)
        {
            return Some((frame, Err(Error::Invalid)));
        }
        let request = unsafe { (address as *const InferenceCommand).read_volatile() };
        Some((frame, Ok((current, domain.inference_workspace, op, request))))
    });
    if let Some((frame, request)) = dispatch {
        // Still in SVC, so PendSV cannot switch the caller before its result is written.
        answer(frame, request.and_then(|(current, bytes, op, cmd)| {
            super::coordination::protected_inference(current, bytes, op, cmd)
        }));
        return true;
    }
    false
}

#[unsafe(no_mangle)]
extern "C" fn hepha_user_service(psp: usize, exc_return: u32) {
    #[cfg(feature = "phase3-protected")]
    if inference_service(psp, exc_return) {
        return;
    }
    locked(|scheduler, cs| {
        let current = scheduler.running().expect("syscall from a thread");
        let mut domains = DOMAINS.borrow(cs).borrow_mut();
        let domain = domains[current.index()].as_mut().expect("syscall from user mode");
        let Some(frame) = domain.frame(psp, exc_return) else {
            retire(scheduler, domain, Exit::Fault { kind: Fault::Stack, status: 0,
                address: Some(psp as u32) });
            return;
        };
        let [service, arg, extra] = core::array::from_fn(|index| unsafe { frame.add(index).read_volatile() });
        let result = match service {
            END => {
                retire(scheduler, domain, Exit::Returned);
                return;
            }
            SLEEP if arg > i32::MAX as u32 => Err(Error::Invalid),
            YIELD | SLEEP if service == YIELD || arg == 0 => {
                scheduler.yield_now();
                request_if_needed(scheduler);
                Ok(0)
            }
            SLEEP => {
                scheduler.sleep(arg);
                arch::request_switch();
                Ok(0)
            }
            SEND => match domain.mailboxes.get(arg as usize).copied().flatten() {
                Some(MailboxGrant::Send(mailbox) | MailboxGrant::ReadWrite(mailbox)) => {
                    if mailbox.send_locked(scheduler, cs, extra) { Ok(0) } else { Err(Error::Full) }
                }
                _ => Err(Error::Denied),
            },
            RECEIVE => match domain.mailboxes.get(arg as usize).copied().flatten() {
                Some(MailboxGrant::Receive(mailbox) | MailboxGrant::ReadWrite(mailbox)) => {
                    if extra != WAIT_FOREVER && extra > i32::MAX as u32 {
                        Err(Error::Invalid)
                    } else if let Some(value) = mailbox.pop_locked(cs) {
                        Ok(value)
                    } else if extra == 0 {
                        Err(Error::TimedOut)
                    } else {
                        scheduler.wait(mailbox.channel(), (extra != WAIT_FOREVER).then_some(extra));
                        domain.pending_receive = true;
                        arch::request_switch();
                        return;
                    }
                }
                _ => Err(Error::Denied),
            },
            WAIT_NOTIFICATION => {
                if scheduler.take_notification().is_some() {
                    domain.pending_receive = true;
                    arch::request_switch();
                    return;
                }
                Ok(0)
            }
            _ => Err(Error::Invalid),
        };
        answer(frame, result);
    });
}

#[unsafe(no_mangle)]
extern "C" fn hepha_task_fault(exc_return: u32, kind: u32) {
    let (kind, mask) = match kind {
        0 => (Fault::Memory, 0xff),
        1 => (Fault::Bus, 0xff00),
        _ => (Fault::Usage, 0xffff_0000),
    };
    let status = read(SCB_CFSR) & mask;
    assert!(matches!(exc_return, arch::THREAD_PSP | arch::THREAD_PSP_FP)
            && status != 0 && status & (1 << 10) == 0, "unattributed processor fault");
    let address = match kind {
        Fault::Memory if status & (1 << 7) != 0 => Some(read(SCB_MMFAR)),
        Fault::Bus if status & (1 << 15) != 0 => Some(read(SCB_BFAR)),
        _ => None,
    };
    locked(|scheduler, cs| {
        let thread = scheduler.running().expect("processor fault in a thread");
        let mut domains = DOMAINS.borrow(cs).borrow_mut();
        let domain = domains[thread.index()].as_mut().expect("processor fault in a privileged task");
        assert!(domain.exit.is_none(), "fault while retiring a user task");
        write(SCB_CFSR, status); // W1C for the captured fault class
        retire(scheduler, domain, Exit::Fault { kind, status, address });
    });
}

global_asm!(
    ".syntax unified",
    ".thumb",
    ".section .text.hepha_user_exceptions, \"ax\", %progbits",
    ".global SVCall",
    ".thumb_func",
    "SVCall:",
    "mrs r0, psp",
    "mov r1, lr",
    "b hepha_user_service",
    ".global MemoryManagement",
    ".thumb_func",
    "MemoryManagement:",
    "mov r0, lr",
    "movs r1, #0",
    "b hepha_task_fault",
    ".global BusFault",
    ".thumb_func",
    "BusFault:",
    "mov r0, lr",
    "movs r1, #1",
    "b hepha_task_fault",
    ".global UsageFault",
    ".thumb_func",
    "UsageFault:",
    "mov r0, lr",
    "movs r1, #2",
    "b hepha_task_fault",
);
