// SPDX-License-Identifier: BSD-3-Clause
// Copyright (c) 2026, Bo Maryniuk and RavenBSD contributors

//! A normal `std` Rust program used by the RavenBSD SDK tutorial.
//!
//! It reads its configuration and data files from the target filesystem
//! through the Rust standard library, then prints a short greeting.

use std::env;
use std::fs;
use std::process::ExitCode;

const CONFIG_PATH: &str = "/etc/raven-demo.conf";
const DATA_PATH: &str = "/usr/share/raven-demo/message.txt";

fn parse_config(text: &str) -> (String, String) {
    let mut greeting = String::from("Hello from RavenBSD");
    let mut mode = String::from("default");
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"').to_owned();
        match key.trim() {
            "RAVEN_DEMO_GREETING" | "greeting" => greeting = value,
            "RAVEN_DEMO_MODE" | "mode" => mode = value,
            _ => {}
        }
    }
    (greeting, mode)
}

fn main() -> ExitCode {
    let name = env::args().skip(1).next().unwrap_or_else(|| "RavenBSD".into());
    let config = match fs::read_to_string(CONFIG_PATH) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("raven-demo: cannot read {CONFIG_PATH}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let message = match fs::read_to_string(DATA_PATH) {
        Ok(message) => message,
        Err(error) => {
            eprintln!("raven-demo: cannot read {DATA_PATH}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let (greeting, mode) = parse_config(&config);
    println!("{greeting}, {name}!");
    println!("mode: {mode}");
    print!("{message}");
    ExitCode::SUCCESS
}
