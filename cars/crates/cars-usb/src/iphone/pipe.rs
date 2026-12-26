// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/transport/IphoneUsbHost.kt).

use std::sync::Arc;

use parking_lot::Mutex;

use crate::{UsbEndpointDesc, UsbError, UsbInterfaceHandle, UsbPipe};

use super::configuration::{endpoint_direction, endpoint_type};

pub const USBMUX_READ_CHUNK_BYTES: usize = 65_536;

pub fn describe_usb_endpoint(endpoint: &UsbEndpointDesc) -> String {
    format!(
        "0x{:x}(direction={},type={},maxPacket={})",
        endpoint.address,
        endpoint_direction(endpoint),
        endpoint_type(endpoint),
        endpoint.max_packet_size
    )
}

#[derive(Default)]
struct PipeState {
    closed: bool,
    failure: Option<String>,
}

/// A blocking, full-duplex USBMUX pipe over the claimed USBMUX interface (port of Iap2UsbSession).
/// A None `read` result means only that its timeout elapsed. The pipe does not parse frames.
pub struct IphoneUsbPipe {
    interface: Arc<dyn UsbInterfaceHandle>,
    out_endpoint: UsbEndpointDesc,
    in_endpoint: UsbEndpointDesc,
    state: Mutex<PipeState>,
    read_lock: Mutex<()>,
    write_lock: Mutex<()>,
}

impl IphoneUsbPipe {
    pub fn new(
        interface: Arc<dyn UsbInterfaceHandle>,
        out_endpoint: UsbEndpointDesc,
        in_endpoint: UsbEndpointDesc,
    ) -> Self {
        Self {
            interface,
            out_endpoint,
            in_endpoint,
            state: Mutex::new(PipeState::default()),
            read_lock: Mutex::new(()),
            write_lock: Mutex::new(()),
        }
    }

    pub fn out_endpoint(&self) -> UsbEndpointDesc {
        self.out_endpoint
    }

    pub fn in_endpoint(&self) -> UsbEndpointDesc {
        self.in_endpoint
    }

    fn check_open(&self) -> Result<(), UsbError> {
        let state = self.state.lock();
        if let Some(failure) = &state.failure {
            return Err(UsbError::DeviceUnavailable(failure.clone()));
        }
        if state.closed {
            return Err(UsbError::DeviceUnavailable("USBMUX session is closed".to_string()));
        }
        Ok(())
    }

    fn fail_session(&self, message: String) -> UsbError {
        let mut state = self.state.lock();
        if state.closed {
            return UsbError::DeviceUnavailable("USBMUX session is closed".to_string());
        }
        if state.failure.is_none() {
            state.failure = Some(message.clone());
        }
        UsbError::DeviceUnavailable(message)
    }
}

impl UsbPipe for IphoneUsbPipe {
    fn write(&self, data: &[u8], timeout_millis: u64) -> Result<(), UsbError> {
        let _guard = self.write_lock.lock();
        self.check_open()?;
        if timeout_millis == 0 {
            return Err(UsbError::InvalidArgument("timeoutMillis must be positive".to_string()));
        }
        if data.is_empty() {
            return Ok(());
        }
        self.interface
            .bulk_out(self.out_endpoint.address, data, timeout_millis)
            .map_err(|error| match error {
                UsbError::TimedOut(_) => error,
                other => UsbError::DeviceUnavailable(format!("USBMUX write of {} bytes failed: {other}", data.len())),
            })
    }

    fn read(&self, timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
        let _guard = self.read_lock.lock();
        self.check_open()?;
        if timeout_millis == 0 {
            return Err(UsbError::InvalidArgument("timeoutMillis must be positive".to_string()));
        }
        match self
            .interface
            .bulk_in(self.in_endpoint.address, USBMUX_READ_CHUNK_BYTES, timeout_millis)
        {
            Ok(data) => Ok(data),
            Err(error) => Err(self.fail_session(format!("USBMUX read failed: {error}"))),
        }
    }

    fn close(&self) {
        {
            let mut state = self.state.lock();
            if state.closed {
                return;
            }
            state.closed = true;
        }
        self.interface.release();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    #[derive(Default)]
    struct ScriptedInterface {
        reads: Mutex<VecDeque<Result<Option<Vec<u8>>, UsbError>>>,
        writes: Mutex<Vec<(u8, Vec<u8>)>>,
        reads_from: Mutex<Vec<(u8, usize)>>,
        releases: Mutex<u32>,
    }

    impl UsbInterfaceHandle for ScriptedInterface {
        fn set_alt_setting(&self, _alternate_setting: u8) -> Result<(), UsbError> {
            Ok(())
        }

        fn bulk_out(&self, endpoint: u8, data: &[u8], _timeout_millis: u64) -> Result<(), UsbError> {
            self.writes.lock().push((endpoint, data.to_vec()));
            Ok(())
        }

        fn bulk_in(&self, endpoint: u8, max_len: usize, _timeout_millis: u64) -> Result<Option<Vec<u8>>, UsbError> {
            self.reads_from.lock().push((endpoint, max_len));
            self.reads.lock().pop_front().unwrap_or(Ok(None))
        }

        fn interrupt_in(
            &self,
            _endpoint: u8,
            _max_len: usize,
            _timeout_millis: u64,
        ) -> Result<Option<Vec<u8>>, UsbError> {
            Ok(None)
        }

        fn release(&self) {
            *self.releases.lock() += 1;
        }
    }

    fn pipe(interface: &Arc<ScriptedInterface>) -> IphoneUsbPipe {
        IphoneUsbPipe::new(
            interface.clone(),
            UsbEndpointDesc {
                address: 0x04,
                attributes: 0x02,
                max_packet_size: 512,
            },
            UsbEndpointDesc {
                address: 0x85,
                attributes: 0x02,
                max_packet_size: 512,
            },
        )
    }

    #[test]
    fn writes_and_reads_go_to_the_usbmux_endpoints() {
        let interface = Arc::new(ScriptedInterface::default());
        interface.reads.lock().push_back(Ok(Some(vec![1, 2, 3])));
        let pipe = pipe(&interface);
        pipe.write(&[9, 8], 1_000).unwrap();
        pipe.write(&[], 1_000).unwrap();
        assert_eq!(Some(vec![1, 2, 3]), pipe.read(1_000).unwrap());
        assert_eq!(None, pipe.read(1_000).unwrap());
        assert_eq!(vec![(0x04, vec![9, 8])], *interface.writes.lock());
        assert_eq!(vec![(0x85, USBMUX_READ_CHUNK_BYTES); 2], *interface.reads_from.lock());
    }

    #[test]
    fn a_failed_read_ends_the_pipe() {
        let interface = Arc::new(ScriptedInterface::default());
        interface
            .reads
            .lock()
            .push_back(Err(UsbError::DeviceUnavailable("gone".to_string())));
        let pipe = pipe(&interface);
        assert!(
            matches!(pipe.read(1_000), Err(UsbError::DeviceUnavailable(message)) if message == "USBMUX read failed: gone")
        );
        assert!(
            matches!(pipe.write(&[1], 1_000), Err(UsbError::DeviceUnavailable(message)) if message == "USBMUX read failed: gone")
        );
    }

    #[test]
    fn zero_timeouts_are_rejected() {
        let interface = Arc::new(ScriptedInterface::default());
        let pipe = pipe(&interface);
        assert!(matches!(pipe.read(0), Err(UsbError::InvalidArgument(_))));
        assert!(matches!(pipe.write(&[1], 0), Err(UsbError::InvalidArgument(_))));
    }

    #[test]
    fn close_is_idempotent_and_releases_the_interface_once() {
        let interface = Arc::new(ScriptedInterface::default());
        let pipe = pipe(&interface);
        pipe.close();
        pipe.close();
        assert_eq!(1, *interface.releases.lock());
        assert!(
            matches!(pipe.read(1_000), Err(UsbError::DeviceUnavailable(message)) if message == "USBMUX session is closed")
        );
    }

    #[test]
    fn endpoints_are_described_like_the_kotlin_log() {
        let endpoint = UsbEndpointDesc {
            address: 0x85,
            attributes: 0x02,
            max_packet_size: 512,
        };
        assert_eq!(
            "0x85(direction=128,type=2,maxPacket=512)",
            describe_usb_endpoint(&endpoint)
        );
    }
}
