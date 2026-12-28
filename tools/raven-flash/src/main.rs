// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! `raven-flash` standalone RavenBSD image composer, inspector and protected
//! SD card flasher.

#![deny(unsafe_code)]

mod cli;
mod device_session;
mod linux_backend;
mod tui;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Internal terminal-only operations. No image or device paths are accepted.
    if let [option, key] = args.as_slice()
        && matches!(
            option.as_str(),
            "--unmount-identified-card" | "--probe-card" | "--card-activate"
        )
    {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            std::process::exit(2);
        }
        let result = match option.as_str() {
            "--probe-card" => {
                raven_flash_core::probe_identified_card(key).map(|id| println!("{id}"))
            }
            "--unmount-identified-card" => raven_flash_core::unmount_identified_card(key)
                .map(|(key, token)| println!("{key}:{token}")),
            "--card-activate" => device_session::serve_activate(key),
            _ => unreachable!("internal helper option checked above"),
        };
        if let Err(error) = result {
            eprintln!("{error:#}");
            std::process::exit(1);
        }
        return;
    }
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
