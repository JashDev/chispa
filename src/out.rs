//! Output modes. Humans get progress lines; agents (`--json`) get exactly one JSON object on
//! stdout per command, so every human line goes through `say!`, which is silent in JSON mode.

use std::sync::atomic::{AtomicBool, Ordering};

static JSON: AtomicBool = AtomicBool::new(false);

pub fn set_json(on: bool) {
    JSON.store(on, Ordering::Relaxed);
}

pub fn json() -> bool {
    JSON.load(Ordering::Relaxed)
}

/// `println!` for humans: nothing in `--json` mode.
#[macro_export]
macro_rules! say {
    ($($t:tt)*) => {
        if !$crate::out::json() {
            println!($($t)*);
        }
    };
}
