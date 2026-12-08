//! Exercise a normal scheduled user task at the firmware's usual entry point.

use hepha_kernel::{self as kernel, Mailbox, user};

const SEED: u32 = 3;
const RETURNED: u32 = 0x5553_4552;
static OUTPUT: Mailbox = Mailbox::new();

pub fn verify() -> [u32; 4] {
    let mut config = user::Config::new(1024);
    config.arena_bytes = 64;
    config.argument = SEED;
    config.mailboxes[0] = Some(user::MailboxGrant::Send(&OUTPUT));
    config.completion = kernel::current_thread();
    let worker = user::spawn(classifier, config, 8).unwrap();
    let prediction = OUTPUT.receive();
    kernel::take_notification();
    assert_eq!(user::outcome(worker), Some(user::Exit::Returned));
    assert_eq!(prediction, crate::model::classify(SEED));
    [SEED, prediction, RETURNED, 64]
}

extern "C" fn classifier(mut arena: user::Arena, seed: u32) {
    let output = &mut arena.bytes()[..4];
    output.copy_from_slice(&crate::model::classify(seed).to_le_bytes());
    user::sleep(1).unwrap();
    let value = u32::from_le_bytes(output.try_into().unwrap());
    user::send(0, value).unwrap();
}
