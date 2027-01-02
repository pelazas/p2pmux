//! `print!`, `println!` and `eprintln!` for this crate, in place of the standard ones.
//!
//! The standard ones panic when the write fails, so `p2pmux list` into a full disk was a
//! backtrace hint and exit 101 (issue #213). A failed write to stdout is an ordinary error
//! here. A failed write to stderr has nowhere left to be reported, and is dropped.
//!
//! They shadow the standard names so that no call site can forget. Tests keep the standard
//! ones, which the test harness captures.

use std::{
    fmt::Arguments,
    io::{self, Write},
};

pub(crate) fn to_stdout(text: Arguments<'_>) {
    if let Err(error) = io::stdout().write_fmt(text) {
        to_stderr(format_args!("Error: {error}\n"));
        std::process::exit(1);
    }
}

pub(crate) fn to_stderr(text: Arguments<'_>) {
    let _ = io::stderr().write_fmt(text);
}

macro_rules! print {
    ($($arg:tt)*) => {
        $crate::output::to_stdout(format_args!($($arg)*))
    };
}

macro_rules! println {
    () => {
        $crate::output::to_stdout(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::output::to_stdout(format_args!("{}\n", format_args!($($arg)*)))
    };
}

macro_rules! eprintln {
    () => {
        $crate::output::to_stderr(format_args!("\n"))
    };
    ($($arg:tt)*) => {
        $crate::output::to_stderr(format_args!("{}\n", format_args!($($arg)*)))
    };
}
