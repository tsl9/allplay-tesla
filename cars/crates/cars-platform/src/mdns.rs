// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/discovery/DesktopBonjour.kt).

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cars_core::Closeable;
use mdns_sd::{IfKind, RecvTimeoutError, ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::{Mdns, MdnsEvent, MdnsService};

/// The first goodbye leaves within milliseconds of an unregister; this leaves it room on a busy machine.
const FIRST_GOODBYE_MILLIS: u64 = 300;
/// mdns-sd repeats a goodbye 120 ms after the first; the daemon stays up long enough to send it.
const GOODBYE_REPEAT_MILLIS: u64 = 250;
const BROWSE_POLL_MILLIS: u64 = 100;

/// [`Mdns`] on the mdns-sd crate. Each advertisement and each browse runs its own daemon, so one
/// instance name can be published once per address, each limited to its address's interface.
#[derive(Clone, Copy, Debug)]
pub struct MdnsSd {
    port: u16,
}

impl MdnsSd {
    pub fn new() -> Self {
        Self::with_port(mdns_sd::MDNS_PORT)
    }

    /// Publisher and browser must share the port; anything but 5353 is for tests.
    pub fn with_port(port: u16) -> Self {
        Self { port }
    }

    fn daemon(&self) -> io::Result<ServiceDaemon> {
        ServiceDaemon::new_with_port(self.port).map_err(to_io)
    }
}

impl Default for MdnsSd {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) fn open() -> io::Result<Arc<dyn Mdns>> {
    Ok(Arc::new(MdnsSd::new()))
}

fn to_io(error: mdns_sd::Error) -> io::Error {
    io::Error::other(format!("mDNS: {error}"))
}

fn qualified(service_type: &str) -> String {
    let trimmed = service_type.trim_end_matches('.');
    if trimmed.ends_with(".local") {
        format!("{trimmed}.")
    } else {
        format!("{trimmed}.local.")
    }
}

fn host_name(instance_name: &str) -> String {
    let label: String = instance_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(50)
        .collect();
    let label = label.trim_matches('-');
    if label.is_empty() {
        "cars.local.".to_owned()
    } else {
        format!("cars-{label}.local.")
    }
}

fn shutdown(daemon: &ServiceDaemon) {
    let _ = daemon.shutdown();
}

impl Mdns for MdnsSd {
    fn advertise(&self, service: &MdnsService) -> io::Result<Box<dyn Closeable>> {
        let daemon = self.daemon()?;
        match register(&daemon, service) {
            Ok(fullname) => Ok(Box::new(MdnsAdvertisement {
                daemon,
                fullname,
                closed: AtomicBool::new(false),
            })),
            Err(error) => {
                shutdown(&daemon);
                Err(error)
            }
        }
    }

    fn browse(
        &self,
        service_type: &str,
        on_event: Arc<dyn Fn(MdnsEvent) + Send + Sync>,
    ) -> io::Result<Box<dyn Closeable>> {
        let daemon = self.daemon()?;
        let ty = qualified(service_type);
        let events = match daemon.browse(&ty) {
            Ok(events) => events,
            Err(error) => {
                shutdown(&daemon);
                return Err(to_io(error));
            }
        };
        let closed = Arc::new(AtomicBool::new(false));
        let running = closed.clone();
        let spawned = std::thread::Builder::new()
            .name("mdns-browse".to_owned())
            .spawn(move || {
                while !running.load(Ordering::SeqCst) {
                    match events.recv_timeout(Duration::from_millis(BROWSE_POLL_MILLIS)) {
                        Ok(event) => {
                            if let Some(event) = map_event(event)
                                && !running.load(Ordering::SeqCst)
                            {
                                on_event(event);
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            });
        if let Err(error) = spawned {
            shutdown(&daemon);
            return Err(error);
        }
        Ok(Box::new(MdnsBrowse { daemon, ty, closed }))
    }
}

fn register(daemon: &ServiceDaemon, service: &MdnsService) -> io::Result<String> {
    let interfaces: Vec<IfKind> = service.addresses.iter().map(|address| IfKind::Addr(*address)).collect();
    if !interfaces.is_empty() {
        daemon.disable_interface(IfKind::All).map_err(to_io)?;
        daemon.enable_interface(interfaces.clone()).map_err(to_io)?;
    }
    let txt: Vec<(&str, &str)> = service
        .txt
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let mut info = ServiceInfo::new(
        &qualified(&service.service_type),
        &service.instance_name,
        &host_name(&service.instance_name),
        &service.addresses[..],
        service.port,
        &txt[..],
    )
    .map_err(to_io)?;
    if interfaces.is_empty() {
        info = info.enable_addr_auto();
    } else {
        info.set_interfaces(interfaces);
    }
    let fullname = info.get_fullname().to_owned();
    daemon.register(info).map_err(to_io)?;
    Ok(fullname)
}

fn map_event(event: ServiceEvent) -> Option<MdnsEvent> {
    match event {
        ServiceEvent::ServiceResolved(service) => {
            let mut addresses: Vec<_> = service.get_addresses().iter().map(|ip| ip.to_ip_addr()).collect();
            addresses.sort();
            addresses.dedup();
            Some(MdnsEvent::Resolved {
                name: mdns_sd::instance_name_unescaped(service.get_fullname()),
                addresses,
                port: service.get_port(),
            })
        }
        ServiceEvent::ServiceRemoved(_, fullname) => Some(MdnsEvent::Removed {
            name: mdns_sd::instance_name_unescaped(&fullname),
        }),
        _ => None,
    }
}

struct MdnsAdvertisement {
    daemon: ServiceDaemon,
    fullname: String,
    closed: AtomicBool,
}

impl Closeable for MdnsAdvertisement {
    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(status) = self.daemon.unregister(&self.fullname) {
            let _ = status.recv_timeout(Duration::from_millis(FIRST_GOODBYE_MILLIS));
        }
        let daemon = self.daemon.clone();
        let spawned = std::thread::Builder::new()
            .name("mdns-goodbye".to_owned())
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(GOODBYE_REPEAT_MILLIS));
                shutdown(&daemon);
            });
        if spawned.is_err() {
            shutdown(&self.daemon);
        }
    }
}

impl Drop for MdnsAdvertisement {
    fn drop(&mut self) {
        self.close();
    }
}

struct MdnsBrowse {
    daemon: ServiceDaemon,
    ty: String,
    closed: Arc<AtomicBool>,
}

impl Closeable for MdnsBrowse {
    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.daemon.stop_browse(&self.ty);
        shutdown(&self.daemon);
    }
}

impl Drop for MdnsBrowse {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Instant;

    use super::*;

    #[test]
    fn qualifies_a_bare_service_type() {
        assert_eq!("_airplay._tcp.local.", qualified("_airplay._tcp"));
        assert_eq!("_airplay._tcp.local.", qualified("_airplay._tcp.local."));
        assert_eq!("_airplay._tcp.local.", qualified("_airplay._tcp.local"));
    }

    #[test]
    fn derives_a_host_name_from_the_instance_name() {
        assert_eq!("cars-Living-room.local.", host_name("Living room"));
        assert_eq!("cars.local.", host_name("  "));
    }

    fn wait_for(
        events: &crossbeam_channel::Receiver<MdnsEvent>,
        matches: impl Fn(&MdnsEvent) -> bool,
    ) -> Option<MdnsEvent> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match events.recv_timeout(left) {
                Ok(event) if matches(&event) => return Some(event),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
        None
    }

    // Needs multicast on the loopback interface; set CARS_NO_MULTICAST where it is unavailable.
    #[test]
    fn a_second_instance_resolves_a_registered_service_and_sees_its_goodbye() {
        if std::env::var_os("CARS_NO_MULTICAST").is_some() {
            return;
        }
        let port = 40_000 + u16::try_from(std::process::id() % 20_000).unwrap();
        let publisher = MdnsSd::with_port(port);
        let browser = MdnsSd::with_port(port);
        let (sender, events) = crossbeam_channel::unbounded();
        let browse = browser
            .browse(
                "_cars-test._tcp",
                Arc::new(move |event| {
                    let _ = sender.send(event);
                }),
            )
            .unwrap();
        let advertisement = publisher
            .advertise(&MdnsService {
                service_type: "_cars-test._tcp".to_owned(),
                instance_name: "Cars test".to_owned(),
                port: 47126,
                txt: vec![("flags".to_owned(), "0x4".to_owned())],
                addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
            })
            .unwrap();

        let found = wait_for(
            &events,
            |event| matches!(event, MdnsEvent::Resolved { name, .. } if name == "Cars test"),
        );
        match found {
            Some(MdnsEvent::Resolved { addresses, port, .. }) => {
                assert_eq!(47126, port);
                assert!(addresses.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)), "{addresses:?}");
            }
            other => panic!("service not resolved: {other:?}"),
        }

        let started = Instant::now();
        advertisement.close();
        let millis = started.elapsed().as_millis();
        assert!(millis <= 400, "closing took {millis} ms");
        let removed = wait_for(
            &events,
            |event| matches!(event, MdnsEvent::Removed { name } if name == "Cars test"),
        );
        assert!(removed.is_some(), "no goodbye seen");
        browse.close();
    }
}
