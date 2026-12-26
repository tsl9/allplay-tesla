// SPDX-License-Identifier: GPL-3.0-only
// Original to cars; no DiPlay or ChairPlay source.

use std::sync::Arc;

use cars_usb::{UsbError, UsbHost};

pub(crate) fn open() -> Result<Arc<dyn UsbHost>, UsbError> {
    unimplemented!()
}
