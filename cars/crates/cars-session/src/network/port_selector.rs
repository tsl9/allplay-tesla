// SPDX-License-Identifier: GPL-3.0-only
// Derived from DiPlay (com/shilapi/xcertplay/network/AirPlayPortSelector.kt).

use std::io::{Error, ErrorKind};
use std::net::SocketAddr;
use std::ops::RangeInclusive;

use cars_core::net::{NetStack, ScopedAddress, TcpListen};

/// Ports tried, in order, after the preferred port; an ephemeral port is the last resort.
pub const FALLBACK_PORTS: RangeInclusive<u16> = 7001..=7010;

const EPHEMERAL_ATTEMPTS: usize = 4;

pub type OnFallback<'a> = &'a dyn Fn(u16, u16) -> std::io::Result<()>;

/// The Kotlin callbacks may throw; this port lets them fail with an `io::Error` instead.
pub fn no_fallback_notification(_busy_port: u16, _bound_port: u16) -> std::io::Result<()> {
    Ok(())
}

fn is_bind_error(error: &Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::AddrInUse | ErrorKind::AddrNotAvailable | ErrorKind::PermissionDenied
    )
}

fn local_port(listener: &dyn TcpListen) -> std::io::Result<u16> {
    Ok(listener.local_addr()?.port())
}

fn close_all(listeners: &[Box<dyn TcpListen>]) {
    for listener in listeners {
        listener.close();
    }
}

fn bind_port(net: &dyn NetStack, address: SocketAddr) -> std::io::Result<Box<dyn TcpListen>> {
    net.tcp_listen(address)
}

fn try_bind(net: &dyn NetStack, address: &ScopedAddress, port: u16) -> std::io::Result<Option<Box<dyn TcpListen>>> {
    match bind_port(net, address.socket_addr(port)) {
        Ok(listener) => Ok(Some(listener)),
        Err(error) if is_bind_error(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn report_fallback(
    listener: Box<dyn TcpListen>,
    preferred_port: u16,
    on_fallback: OnFallback<'_>,
) -> std::io::Result<Box<dyn TcpListen>> {
    let notified = local_port(listener.as_ref()).and_then(|port| on_fallback(preferred_port, port));
    match notified {
        Ok(()) => Ok(listener),
        Err(error) => {
            listener.close();
            Err(error)
        }
    }
}

/// Binds every address on one common port, trying the preferred port, then the fallback ports, then ephemeral ports.
pub fn bind_all(
    net: &dyn NetStack,
    addresses: &[ScopedAddress],
    preferred_port: u16,
    fallback_ports: impl IntoIterator<Item = u16>,
    on_fallback: OnFallback<'_>,
) -> std::io::Result<Vec<Box<dyn TcpListen>>> {
    if addresses.is_empty() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "At least one listener address is required",
        ));
    }
    let mut distinct: Vec<ScopedAddress> = Vec::with_capacity(addresses.len());
    for address in addresses {
        if !distinct.contains(address) {
            distinct.push(*address);
        }
    }
    let candidates: Vec<u16> = std::iter::once(preferred_port)
        .chain(fallback_ports.into_iter().filter(|port| *port != preferred_port))
        .chain(std::iter::repeat_n(0, EPHEMERAL_ATTEMPTS))
        .collect();
    'candidates: for candidate in candidates {
        let mut servers: Vec<Box<dyn TcpListen>> = Vec::with_capacity(distinct.len());
        for address in &distinct {
            let port = match servers.first() {
                Some(first) => match local_port(first.as_ref()) {
                    Ok(port) => port,
                    Err(error) => {
                        close_all(&servers);
                        return Err(error);
                    }
                },
                None => candidate,
            };
            match bind_port(net, address.socket_addr(port)) {
                Ok(listener) => servers.push(listener),
                Err(error) => {
                    close_all(&servers);
                    if is_bind_error(&error) {
                        continue 'candidates;
                    }
                    return Err(error);
                }
            }
        }
        let notified = local_port(servers[0].as_ref()).and_then(|port| {
            if preferred_port != 0 && port != preferred_port {
                on_fallback(preferred_port, port)
            } else {
                Ok(())
            }
        });
        return match notified {
            Ok(()) => Ok(servers),
            Err(error) => {
                close_all(&servers);
                Err(error)
            }
        };
    }
    Err(Error::new(
        ErrorKind::AddrInUse,
        "No common AirPlay port available for the selected interface addresses",
    ))
}

pub fn bind(
    net: &dyn NetStack,
    address: &ScopedAddress,
    preferred_port: u16,
    fallback_ports: impl IntoIterator<Item = u16>,
    on_fallback: OnFallback<'_>,
) -> std::io::Result<Box<dyn TcpListen>> {
    if let Some(listener) = try_bind(net, address, preferred_port)? {
        return Ok(listener);
    }
    for port in fallback_ports {
        if port == preferred_port {
            continue;
        }
        if let Some(listener) = try_bind(net, address, port)? {
            return report_fallback(listener, preferred_port, on_fallback);
        }
    }
    let listener = bind_port(net, address.socket_addr(0))?;
    report_fallback(listener, preferred_port, on_fallback)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use cars_core::net::OsNetStack;

    use super::*;

    const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    fn loopback() -> ScopedAddress {
        ScopedAddress::unscoped(LOOPBACK)
    }

    fn listen(net: &OsNetStack, ip: IpAddr, port: u16) -> std::io::Result<Box<dyn TcpListen>> {
        net.tcp_listen(SocketAddr::new(ip, port))
    }

    fn free_port(net: &OsNetStack) -> u16 {
        let listener = listen(net, LOOPBACK, 0).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.close();
        port
    }

    #[test]
    fn binds_preferred_port_when_free() {
        let net = OsNetStack::new();
        let preferred = free_port(&net);
        let fallback = Cell::new(None);
        let listener = bind(&net, &loopback(), preferred, [], &|busy, bound| {
            fallback.set(Some((busy, bound)));
            Ok(())
        })
        .unwrap();
        assert_eq!(listener.local_addr().unwrap().port(), preferred);
        listener.close();
        assert_eq!(fallback.get(), None);
    }

    #[test]
    fn falls_back_when_another_listener_owns_the_wildcard_port() {
        let net = OsNetStack::new();
        let factory = listen(&net, IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0).unwrap();
        let busy = factory.local_addr().unwrap().port();
        let wildcard_blocks_loopback = match listen(&net, LOOPBACK, busy) {
            Ok(listener) => {
                listener.close();
                false
            }
            Err(error) => error.kind() == ErrorKind::AddrInUse,
        };
        if wildcard_blocks_loopback {
            let alternative = free_port(&net);
            let fallback = Cell::new(None);
            let listener = bind(&net, &loopback(), busy, [busy, alternative], &|b, bound| {
                fallback.set(Some((b, bound)));
                Ok(())
            })
            .unwrap();
            assert_eq!(listener.local_addr().unwrap().port(), alternative);
            assert_eq!(fallback.get(), Some((busy, alternative)));
            listener.close();
        }
        factory.close();
    }

    #[test]
    fn falls_back_when_another_listener_owns_the_same_address() {
        let net = OsNetStack::new();
        let factory = listen(&net, LOOPBACK, 0).unwrap();
        let factory_port = factory.local_addr().unwrap().port();
        let alternative = free_port(&net);
        let fallback = Cell::new(None);
        let listener = bind(&net, &loopback(), factory_port, [alternative], &|busy, bound| {
            fallback.set(Some((busy, bound)));
            Ok(())
        })
        .unwrap();
        assert_eq!(listener.local_addr().unwrap().port(), alternative);
        assert_eq!(fallback.get(), Some((factory_port, alternative)));
        listener.close();
        factory.close();
    }

    #[test]
    fn closes_fallback_listener_when_notification_fails() {
        assert_notification_failure_closes_listener(false);
    }

    #[test]
    fn closes_ephemeral_listener_when_notification_fails() {
        assert_notification_failure_closes_listener(true);
    }

    #[test]
    fn uses_ephemeral_port_when_all_candidates_are_busy() {
        let net = OsNetStack::new();
        let first = listen(&net, LOOPBACK, 0).unwrap();
        let second = listen(&net, LOOPBACK, 0).unwrap();
        let first_port = first.local_addr().unwrap().port();
        let second_port = second.local_addr().unwrap().port();
        let listener = bind(&net, &loopback(), first_port, [second_port], &no_fallback_notification).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert_ne!(port, first_port);
        assert_ne!(port, second_port);
        assert!(port >= 1);
        listener.close();
        first.close();
        second.close();
    }

    #[test]
    fn bind_all_requires_an_address() {
        let net = OsNetStack::new();
        let error = bind_all(&net, &[], 0, FALLBACK_PORTS, &no_fallback_notification)
            .err()
            .unwrap();
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert_eq!(error.to_string(), "At least one listener address is required");
    }

    #[test]
    fn bind_all_binds_every_address_on_one_port() {
        let net = OsNetStack::new();
        let v6 = ScopedAddress::unscoped(IpAddr::V6(Ipv6Addr::LOCALHOST));
        let mut addresses = vec![loopback(), loopback()];
        if let Ok(probe) = net.tcp_listen(v6.socket_addr(0)) {
            probe.close();
            addresses.push(v6);
        }
        let preferred = free_port(&net);
        let servers = bind_all(&net, &addresses, preferred, [], &no_fallback_notification).unwrap();
        assert_eq!(servers.len(), addresses.len() - 1);
        for server in &servers {
            assert_eq!(server.local_addr().unwrap().port(), preferred);
        }
        for server in &servers {
            server.close();
        }
    }

    #[test]
    fn bind_all_moves_every_address_to_the_next_free_port_when_one_is_taken() {
        let net = OsNetStack::new();
        let factory = listen(&net, LOOPBACK, 0).unwrap();
        let busy = factory.local_addr().unwrap().port();
        let alternative = free_port(&net);
        let fallback = Cell::new(None);
        let servers = bind_all(&net, &[loopback()], busy, [alternative], &|b, bound| {
            fallback.set(Some((b, bound)));
            Ok(())
        })
        .unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].local_addr().unwrap().port(), alternative);
        assert_eq!(fallback.get(), Some((busy, alternative)));
        servers[0].close();
        factory.close();
    }

    #[test]
    fn bind_all_closes_listeners_when_notification_fails() {
        let net = OsNetStack::new();
        let factory = listen(&net, LOOPBACK, 0).unwrap();
        let selected = Cell::new(0);
        let error = bind_all(
            &net,
            &[loopback()],
            factory.local_addr().unwrap().port(),
            [],
            &|_, bound| {
                selected.set(bound);
                Err(Error::other("notification failed"))
            },
        )
        .err()
        .unwrap();
        assert_eq!(error.to_string(), "notification failed");
        listen(&net, LOOPBACK, selected.get()).unwrap().close();
        factory.close();
    }

    fn assert_notification_failure_closes_listener(use_ephemeral_port: bool) {
        let net = OsNetStack::new();
        let factory = listen(&net, LOOPBACK, 0).unwrap();
        let alternatives = if use_ephemeral_port {
            Vec::new()
        } else {
            vec![free_port(&net)]
        };
        let selected_port = Cell::new(0);
        let error = bind(
            &net,
            &loopback(),
            factory.local_addr().unwrap().port(),
            alternatives,
            &|_, bound| {
                selected_port.set(bound);
                Err(Error::other("notification failed"))
            },
        )
        .err()
        .unwrap();
        assert_eq!(error.to_string(), "notification failed");
        assert!(selected_port.get() >= 1);
        listen(&net, LOOPBACK, selected_port.get()).unwrap().close();
        factory.close();
    }
}
