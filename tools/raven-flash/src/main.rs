// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! `raven-flash` standalone RavenBSD image composer, inspector and protected
//! SD card flasher.

#![deny(unsafe_code)]

mod cli;
mod tui;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match cli::parse_args(&args).and_then(cli::execute) {
        Ok(()) => cli::EXIT_OK,
        Err(error) => {
            if !error.message.is_empty() {
                eprintln!("raven-flash: {}", error.message);
            }
            error.code
        }
    };
    if code != cli::EXIT_OK {
        std::process::exit(i32::from(code));
    }
}
