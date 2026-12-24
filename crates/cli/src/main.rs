//! tauri-connector CLI — interact with Tauri apps from the terminal.

use clap::Parser;

/// `print!` and its siblings for the whole crate. Those of `std` panic when the
/// reader has gone, as after `| head`; with these a command does the rest of its
/// work and exits with its own code. Unit tests keep `std`'s, whose output the
/// test harness can hide.
#[cfg(not(test))]
#[macro_use]
mod output {
    use std::io::{ErrorKind, Write};

    macro_rules! print {
        ($($text:tt)*) => { $crate::output::write(std::io::stdout(), format_args!($($text)*)) };
    }
    macro_rules! println {
        () => { print!("\n") };
        ($($text:tt)*) => { print!("{}\n", format_args!($($text)*)) };
    }
    macro_rules! eprintln {
        ($($text:tt)*) => {
            $crate::output::write(std::io::stderr(), format_args!("{}\n", format_args!($($text)*)))
        };
    }

    pub fn write(mut stream: impl Write, text: std::fmt::Arguments) {
        match stream.write_fmt(text) {
            Err(error) if error.kind() != ErrorKind::BrokenPipe => {
                panic!("cannot print: {error}")
            }
            _ => {}
        }
    }
}

mod args;
mod commands;
mod doctor;
mod help;
mod hook;
mod identity_binding;
mod inspection;
mod run;
mod skills;
mod snapshot;
mod update;
mod versions;

fn main() {
    // Build and parse Clap's command tree before entering the async dispatcher,
    // so their debug stack frames never overlap on Windows' 1 MiB main stack.
    run::run(args::Cli::parse());
}
