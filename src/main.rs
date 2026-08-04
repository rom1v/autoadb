/*
 * Copyright (C) 2019 Romain Vimont
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

mod adb_monitor;
mod byte_buffer;

use crate::adb_monitor::{AdbMonitor, AdbMonitorCallback, DeviceState};
use std::process::Command;

use clap::Parser;

struct AutoAdb {
    command: Vec<String>,
    state: DeviceState,
    usb_only: bool,
    tcp_only: bool,
    serials: Vec<String>,
}

impl AdbMonitorCallback for AutoAdb {
    fn on_device_state_changed(&self, serial: &str, state: DeviceState) {
        if self.state != state {
            return;
        }

        let is_tcp = serial.contains(":") || serial.ends_with("._tcp");
        if (self.usb_only && is_tcp) || (self.tcp_only && !is_tcp) {
            return;
        }
        if !self.serials.is_empty() && !self.serials.contains(&serial.to_string()){
            return;
        }
        
        let cmd = self
            .command
            .iter()
            .map(|value| {
                // replace any {} parameter by the actual serial
                if "{}" == value {
                    serial.to_string()
                } else {
                    value.to_string()
                }
            })
            .collect::<Vec<_>>();

        println!("Detected device {}: {:?}", serial, state);

        let process = Command::new(&cmd[0])
            .env("ANDROID_SERIAL", serial)
            .args(cmd.iter().skip(1))
            .spawn();

        if let Err(err) = process {
            eprintln!("Could not execute `{}`: {}", cmd.join(" "), err);
        }
    }
}

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Cli {
    /// Device state to watch for
    /// 
    /// Please note that `offline` will not trigger for devices
    /// that were never connected while autoadb was running.
    #[arg(value_enum, long, value_name = "STATE", default_value_t = DeviceState::Device)]
    on: DeviceState,

    /// Do not run the command for devices already in the target state when autoadb starts
    #[arg(short, long)]
    ignore_initial: bool,

    /// Only monitor USB devices
    #[arg(short, long, conflicts_with = "tcp_only")]
    usb_only: bool,

    /// Only monitor TCP/IP devices
    #[arg(short, long)]
    tcp_only: bool,

    /// Filter by device serial(s), accepts a comma-separated list, can be repeated
    #[arg(short, long, value_delimiter = ',')]
    serial: Vec<String>,

    /// Command to execute when a device enters the given state
    /// 
    /// "{}" in the arguments will be replaced with the device serial.
    /// The `ANDROID_SERIAL` environment variable will also be set to
    /// the device serial for this command.
    #[arg(required = true, num_args = 1.., trailing_var_arg = true)]
    command: Vec<String>,
}

fn main() {
    let cli = Cli::parse();

    let auto_adb = AutoAdb { 
        command: cli.command,
        state: cli.on,
        usb_only: cli.usb_only,
        tcp_only: cli.tcp_only,
        serials: cli.serial
    };
    let mut adb_monitor = AdbMonitor::new(Box::new(auto_adb), cli.ignore_initial);
    adb_monitor.monitor();
}
