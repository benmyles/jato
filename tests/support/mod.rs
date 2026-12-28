use std::process::{Command, Output};

/// A parallel fixture can fork during a binary replacement and briefly
/// inherit the writer until exec. Retry only a refused launch. A test
/// that started, even one that failed, must never be repeated here.
pub fn output(cmd: &mut Command) -> Output {
    for attempt in 0..40 {
        match cmd.output() {
            Ok(out) => return out,
            Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) && attempt < 39 => {
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(err) => panic!("could not launch {:?}: {err}", cmd.get_program()),
        }
    }
    unreachable!()
}
