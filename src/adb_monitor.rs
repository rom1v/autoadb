// Copied from gnirehtet/relay-rust/src/adb_monitor.rs and modified
/*
 * Copyright (C) 2017 Genymobile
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

use crate::byte_buffer::ByteBuffer;
use indexmap::IndexMap;
use log::*;
use std::io::{self, Write};
use std::net::{SocketAddr, TcpStream};
use std::process;
use std::str;
use std::thread;
use std::time::Duration;
use clap::ValueEnum;

const TAG: &str = "AdbMonitor";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DeviceState{
    Unknown,
    Offline,
    Recovery,
    Sideload,
    Bootloader,
    Unauthorized,
    Authorizing,
    Connecting,
    Device,
}

pub trait AdbMonitorCallback {
    fn on_device_state_changed(&self, serial: &str, state: DeviceState);
}

impl<F> AdbMonitorCallback for F
where
    F: Fn(&str, DeviceState),
{
    fn on_device_state_changed(&self, serial: &str, state: DeviceState) {
        self(serial, state);
    }
}

pub struct AdbMonitor {
    callback: Box<dyn AdbMonitorCallback>,
    buf: ByteBuffer,
    devices: IndexMap<String, DeviceState>,
    skip_first_packet_callback: bool,
}

impl AdbMonitor {
    const TRACK_DEVICES_REQUEST: &'static [u8] = b"0012host:track-devices";
    const BUFFER_SIZE: usize = 1024;
    const RETRY_DELAY_ADB_DAEMON_OK: u64 = 1000;
    const RETRY_DELAY_ADB_DAEMON_KO: u64 = 5000;

    pub fn new(callback: Box<dyn AdbMonitorCallback>, skip_first_packet_callback: bool) -> Self {
        Self {
            callback,
            buf: ByteBuffer::new(Self::BUFFER_SIZE),
            devices: IndexMap::new(),
            skip_first_packet_callback,
        }
    }

    pub fn monitor(&mut self) {
        loop {
            if let Err(err) = self.track_devices() {
                error!(target: TAG, "Failed to monitor adb devices: {}", err);
                Self::repair_adb_daemon();
            }
        }
    }

    fn track_devices(&mut self) -> io::Result<()> {
        self.buf.reset();
        
        let adbd_addr = SocketAddr::from(([127, 0, 0, 1], 5037));
        let mut stream = TcpStream::connect(adbd_addr)?;
        self.track_devices_on_stream(&mut stream)
    }

    fn track_devices_on_stream(&mut self, stream: &mut TcpStream) -> io::Result<()> {
        stream.write_all(Self::TRACK_DEVICES_REQUEST)?;
        if self.consume_okay(stream)? {
            let mut is_first = true;
            loop {
                let packet = self.next_packet(stream)?;
                self.handle_packet(packet.as_str(), self.skip_first_packet_callback && is_first);
                is_first = false;
            }
        }
        Ok(())
    }

    fn consume_okay(&mut self, stream: &mut TcpStream) -> io::Result<bool> {
        while self.buf.peek().len() < 4 {
            self.buf.read_from(stream)?;
        }
        let ok = b"OKAY" == &self.buf.peek()[0..4];
        self.buf.consume(4);
        Ok(ok)
    }

    fn read_packet(buf: &mut ByteBuffer) -> io::Result<Option<String>> {
        let packet_length = Self::available_packet_length(buf.peek())?;
        if let Some(len) = packet_length {
            // retrieve the content and consume the packet
            let data = Self::binary_to_string(&buf.peek()[4..len])?;
            buf.consume(len);
            Ok(Some(data))
        } else {
            Ok(None)
        }
    }

    fn next_packet(&mut self, stream: &mut TcpStream) -> io::Result<String> {
        loop {
            let packet = Self::read_packet(&mut self.buf)?;
            if let Some(packet) = packet {
                return Ok(packet);
            } else {
                self.fill_buffer_from(stream)?;
            }
        }
    }

    fn fill_buffer_from(&mut self, stream: &mut TcpStream) -> io::Result<()> {
        match self.buf.read_from(stream) {
            Ok(false) => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "ADB daemon closed the track-devices connexion",
            )),
            Ok(_) => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn available_packet_length(input: &[u8]) -> io::Result<Option<usize>> {
        if input.len() < 4 {
            Ok(None)
        } else {
            // each packet contains 4 bytes representing the String length in hexa, followed by a
            // list of device information;
            // each line contains: the device serial, `\t', the state, '\n'
            // for example:
            // "00360123456789abcdef\tdevice\nfedcba9876543210\tunauthorized\n":
            //  - 0036 indicates that the data is 0x36 (54) bytes length
            //  - the device with serial 0123456789abcdef is connected
            //  - the device with serial fedcba9876543210 is unauthorized
            let len = Self::parse_length(&input[0..4])?;
            if len > Self::BUFFER_SIZE as u32 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Packet size should not be that big: {}", len),
                ));
            }
            if input.len() - 4usize >= len as usize {
                Ok(Some(4usize + len as usize))
            } else {
                // not enough data
                Ok(None)
            }
        }
    }

    fn handle_packet(&mut self, packet: &str, suppress_callback: bool) {
        let new_devices = self.parse_devices(packet);
        
        if !suppress_callback {
            for (serial, state) in &new_devices {
                let existing_state = self.devices.get(serial);
                if existing_state != Some(state) && !(existing_state.is_none() && *state == DeviceState::Offline) {
                    self.callback.on_device_state_changed(serial.as_str(), *state);
                }
            }
        }
            
        self.devices = new_devices;
    }

    fn parse_devices(&self, packet: &str) -> IndexMap<String, DeviceState> {
        packet.lines().filter_map(|line| {
            let mut parts = line.split_whitespace();
            
            let serial = parts.next()?;
            let state_str = parts.next()?;
            
            let state = match state_str {
                "offline"      => DeviceState::Offline,
                "recovery"     => DeviceState::Recovery,
                "sideload"     => DeviceState::Sideload,
                "bootloader"   => DeviceState::Bootloader,
                "unauthorized" => DeviceState::Unauthorized,
                "authorizing"  => DeviceState::Authorizing,
                "connecting"   => DeviceState::Connecting,
                "device"       => DeviceState::Device,
                _              => DeviceState::Unknown,
            };

            Some((serial.to_string(), state))
        }).collect()
    }

    fn parse_length(data: &[u8]) -> io::Result<u32> {
        assert!(data.len() == 4, "Invalid length field value");
        let hexa = str::from_utf8(data).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Cannot read hexa length as UTF-8 ({})", err),
            )
        })?;
        u32::from_str_radix(hexa, 0x10).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Cannot parse hexa length ({})", err),
            )
        })
    }

    fn repair_adb_daemon() {
        if Self::start_adb_daemon() {
            thread::sleep(Duration::from_millis(Self::RETRY_DELAY_ADB_DAEMON_OK));
        } else {
            thread::sleep(Duration::from_millis(Self::RETRY_DELAY_ADB_DAEMON_KO));
        }
    }

    fn start_adb_daemon() -> bool {
        info!(target: TAG, "Restarting adb daemon");
        match process::Command::new("adb")
            .args(&["start-server"])
            .status()
        {
            Ok(exit_status) => {
                if exit_status.success() {
                    true
                } else {
                    error!(
                        target: TAG,
                        "Could not restart adb daemon (exited on error)"
                    );
                    false
                }
            }
            Err(err) => {
                error!(target: TAG, "Could not restart adb daemon: {}", err);
                false
            }
        }
    }

    fn binary_to_string(data: &[u8]) -> io::Result<String> {
        let raw_content = data.to_vec();
        let content = String::from_utf8(raw_content);
        if let Ok(content) = content {
            Ok(content)
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Track-devices string is not valid UTF-8",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn test_read_valid_packet() {
        let mut buf = ByteBuffer::new(64);
        let raw = "00180123456789ABCDEF\tdevice\n".as_bytes();

        let mut cursor = io::Cursor::new(raw);
        buf.read_from(&mut cursor).unwrap();

        let packet = AdbMonitor::read_packet(&mut buf).unwrap().unwrap();
        assert_eq!("0123456789ABCDEF\tdevice\n", packet);
    }

    #[test]
    fn test_read_valid_packets() {
        let mut buf = ByteBuffer::new(64);
        let raw = "00300123456789ABCDEF\tdevice\nFEDCBA9876543210\tdevice\n".as_bytes();

        let mut cursor = io::Cursor::new(raw);
        buf.read_from(&mut cursor).unwrap();

        let packet = AdbMonitor::read_packet(&mut buf).unwrap().unwrap();
        assert_eq!(
            "0123456789ABCDEF\tdevice\nFEDCBA9876543210\tdevice\n",
            packet
        );
    }

    #[test]
    fn test_read_valid_packet_with_garbage() {
        let mut buf = ByteBuffer::new(64);
        let raw = "00180123456789ABCDEF\tdevice\ngarbage".as_bytes();

        let mut cursor = io::Cursor::new(raw);
        buf.read_from(&mut cursor).unwrap();

        let packet = AdbMonitor::read_packet(&mut buf).unwrap().unwrap();
        assert_eq!("0123456789ABCDEF\tdevice\n", packet);
    }

    #[test]
    fn test_read_short_packet() {
        let mut buf = ByteBuffer::new(64);
        let raw = "00180123456789ABCDEF\tdevi".as_bytes();

        let mut cursor = io::Cursor::new(raw);
        buf.read_from(&mut cursor).unwrap();

        let packet = AdbMonitor::read_packet(&mut buf).unwrap();
        assert!(packet.is_none());
    }

    #[test]
    fn test_handle_packet_device() {
        let serial = Rc::new(RefCell::new(None));
        let serial_clone = serial.clone();

        let mut monitor = AdbMonitor::new(Box::new(move |serial: &str, _| {
            serial_clone.replace(Some(serial.to_string()));
        }), false);
        monitor.handle_packet("0123456789ABCDEF\tdevice\n", false);

        assert_eq!("0123456789ABCDEF", serial.borrow().as_ref().unwrap());
    }

    #[test]
    fn test_handle_packet_offline() {
        let serial = Rc::new(RefCell::new(None));
        let serial_clone = serial.clone();

        let mut monitor = AdbMonitor::new(Box::new(move |serial: &str, _| {
            serial_clone.replace(Some(serial.to_string()));
        }), false);
        monitor.handle_packet("0123456789ABCDEF\toffline\n", false);

        assert!(serial.borrow().is_none());
    }

    #[test]
    fn test_multiple_connected_devices() {
        let serials = Rc::new(RefCell::new(Vec::new()));
        let serials_clone = serials.clone();

        let mut monitor = AdbMonitor::new(Box::new(move |serial: &str, _| {
            serials_clone.borrow_mut().push(serial.to_string());
        }), false);
        monitor.handle_packet("0123456789ABCDEF\tdevice\nFEDCBA9876543210\tdevice\n", false);

        let vec = serials.borrow();
        assert_eq!(2, vec.len());
        assert_eq!("0123456789ABCDEF", vec[0]);
        assert_eq!("FEDCBA9876543210", vec[1]);
    }

    #[test]
    fn test_multiple_connected_devices_with_disconnection() {
        let serials = Rc::new(RefCell::new(Vec::new()));
        let serials_clone = serials.clone();

        let mut monitor = AdbMonitor::new(Box::new(move |serial: &str, _| {
            serials_clone.borrow_mut().push(serial.to_string());
        }), false);
        monitor.handle_packet("0123456789ABCDEF\tdevice\nFEDCBA9876543210\tdevice\n", false);
        monitor.handle_packet("0123456789ABCDEF\tdevice\n", false);
        monitor.handle_packet("0123456789ABCDEF\tdevice\nFEDCBA9876543210\tdevice\n", false);

        let vec = serials.borrow();
        assert_eq!(3, vec.len());
        assert_eq!("0123456789ABCDEF", vec[0]);
        assert_eq!("FEDCBA9876543210", vec[1]);
        assert_eq!("FEDCBA9876543210", vec[2]);
    }
}
