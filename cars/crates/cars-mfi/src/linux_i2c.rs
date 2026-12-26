// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/LinuxI2cTransport.kt).

use std::{
    fs::OpenOptions,
    io,
    os::fd::{IntoRawFd, RawFd},
    sync::Arc,
};

use parking_lot::Mutex;

use crate::{I2cError, I2cTransport};

const MAX_MESSAGE_LENGTH: usize = 0xffff;
const I2C_RDWR: u16 = 0x0707;
const I2C_M_RD: u16 = 0x0001;

pub struct LinuxI2cTransport {
    bridge: Arc<dyn LinuxI2cBridge>,
    handle: Mutex<Option<RawFd>>,
}

impl LinuxI2cTransport {
    pub fn open(device_path: &str) -> Result<Self, I2cError> {
        Self::open_with_bridge(device_path, Arc::new(NativeLinuxI2cBridge))
    }

    fn open_with_bridge(device_path: &str, bridge: Arc<dyn LinuxI2cBridge>) -> Result<Self, I2cError> {
        if !device_path
            .strip_prefix("/dev/i2c-")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return Err(I2cError::InvalidRequest(format!(
                "I2C device path must be /dev/i2c-N: {device_path}"
            )));
        }

        let handle = bridge
            .open(device_path)
            .map_err(LinuxI2cNativeException::into_transport_error)?;
        Ok(Self {
            bridge,
            handle: Mutex::new(Some(handle)),
        })
    }

    pub fn close(&self) -> Result<(), I2cError> {
        let mut handle = self.handle.lock();
        if let Some(fd) = handle.take() {
            self.bridge
                .close(fd)
                .map_err(LinuxI2cNativeException::into_transport_error)?;
        }
        Ok(())
    }
}

impl I2cTransport for LinuxI2cTransport {
    fn transaction(&self, address_7bit: u8, write_data: &[u8], read_length: usize) -> Result<Vec<u8>, I2cError> {
        let handle = self.handle.lock();
        let fd = handle.ok_or_else(|| I2cError::DeviceUnavailable("Linux I2C transport is closed".into()))?;
        if address_7bit > 0x7f {
            return Err(I2cError::InvalidRequest(format!(
                "I2C address must be 7-bit: 0x{address_7bit:x}"
            )));
        }
        if read_length > MAX_MESSAGE_LENGTH || write_data.len() > MAX_MESSAGE_LENGTH {
            return Err(I2cError::InvalidRequest(format!(
                "I2C message length must be at most {MAX_MESSAGE_LENGTH} bytes"
            )));
        }
        if write_data.is_empty() && read_length == 0 {
            return Err(I2cError::InvalidRequest(
                "I2C transaction must read or write data".into(),
            ));
        }

        let response = self
            .bridge
            .transaction(fd, address_7bit, write_data, read_length)
            .map_err(LinuxI2cNativeException::into_transport_error)?;
        if response.len() != read_length {
            return Err(I2cError::Protocol(format!(
                "I2C backend returned {} bytes, expected {read_length}",
                response.len()
            )));
        }
        Ok(response)
    }
}

impl Drop for LinuxI2cTransport {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

trait LinuxI2cBridge: Send + Sync {
    fn open(&self, device_path: &str) -> Result<RawFd, LinuxI2cNativeException>;
    fn transaction(
        &self,
        handle: RawFd,
        address_7bit: u8,
        write_data: &[u8],
        read_length: usize,
    ) -> Result<Vec<u8>, LinuxI2cNativeException>;
    fn close(&self, handle: RawFd) -> Result<(), LinuxI2cNativeException>;
}

struct LinuxI2cNativeException {
    errno_code: i32,
    message: String,
}

impl LinuxI2cNativeException {
    fn for_operation(operation: &str, errno_code: i32) -> Self {
        let message = if errno_code == 0 {
            format!("{operation} returned an incomplete I2C transfer")
        } else {
            let error = io::Error::from_raw_os_error(errno_code).to_string();
            let suffix = format!(" (os error {errno_code})");
            let description = error.strip_suffix(&suffix).unwrap_or(&error);
            format!("{operation} failed: errno={errno_code} ({description})")
        };
        Self { errno_code, message }
    }

    fn from_io(operation: &str, error: io::Error) -> Self {
        Self::for_operation(operation, error.raw_os_error().unwrap_or(libc::EIO))
    }

    fn into_transport_error(self) -> I2cError {
        match self.errno_code {
            libc::EPERM | libc::EACCES => I2cError::PermissionDenied(self.message),
            libc::ETIMEDOUT => I2cError::TimedOut(self.message),
            libc::EREMOTEIO => I2cError::Nack(self.message),
            libc::ENOENT | libc::ENXIO | libc::EBADF | libc::EBUSY | libc::ENODEV => {
                I2cError::DeviceUnavailable(self.message)
            }
            _ => I2cError::Protocol(self.message),
        }
    }
}

// Linux UAPI layouts from linux/i2c.h and linux/i2c-dev.h.
#[repr(C)]
struct I2cMsg {
    addr: u16,
    flags: u16,
    len: u16,
    buf: *mut u8,
}

#[repr(C)]
struct I2cRdwrIoctlData {
    msgs: *mut I2cMsg,
    nmsgs: u32,
}

struct NativeLinuxI2cBridge;

impl LinuxI2cBridge for NativeLinuxI2cBridge {
    fn open(&self, device_path: &str) -> Result<RawFd, LinuxI2cNativeException> {
        loop {
            match OpenOptions::new().read(true).write(true).open(device_path) {
                Ok(file) => return Ok(file.into_raw_fd()),
                Err(error) if error.raw_os_error() == Some(libc::EINTR) => {}
                Err(error) => return Err(LinuxI2cNativeException::from_io("open", error)),
            }
        }
    }

    fn transaction(
        &self,
        handle: RawFd,
        address_7bit: u8,
        write_data: &[u8],
        read_length: usize,
    ) -> Result<Vec<u8>, LinuxI2cNativeException> {
        let mut write_bytes = write_data.to_vec();
        let mut read_bytes = Vec::new();
        read_bytes
            .try_reserve_exact(read_length)
            .map_err(|_| LinuxI2cNativeException::for_operation("I2C read buffer allocation", libc::ENOMEM))?;
        read_bytes.resize(read_length, 0);

        let mut messages = Vec::with_capacity(2);
        if !write_bytes.is_empty() {
            messages.push(I2cMsg {
                addr: address_7bit.into(),
                flags: 0,
                len: write_bytes.len() as u16,
                buf: write_bytes.as_mut_ptr(),
            });
        }
        if !read_bytes.is_empty() {
            messages.push(I2cMsg {
                addr: address_7bit.into(),
                flags: I2C_M_RD,
                len: read_length as u16,
                buf: read_bytes.as_mut_ptr(),
            });
        }
        let mut request = I2cRdwrIoctlData {
            msgs: messages.as_mut_ptr(),
            nmsgs: messages.len() as u32,
        };

        loop {
            // SAFETY: The transport holds the fd open and validates lengths before calling the
            // bridge. The request, messages and buffers remain valid for the synchronous ioctl.
            let result = unsafe { libc::ioctl(handle, I2C_RDWR.into(), &raw mut request) };
            if result == messages.len() as libc::c_int {
                return Ok(read_bytes);
            }
            if result >= 0 {
                return Err(LinuxI2cNativeException::for_operation("I2C_RDWR", 0));
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINTR) {
                return Err(LinuxI2cNativeException::from_io("I2C_RDWR", error));
            }
        }
    }

    fn close(&self, handle: RawFd) -> Result<(), LinuxI2cNativeException> {
        // SAFETY: The transport takes its owned fd out of the mutex state before closing it.
        if unsafe { libc::close(handle) } != 0 {
            return Err(LinuxI2cNativeException::from_io("close", io::Error::last_os_error()));
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct RecordingBridge {
        response: Vec<u8>,
        error: Option<(i32, &'static str)>,
        opened_path: Mutex<Option<String>>,
        request: Mutex<Option<(u8, Vec<u8>, usize)>>,
        closed_handle: Mutex<Option<RawFd>>,
    }

    impl LinuxI2cBridge for RecordingBridge {
        fn open(&self, device_path: &str) -> Result<RawFd, LinuxI2cNativeException> {
            *self.opened_path.lock() = Some(device_path.to_owned());
            Ok(7)
        }

        fn transaction(
            &self,
            _handle: RawFd,
            address_7bit: u8,
            write_data: &[u8],
            read_length: usize,
        ) -> Result<Vec<u8>, LinuxI2cNativeException> {
            *self.request.lock() = Some((address_7bit, write_data.to_vec(), read_length));
            if let Some((errno_code, message)) = self.error {
                return Err(LinuxI2cNativeException {
                    errno_code,
                    message: message.into(),
                });
            }
            Ok(self.response.clone())
        }

        fn close(&self, handle: RawFd) -> Result<(), LinuxI2cNativeException> {
            *self.closed_handle.lock() = Some(handle);
            Ok(())
        }
    }

    #[test]
    fn transaction_delegates_combined_read_and_maps_nack_before_close() {
        let bridge = Arc::new(RecordingBridge {
            response: vec![0x12, 0x34],
            ..RecordingBridge::default()
        });
        let transport = LinuxI2cTransport::open_with_bridge("/dev/i2c-2", bridge.clone()).unwrap();

        assert_eq!(transport.transaction(0x11, &[0x30], 2).unwrap(), [0x12, 0x34]);
        assert_eq!(bridge.opened_path.lock().as_deref(), Some("/dev/i2c-2"));
        assert_eq!(*bridge.request.lock(), Some((0x11, vec![0x30], 2)));

        let nack = LinuxI2cTransport::open_with_bridge(
            "/dev/i2c-1",
            Arc::new(RecordingBridge {
                error: Some((121, "remote error")),
                ..RecordingBridge::default()
            }),
        )
        .unwrap();
        assert_eq!(
            nack.transaction(0x11, &[1], 0),
            Err(I2cError::Nack("remote error".into()))
        );

        transport.close().unwrap();
        assert_eq!(*bridge.closed_handle.lock(), Some(7));
        assert_eq!(
            transport.transaction(0x11, &[1], 0),
            Err(I2cError::DeviceUnavailable("Linux I2C transport is closed".into()))
        );
    }
}
