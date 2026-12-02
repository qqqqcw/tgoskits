//! UDP socket implementation.
//!
//! UDP sockets wrap smoltcp datagram sockets with POSIX-style bind/connect,
//! per-address port ownership, connected-peer filtering, route-aware source
//! selection, and MSG_MORE corking for datagram coalescing.
//!
//! # Bind And Routing Semantics
//!
//! Public binds are checked through `SocketSetWrapper` so wildcard and specific
//! address conflicts match Linux expectations. When a socket is connected or
//! sends to a destination, the control plane selects the source address and
//! device binding from the route table unless the socket was explicitly bound
//! to a concrete local address/interface.
//!
//! # Datagram Semantics
//!
//! smoltcp stores UDP payload plus metadata, while the POSIX surface exposes
//! per-call source addresses, `MSG_TRUNC`, `MSG_PEEK`, `MSG_DONTWAIT`, and
//! `MSG_MORE`. This module is responsible for preserving message boundaries and
//! for filtering connected sockets to their expected peer.
//!
//! # Polling
//!
//! UDP send/recv operations request the unique protocol executor after socket
//! state changes. They do not run the interface poll loop directly.

use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec, vec::Vec};
use core::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::atomic::{AtomicU8, Ordering},
    task::Waker,
};

use ax_io::prelude::*;
use ax_sync::{Mutex, RawSpinLock};
use axpoll::{ExclusiveRegistrationSink, IoEvents, Pollable, SharedRegistrationSink};
use axpoll_set::PollSet;
use smoltcp::{
    iface::SocketHandle,
    phy::PacketMeta,
    socket::udp::{self as smol, UdpMetadata},
    storage::PacketMetadata,
    wire::{IpAddress, IpEndpoint, IpListenEndpoint, IpProtocol},
};

use crate::{
    ConnectStatus, IpCmsg, NetError, NetResult, ReadinessVersion, RecvFlags, RecvOptions,
    SOCKET_SET, SendFlags, SendOptions, Shutdown, SocketAddrEx, SocketDeferPollWake, SocketOps,
    addr::allocate_ephemeral_port,
    config::{DeviceBinding, InterfaceId},
    consts::{UDP_RX_BUF_LEN, UDP_RX_BUF_MAX, UDP_RX_BUF_MIN, UDP_TX_BUF_LEN},
    flush_egress,
    general::GeneralOptions,
    get_control, interface_by_id,
    ip_tos::{EgressIpTosKey, clear_egress_ip_tos, set_egress_ip_tos},
    options::{
        Configurable, GetSocketOption, Ipv4MulticastInterface, Ipv4MulticastMembership,
        SetSocketOption,
    },
    request_poll,
    rx_meta::{ReceivedTrafficClass, received_traffic_class},
};

const RCV_SHUTDOWN: u8 = 1;
const SEND_SHUTDOWN: u8 = 2;
const SHUTDOWN_MASK: u8 = RCV_SHUTDOWN | SEND_SHUTDOWN;
/// Per-datagram metadata and allocator overhead charged against `SO_RCVBUF`
/// so empty or tiny datagrams cannot queue without bound.
const UDP_RX_PACKET_OVERHEAD: usize = 128;

/// Computes the effective per-socket receive capacity using Linux's `SO_RCVBUF`
/// doubling and `[SOCK_MIN_RCVBUF, 2 * rmem_max]` clamping rules.
pub(crate) fn effective_rcvbuf_capacity(requested: usize) -> usize {
    requested
        .min(UDP_RX_BUF_MAX)
        .saturating_mul(2)
        .max(UDP_RX_BUF_MIN)
}

struct QueuedUdpPacket {
    payload: Box<[u8]>,
    meta: UdpMetadata,
}

/// Per-socket UDP receive queue enforcing per-socket `SO_RCVBUF` budgets.
pub(crate) struct UdpRxQueue {
    capacity: usize,
    used_bytes: usize,
    queue: VecDeque<QueuedUdpPacket>,
}

impl UdpRxQueue {
    fn new() -> Self {
        Self {
            capacity: UDP_RX_BUF_LEN,
            used_bytes: 0,
            queue: VecDeque::new(),
        }
    }

    fn capacity(&self) -> usize {
        self.capacity
    }

    fn set_capacity(&mut self, requested: usize) {
        // Keep already-queued datagrams intact on shrink; new arrivals are
        // gated against the updated limit once the queue drains below it.
        self.capacity = effective_rcvbuf_capacity(requested);
    }

    fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    fn packet_cost(payload_len: usize) -> usize {
        payload_len.saturating_add(UDP_RX_PACKET_OVERHEAD)
    }

    fn try_push(&mut self, payload: &[u8], meta: UdpMetadata) -> bool {
        let cost = Self::packet_cost(payload.len());
        let fits = self
            .used_bytes
            .checked_add(cost)
            .is_some_and(|total| total <= self.capacity)
            || (self.queue.is_empty() && payload.len() <= self.capacity);
        if !fits {
            return false;
        }
        self.queue.push_back(QueuedUdpPacket {
            payload: payload.into(),
            meta,
        });
        self.used_bytes = self.used_bytes.saturating_add(cost);
        true
    }

    fn front(&self) -> Option<&QueuedUdpPacket> {
        self.queue.front()
    }

    fn pop_front(&mut self) -> Option<QueuedUdpPacket> {
        let packet = self.queue.pop_front()?;
        self.used_bytes = self
            .used_bytes
            .saturating_sub(Self::packet_cost(packet.payload.len()));
        if self.queue.is_empty() && self.queue.capacity() > 64 {
            self.queue.shrink_to(16);
        }
        Some(packet)
    }

    pub(crate) fn drain_from_smol(&mut self, socket: &mut smol::Socket) {
        while socket.can_recv() {
            match socket.recv() {
                Ok((payload, meta)) => {
                    if !self.try_push(payload, meta) {
                        trace!(
                            "udp socket rx buffer full (used={}, cap={}), dropping {} bytes from \
                             {}",
                            self.used_bytes,
                            self.capacity,
                            payload.len(),
                            meta.endpoint
                        );
                    }
                }
                Err(smol::RecvError::Exhausted) => break,
                Err(smol::RecvError::Truncated) => {
                    unreachable!("UDP socket recv never returns Err(Truncated)")
                }
            }
        }
    }
}

/// Buffered state for MSG_MORE corking: captures the target endpoint
/// and source address at the first MSG_MORE call so the merged datagram
/// is always delivered to the correct peer regardless of subsequent
/// calls' addresses.
struct CorkState {
    buf: Vec<u8>,
    remote: IpEndpoint,
    source: IpAddress,
}

#[derive(Default)]
struct Ipv4MulticastState {
    output: Ipv4MulticastInterface,
    memberships: Vec<(Ipv4Addr, InterfaceId)>,
}

/// A UDP socket that provides POSIX-like APIs.
pub struct UdpSocket {
    /// Handle into the global smoltcp socket set.
    handle: SocketHandle,
    /// Serializes the multi-step public bind transaction.
    bind_lock: Mutex<()>,
    /// Bound local endpoint as exposed by POSIX socket calls.
    local_addr: Mutex<Option<IpEndpoint>>,
    /// Connected remote endpoint plus selected source address.
    peer_addr: Mutex<Option<(IpEndpoint, IpAddress)>>,
    /// Permanent shutdown bits, published before waking local waiters.
    shutdown_state: AtomicU8,

    /// Shared socket options and blocking helpers.
    general: GeneralOptions,
    /// Multiplexes protocol and timer wakeups to owned poll registrations.
    poll_state: Arc<PollSet>,
    /// Generation published for each socket readiness wake.
    readiness_version: ReadinessVersion,
    /// Egress IP_TOS policies registered for recently used UDP destinations.
    tos_keys: RawSpinLock<Vec<EgressIpTosKey>>,
    /// MSG_MORE corking state: captures endpoint at first MSG_MORE
    /// so the merged datagram always goes to the correct peer.
    // Linux serializes UDP corking with the process-context socket lock. This
    // state may remain held while the global protocol socket is contended, so
    // it must be sleepable rather than an IRQ-disabling raw spin lock.
    // It also serializes sends with write shutdown. When both are needed,
    // peer_addr precedes cork; neither lock may be held across poll wakeups.
    cork: Mutex<Option<CorkState>>,
    /// Membership changes precede service/socket-set locks; the poller never
    /// takes this lock. Each entry owns one shared interface membership.
    multicast: Mutex<Ipv4MulticastState>,
    /// Per-socket receive queue enforcing `SO_RCVBUF` capacity.
    rx_queue: Arc<Mutex<UdpRxQueue>>,
}

impl UdpSocket {
    /// Creates a new UDP socket.
    pub fn new() -> Self {
        let handle = SOCKET_SET.add(smol::Socket::new(
            smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 256], vec![0; UDP_RX_BUF_LEN]),
            smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 256], vec![0; UDP_TX_BUF_LEN]),
        ));
        let rx_queue = Arc::new(Mutex::new(UdpRxQueue::new()));
        SOCKET_SET.register_udp_rx(handle, rx_queue.clone());
        Self {
            handle,
            bind_lock: Mutex::new(()),
            local_addr: Mutex::new(None),
            peer_addr: Mutex::new(None),
            shutdown_state: AtomicU8::new(0),

            general: GeneralOptions::new(2, 2, 17), // SOCK_DGRAM
            poll_state: Arc::new(PollSet::new()),
            readiness_version: ReadinessVersion::new(),
            tos_keys: RawSpinLock::new(Vec::new()),
            cork: Mutex::new(None),
            multicast: Mutex::new(Ipv4MulticastState::default()),
            rx_queue,
        }
    }

    fn drain_smol_rx(&self) {
        self.with_smol_socket(|socket| {
            if socket.can_recv() {
                self.rx_queue.lock().drain_from_smol(socket);
            }
        });
    }

    /// Returns the latest readiness wake generation for edge-triggered pollers.
    pub fn readiness_version(&self) -> u64 {
        self.readiness_version.current()
    }

    /// Restricts this socket to one interface for route selection.
    pub fn bind_device(&self, interface_id: InterfaceId) -> NetResult {
        if interface_by_id(interface_id).is_none() {
            return Err(NetError::NoSuchDevice);
        }
        self.general.set_device_binding(DeviceBinding {
            bound_if: Some(interface_id),
        });
        Ok(())
    }

    /// Borrows the underlying smoltcp UDP socket by handle.
    fn with_smol_socket<R>(&self, f: impl FnOnce(&mut smol::Socket) -> R) -> R {
        SOCKET_SET.with_socket_mut::<smol::Socket, _, _>(self.handle, f)
    }

    /// Returns the connected peer and cached source address.
    fn remote_endpoint(&self) -> NetResult<(IpEndpoint, IpAddress)> {
        let (endpoint, source) = match self.peer_addr.try_lock() {
            Some(addr) => addr.ok_or(NetError::NotConnected)?,
            None => return Err(NetError::NotConnected),
        };
        if endpoint.addr.is_multicast() {
            Ok((endpoint, self.send_source_for_remote(&endpoint.addr)?))
        } else {
            Ok((endpoint, source))
        }
    }

    /// Selects the source address used to reach `remote`.
    fn source_for_remote(&self, remote: &IpAddress) -> NetResult<IpAddress> {
        Ok(get_control()
            .select_route_with_binding(remote, self.general.device_binding())?
            .source)
    }

    fn send_source_for_remote(&self, remote: &IpAddress) -> NetResult<IpAddress> {
        if let IpAddress::Ipv4(group) = remote
            && group.is_multicast()
        {
            let output = self.multicast.lock().output;
            return self
                .resolve_multicast_interface(*group, output)
                .map(|(_, source)| source);
        }
        if let Some(local_ep) = *self.local_addr.lock()
            && !local_ep.addr.is_multicast()
            && !local_ep.addr.is_unspecified()
        {
            Ok(local_ep.addr)
        } else {
            self.source_for_remote(remote)
        }
    }

    fn source_and_binding_update_for_remote(
        &self,
        remote: &IpAddress,
    ) -> NetResult<(IpAddress, bool)> {
        if remote.is_multicast() {
            return Ok((self.send_source_for_remote(remote)?, false));
        }
        if let Some(local_ep) = *self.local_addr.lock()
            && !local_ep.addr.is_multicast()
            && !local_ep.addr.is_unspecified()
        {
            Ok((local_ep.addr, false))
        } else {
            Ok((self.source_for_remote(remote)?, true))
        }
    }

    fn track_egress_ip_tos(&self, local_addr: Option<IpAddress>, remote: IpEndpoint) {
        let tos = self.general.ip_tos();
        if tos == 0 {
            return;
        }
        let Some(local_addr) = local_addr else {
            return;
        };
        let Some(local) = self.local_addr.lock().map(|endpoint| IpEndpoint {
            addr: local_addr,
            port: endpoint.port,
        }) else {
            return;
        };
        let Some(key) = EgressIpTosKey::exact(IpProtocol::Udp, local, remote) else {
            return;
        };

        let mut keys = self.tos_keys.lock();
        if !keys.contains(&key) {
            keys.push(key);
        }
        set_egress_ip_tos(key, tos);
    }

    fn sync_tracked_egress_ip_tos(&self) {
        let tos = self.general.ip_tos();
        for key in self.tos_keys.lock().iter().copied() {
            set_egress_ip_tos(key, tos);
        }
    }

    fn clear_tracked_egress_ip_tos(&self) {
        for key in self.tos_keys.lock().drain(..) {
            clear_egress_ip_tos(key);
        }
    }

    fn resolve_multicast_interface(
        &self,
        group: Ipv4Addr,
        selection: Ipv4MulticastInterface,
    ) -> NetResult<(InterfaceId, IpAddress)> {
        let binding = self.general.device_binding();
        let selected = if let Some(interface_id) = selection.interface {
            Some(interface_id)
        } else if !selection.address.is_unspecified() {
            get_control()
                .local_binding_for(&IpListenEndpoint {
                    addr: Some(IpAddress::Ipv4(selection.address)),
                    port: 0,
                })?
                .bound_if
        } else {
            binding.bound_if
        };
        let interface_id = match selected {
            Some(interface_id) => interface_id,
            None => {
                get_control()
                    .select_route(&IpAddress::Ipv4(group))?
                    .interface_id
            }
        };
        if binding.bound_if.is_some_and(|bound| bound != interface_id) {
            return Err(NetError::InvalidInput);
        }
        let interface = interface_by_id(interface_id).ok_or(NetError::NoSuchDevice)?;
        let source = interface
            .ipv4
            .ok_or(NetError::NoSuchDeviceOrAddress)?
            .address
            .address();
        Ok((interface_id, IpAddress::Ipv4(source)))
    }

    fn add_ipv4_membership(&self, request: Ipv4MulticastMembership) -> NetResult {
        if !request.group.is_multicast() {
            return Err(NetError::InvalidInput);
        }
        let (interface_id, _) =
            self.resolve_multicast_interface(request.group, request.interface)?;
        let mut multicast = self.multicast.lock();
        let membership = (request.group, interface_id);
        if multicast.memberships.contains(&membership) {
            return Err(NetError::AddrInUse);
        }
        crate::get_service().join_ipv4_multicast(request.group, interface_id)?;
        multicast.memberships.push(membership);
        drop(multicast);
        request_poll();
        Ok(())
    }

    fn drop_ipv4_membership(&self, request: Ipv4MulticastMembership) -> NetResult {
        if !request.group.is_multicast() {
            return Err(NetError::InvalidInput);
        }
        let interface_id = if request.interface == Ipv4MulticastInterface::default() {
            None
        } else {
            Some(
                self.resolve_multicast_interface(request.group, request.interface)?
                    .0,
            )
        };
        let mut multicast = self.multicast.lock();
        let index = multicast
            .memberships
            .iter()
            .position(|(group, id)| {
                *group == request.group && interface_id.is_none_or(|selected| selected == *id)
            })
            .ok_or(NetError::NoSuchDeviceOrAddress)?;
        let (group, interface_id) = multicast.memberships.swap_remove(index);
        crate::get_service().leave_ipv4_multicast(group, interface_id);
        drop(multicast);
        request_poll();
        Ok(())
    }

    fn leave_ipv4_memberships(&self) {
        let memberships = core::mem::take(&mut self.multicast.lock().memberships);
        if memberships.is_empty() {
            return;
        }
        {
            let mut service = crate::get_service();
            for (group, interface_id) in memberships {
                service.leave_ipv4_multicast(group, interface_id);
            }
        }
        request_poll();
    }

    /// Delivers a single dequeued or peeked datagram to the caller buffer.
    fn deliver_datagram(
        &self,
        src: &[u8],
        meta: UdpMetadata,
        expected_peer: Option<IpEndpoint>,
        mut dst: impl Write,
        options: &mut RecvOptions,
    ) -> NetResult<usize> {
        if let Some(remote_addr) = options.from.as_deref_mut() {
            *remote_addr = SocketAddrEx::Ip(meta.endpoint.into());
        } else if let Some(expected) = expected_peer
            && ((!expected.addr.is_unspecified() && expected.addr != meta.endpoint.addr)
                || (expected.port != 0 && expected.port != meta.endpoint.port))
        {
            return Err(NetError::WouldBlock);
        }
        if let Some(no_source) = options.no_source.as_deref_mut() {
            *no_source = false;
        }

        let read = dst.write(src)?;
        if read < src.len() {
            warn!("UDP message truncated: {} -> {} bytes", src.len(), read);
            if let Some(ref mut truncated) = options.truncated {
                **truncated = true;
            }
        }

        if let Some(cmsg) = options.cmsg.as_deref_mut()
            && let Some(traffic_class) = received_traffic_class(meta.meta)
        {
            match traffic_class {
                ReceivedTrafficClass::Ipv4(tos) if self.general.recv_traffic_class() => {
                    cmsg.push(Box::new(IpCmsg::Ipv6TrafficClass(tos)));
                }
                ReceivedTrafficClass::Ipv4(tos) if self.general.recv_tos() => {
                    cmsg.push(Box::new(IpCmsg::Ipv4Tos(tos)));
                }
                ReceivedTrafficClass::Ipv6(tclass) if self.general.recv_traffic_class() => {
                    cmsg.push(Box::new(IpCmsg::Ipv6TrafficClass(tclass)));
                }
                _ => {}
            }
        }

        Ok(if options.flags.contains(RecvFlags::TRUNCATE) {
            src.len()
        } else {
            read
        })
    }
}

impl Configurable for UdpSocket {
    fn get_option_inner(&self, option: &mut GetSocketOption) -> NetResult<bool> {
        use GetSocketOption as O;

        if self.general.get_option_inner(option)? {
            return Ok(true);
        }
        match option {
            O::Ttl(ttl) => {
                self.with_smol_socket(|socket| {
                    **ttl = socket.hop_limit().unwrap_or(64);
                });
            }
            O::SendBuffer(size) => {
                **size = UDP_TX_BUF_LEN;
            }
            O::ReceiveBuffer(size) => {
                **size = self.rx_queue.lock().capacity();
            }
            O::Ipv4MulticastInterface(interface) => {
                **interface = self.multicast.lock().output;
            }
            O::Ipv4MulticastTtl(ttl) => {
                **ttl = self.with_smol_socket(|socket| socket.multicast_hop_limit());
            }
            O::Ipv4MulticastLoop(enabled) => {
                **enabled = self.with_smol_socket(|socket| socket.multicast_loop());
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn set_option_inner(&self, option: SetSocketOption) -> NetResult<bool> {
        use SetSocketOption as O;

        if let O::IpTos(tos) = option {
            self.general.set_ip_tos(*tos);
            self.sync_tracked_egress_ip_tos();
            return Ok(true);
        }
        if let O::ReceiveBuffer(size) = option {
            self.rx_queue.lock().set_capacity(*size);
            return Ok(true);
        }

        if self.general.set_option_inner(option)? {
            return Ok(true);
        }
        match option {
            O::Ttl(ttl) => {
                self.with_smol_socket(|socket| {
                    socket.set_hop_limit(Some(*ttl));
                });
            }
            O::Ipv4MulticastInterface(interface) => {
                if *interface != Ipv4MulticastInterface::default() {
                    self.resolve_multicast_interface(Ipv4Addr::new(224, 0, 0, 1), *interface)?;
                }
                self.multicast.lock().output = *interface;
            }
            O::Ipv4MulticastTtl(ttl) => {
                self.with_smol_socket(|socket| socket.set_multicast_hop_limit(*ttl));
            }
            O::Ipv4MulticastLoop(enabled) => {
                self.with_smol_socket(|socket| socket.set_multicast_loop(*enabled));
            }
            O::AddIpv4Membership(request) => self.add_ipv4_membership(*request)?,
            O::DropIpv4Membership(request) => self.drop_ipv4_membership(*request)?,
            _ => return Ok(false),
        }
        Ok(true)
    }
}
impl SocketOps for UdpSocket {
    /// Binds the UDP socket and records public port ownership.
    fn bind(&self, local_addr: SocketAddrEx) -> NetResult {
        let mut local_addr = local_addr.into_ip()?;
        let _bind_guard = self.bind_lock.lock();

        if self.local_addr.lock().is_some() {
            return Err(NetError::InvalidInput);
        }
        if local_addr.port() == 0 {
            local_addr.set_port(get_ephemeral_port()?);
        }

        let local_endpoint = IpEndpoint::from(local_addr);
        let endpoint = IpListenEndpoint {
            addr: (!local_endpoint.addr.is_unspecified()).then_some(local_endpoint.addr),
            port: local_endpoint.port,
        };
        let binding = if endpoint.addr.is_some_and(|address| address.is_multicast()) {
            DeviceBinding::default()
        } else {
            get_control().local_binding_for(&endpoint)?
        };

        self.with_smol_socket(|socket| {
            socket.bind(endpoint).map_err(|e| match e {
                smol::BindError::InvalidState => NetError::InvalidInput,
                smol::BindError::Unaddressable => NetError::ConnectionRefused,
            })
        })?;
        if let Err(err) = SOCKET_SET.udp_bind(
            self.handle,
            local_endpoint.addr,
            local_endpoint.port,
            self.general.reuse_port(),
            self.general.reuse_address(),
        ) {
            self.with_smol_socket(|socket| socket.close());
            return Err(err);
        }
        if binding.bound_if.is_some() {
            self.general.set_device_binding(binding);
        }

        *self.local_addr.lock() = Some(local_endpoint);
        info!("UDP socket {}: bound on {}", self.handle, endpoint);
        Ok(())
    }

    /// Stores a default peer and source address for connected UDP semantics.
    fn start_connect(&self, remote_addr: SocketAddrEx) -> NetResult<ConnectStatus> {
        let remote_addr = remote_addr.into_ip()?;
        let mut guard = self.peer_addr.lock();

        if self.local_addr.lock().is_none() {
            self.bind(SocketAddrEx::Ip(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                0,
            )))?;
        }

        let remote_addr = IpEndpoint::from(remote_addr);
        let local_port = self.local_addr.lock().map_or(0, |endpoint| endpoint.port);
        let (src, should_update_binding) =
            self.source_and_binding_update_for_remote(&remote_addr.addr)?;

        *guard = Some((remote_addr, src));

        if should_update_binding {
            self.general
                .set_device_binding(get_control().local_binding_for(&IpListenEndpoint {
                    addr: Some(src),
                    port: local_port,
                })?);
        }

        debug!("UDP socket {}: connected to {}", self.handle, remote_addr);
        Ok(ConnectStatus::Connected)
    }

    /// Sends one datagram, or appends to/flushed a MSG_MORE corked datagram.
    fn try_send(&self, mut src: impl Read + IoBuf, options: &mut SendOptions) -> NetResult<usize> {
        // MSG_OOB is only valid on stream sockets (SOCK_STREAM), not DGRAM.
        if options.flags.contains(SendFlags::OOB) {
            return Err(NetError::OperationNotSupported);
        }

        if self.local_addr.lock().is_none() {
            self.bind(SocketAddrEx::Ip(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                0,
            )))?;
        }
        // MSG_MORE buffers one datagram, bounded by its IP/UDP length fields
        // as well as the socket's TX capacity.
        let more = options.flags.contains(SendFlags::MORE);

        if more {
            let (remote_addr, source_addr) = match options.to.clone() {
                Some(addr) => {
                    let addr = IpEndpoint::from(addr.into_ip()?);
                    let src = self.send_source_for_remote(&addr.addr)?;
                    (addr, src)
                }
                None => match self.remote_endpoint() {
                    Ok((endpoint, src)) => (endpoint, src),
                    Err(_) => return Err(NetError::DestAddrRequired),
                },
            };
            if remote_addr.port == 0 || remote_addr.addr.is_unspecified() {
                return Err(NetError::InvalidInput);
            }
            let mut cork = self.cork.lock();
            let remote = cork.as_ref().map_or(remote_addr, |pending| pending.remote);
            let previous = cork.as_ref().map_or(0, |pending| pending.buf.len());
            let len = src.remaining();
            let total = previous.checked_add(len).ok_or(NetError::MessageTooLong)?;
            if total > max_payload_len(remote.addr) {
                return Err(NetError::MessageTooLong);
            }
            if self.shutdown_state.load(Ordering::Acquire) & SEND_SHUTDOWN != 0 {
                return Err(NetError::BrokenPipe);
            }
            let mut tmp = alloc::vec![0u8; len];
            let read = src.read(&mut tmp)?;
            if cork.is_none() {
                *cork = Some(CorkState {
                    buf: tmp[..read].to_vec(),
                    remote: remote_addr,
                    source: source_addr,
                });
            } else {
                cork.as_mut().unwrap().buf.extend_from_slice(&tmp[..read]);
            }
            return Ok(read);
        }

        // Resolve destination for direct send or cork flush.
        // None means unconnected socket without explicit destination;
        // the poller closure checks cork before demanding an address.
        let resolved = match options.to.clone() {
            Some(addr) => {
                let addr = IpEndpoint::from(addr.into_ip()?);
                let src = self.send_source_for_remote(&addr.addr)?;
                Some((addr, src))
            }
            None => self.remote_endpoint().ok(),
        };

        request_poll();
        let mut cork_guard = self.cork.lock();
        // When flushing corked data, always use the endpoint captured
        // at the first MSG_MORE call (matching Linux semantics).
        let (endpoint, local_addr, payload_len) = if let Some(ref c) = *cork_guard {
            let total = c
                .buf
                .len()
                .checked_add(src.remaining())
                .ok_or(NetError::MessageTooLong)?;
            if total > max_payload_len(c.remote.addr) {
                return Err(NetError::MessageTooLong);
            }
            (c.remote, Some(c.source), total)
        } else {
            match resolved {
                Some((remote, source)) => {
                    if remote.port == 0 || remote.addr.is_unspecified() {
                        return Err(NetError::InvalidInput);
                    }
                    if src.remaining() > max_payload_len(remote.addr) {
                        return Err(NetError::MessageTooLong);
                    }
                    (remote, Some(source), src.remaining())
                }
                None => return Err(NetError::DestAddrRequired),
            }
        };
        if self.shutdown_state.load(Ordering::Acquire) & SEND_SHUTDOWN != 0 {
            return Err(NetError::BrokenPipe);
        }
        let result = self.with_smol_socket(|socket| {
            if !socket.is_open() {
                // not connected
                Err(NetError::NotConnected)
            } else if !socket.can_send() {
                Err(NetError::WouldBlock)
            } else {
                self.track_egress_ip_tos(local_addr, endpoint);
                // UDP allows zero-length payloads (IP header + UDP header only).
                if payload_len == 0 {
                    socket
                        .send(
                            0,
                            UdpMetadata {
                                endpoint,
                                local_address: local_addr,
                                meta: PacketMeta::default(),
                            },
                        )
                        .map_err(|e| match e {
                            smol::SendError::BufferFull => NetError::WouldBlock,
                            smol::SendError::Unaddressable => NetError::ConnectionRefused,
                        })?;
                    *cork_guard = None;
                    return Ok(0);
                }
                let buf = socket
                    .send(
                        payload_len,
                        UdpMetadata {
                            endpoint,
                            local_address: local_addr,
                            meta: PacketMeta::default(),
                        },
                    )
                    .map_err(|e| match e {
                        smol::SendError::BufferFull => NetError::WouldBlock,
                        smol::SendError::Unaddressable => NetError::ConnectionRefused,
                    })?;
                let mut total_written = 0;
                let mut cur_read = 0;
                if let Some(ref c) = *cork_guard {
                    let n = c.buf.len().min(buf.len());
                    buf[..n].copy_from_slice(&c.buf[..n]);
                    total_written += n;
                }
                if total_written < buf.len() {
                    cur_read = src.read(&mut buf[total_written..])?;
                    total_written += cur_read;
                }
                assert_eq!(total_written, buf.len());
                // Success — clear cork state.
                *cork_guard = None;
                // Return only bytes consumed from the *current* user buffer.
                Ok(cur_read)
            }
        })?;
        request_poll();
        Ok(result)
    }

    /// Receives one datagram while honoring peer filters and recv flags.
    fn try_recv(&self, dst: impl Write, options: &mut RecvOptions) -> NetResult<usize> {
        let expected_peer = if options.from.is_none() {
            self.remote_endpoint().ok().map(|(endpoint, _)| endpoint)
        } else {
            None
        };

        request_poll();
        self.drain_smol_rx();

        if options.flags.contains(RecvFlags::PEEK) {
            let rx_queue = self.rx_queue.lock();
            if let Some(packet) = rx_queue.front() {
                return self.deliver_datagram(
                    &packet.payload,
                    packet.meta,
                    expected_peer,
                    dst,
                    options,
                );
            }
        } else {
            let packet = self.rx_queue.lock().pop_front();
            if let Some(packet) = packet {
                return self.deliver_datagram(
                    &packet.payload,
                    packet.meta,
                    expected_peer,
                    dst,
                    options,
                );
            }
        }

        // Linux dequeues datagrams before considering SHUT_RD. Its
        // empty-queue EOF path is reached only by blocking receives;
        // MSG_DONTWAIT and O_NONBLOCK still report EAGAIN.
        if self.shutdown_state.load(Ordering::Acquire) & RCV_SHUTDOWN != 0
            && !self.general.nonblocking()
            && !options.flags.contains(RecvFlags::DONTWAIT)
        {
            if let Some(no_source) = options.no_source.as_deref_mut() {
                *no_source = true;
            }
            Ok(0)
        } else {
            Err(NetError::WouldBlock)
        }
    }

    fn local_addr(&self) -> NetResult<SocketAddrEx> {
        match self.local_addr.try_lock() {
            Some(addr) => addr
                .map(Into::into)
                .map(SocketAddrEx::Ip)
                .ok_or(NetError::NotConnected),
            None => Err(NetError::NotConnected),
        }
    }

    fn peer_addr(&self) -> NetResult<SocketAddrEx> {
        self.remote_endpoint()
            .map(|it| it.0.into())
            .map(SocketAddrEx::Ip)
    }

    fn shutdown(&self, how: Shutdown) -> NetResult {
        let mut shutdown = 0;
        if how.has_read() {
            shutdown |= RCV_SHUTDOWN;
        }
        if how.has_write() {
            shutdown |= SEND_SHUTDOWN;
        }
        let connected = {
            let peer = self.peer_addr.lock();
            let mut cork = self.cork.lock();
            if how.has_write() {
                *cork = None;
            }
            self.shutdown_state.fetch_or(shutdown, Ordering::Release);
            peer.is_some()
        };

        let mut events = IoEvents::empty();
        events.set(IoEvents::IN | IoEvents::RDHUP, how.has_read());
        events.set(IoEvents::OUT, how.has_write());
        events.set(
            IoEvents::HUP,
            self.shutdown_state.load(Ordering::Acquire) == SHUTDOWN_MASK,
        );
        self.readiness_version.publish();
        // SAFETY: permanent state is published and no socket lock is held.
        // Every blocked receiver must observe EOF, including exclusive ones.
        unsafe { self.poll_state.wake_all(events) };

        // Linux inet_shutdown applies the flags and wakes waiters even when
        // an unconnected UDP socket reports ENOTCONN to the shutdown caller.
        if connected {
            Ok(())
        } else {
            Err(NetError::NotConnected)
        }
    }
}

impl Pollable for UdpSocket {
    fn poll(&self) -> IoEvents {
        request_poll();
        let shutdown = self.shutdown_state.load(Ordering::Acquire);
        let mut events = IoEvents::empty();
        self.with_smol_socket(|socket| {
            let mut rx_queue = self.rx_queue.lock();
            if socket.can_recv() {
                rx_queue.drain_from_smol(socket);
            }
            events.set(
                IoEvents::IN,
                !rx_queue.is_empty() || shutdown & RCV_SHUTDOWN != 0,
            );
            events.set(
                IoEvents::OUT,
                socket.can_send() || shutdown & SEND_SHUTDOWN != 0,
            );
        });
        events.set(IoEvents::RDHUP, shutdown & RCV_SHUTDOWN != 0);
        events.set(IoEvents::HUP, shutdown == SHUTDOWN_MASK);
        events
    }

    unsafe fn register_shared(&self, sink: &mut dyn SharedRegistrationSink, events: IoEvents) {
        unsafe { sink.register_shared(&self.poll_state, events) };
        self.arm_poll_sources(events);
    }

    unsafe fn register_exclusive(
        &self,
        sink: &mut dyn ExclusiveRegistrationSink,
        events: IoEvents,
    ) {
        unsafe { sink.register_exclusive(&self.poll_state, events) };
        self.arm_poll_sources(events);
    }
}

impl UdpSocket {
    fn arm_poll_sources(&self, events: IoEvents) {
        self.with_smol_socket(|socket| {
            if events.contains(IoEvents::IN) {
                socket.register_recv_waker(&Waker::from(Arc::new(SocketDeferPollWake::new(
                    self.poll_state.clone(),
                    IoEvents::IN,
                    self.readiness_version.clone(),
                ))));
            }
            if events.contains(IoEvents::OUT) {
                socket.register_send_waker(&Waker::from(Arc::new(SocketDeferPollWake::new(
                    self.poll_state.clone(),
                    IoEvents::OUT,
                    self.readiness_version.clone(),
                ))));
            }
        });
        if events.intersects(IoEvents::IN | IoEvents::OUT) {
            self.general
                .register_waker(&Waker::from(Arc::new(SocketDeferPollWake::new(
                    self.poll_state.clone(),
                    events,
                    self.readiness_version.clone(),
                ))));
        }
    }
}

impl Default for UdpSocket {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        // Dispatch any datagram still queued in the TX buffer to its destination
        // while the socket is still open, so a send immediately followed by close
        // is not lost (Linux keeps the datagram in the peer's receive buffer).
        // smoltcp's `close()` drops the send buffer, so this must run before it.
        flush_egress();
        self.with_smol_socket(|socket| socket.close());
        self.leave_ipv4_memberships();
        self.clear_tracked_egress_ip_tos();
        SOCKET_SET.remove(self.handle);
    }
}

fn get_ephemeral_port() -> NetResult<u16> {
    allocate_ephemeral_port(|port| {
        SOCKET_SET.udp_port_available(IpAddress::Ipv4(Ipv4Addr::UNSPECIFIED), port)
    })
}

fn max_payload_len(remote: IpAddress) -> usize {
    // IPv4's total length includes the minimum 20-byte IP header, whereas
    // IPv6's payload length starts after its fixed header. UDP uses 8 bytes.
    let protocol_limit = match remote {
        IpAddress::Ipv4(_) => u16::MAX as usize - 20 - 8,
        IpAddress::Ipv6(_) => u16::MAX as usize - 8,
    };
    protocol_limit.min(UDP_TX_BUF_LEN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn so_rcvbuf_follows_linux_doubling_and_is_per_socket() {
        let sock_a = UdpSocket::new();
        let sock_b = UdpSocket::new();

        let mut default_a = 0;
        let mut default_b = 0;
        sock_a
            .get_option(GetSocketOption::ReceiveBuffer(&mut default_a))
            .unwrap();
        sock_b
            .get_option(GetSocketOption::ReceiveBuffer(&mut default_b))
            .unwrap();
        assert_eq!(default_a, UDP_RX_BUF_LEN);
        assert_eq!(default_b, UDP_RX_BUF_LEN);

        sock_a
            .set_option(SetSocketOption::ReceiveBuffer(&(8 * 1024)))
            .unwrap();
        sock_b
            .set_option(SetSocketOption::ReceiveBuffer(&(128 * 1024)))
            .unwrap();

        let mut got_a = 0;
        let mut got_b = 0;
        sock_a
            .get_option(GetSocketOption::ReceiveBuffer(&mut got_a))
            .unwrap();
        sock_b
            .get_option(GetSocketOption::ReceiveBuffer(&mut got_b))
            .unwrap();
        assert_eq!(got_a, 16 * 1024);
        assert_eq!(got_b, 256 * 1024);

        // Adjusting sock_a must leave sock_b's buffer limit untouched.
        sock_a
            .set_option(SetSocketOption::ReceiveBuffer(&(4 * 1024)))
            .unwrap();
        sock_a
            .get_option(GetSocketOption::ReceiveBuffer(&mut got_a))
            .unwrap();
        sock_b
            .get_option(GetSocketOption::ReceiveBuffer(&mut got_b))
            .unwrap();
        assert_eq!(got_a, 8 * 1024);
        assert_eq!(got_b, 256 * 1024);

        // Clamp bounds: floor at UDP_RX_BUF_MIN, cap at 2 * UDP_RX_BUF_MAX.
        sock_a
            .set_option(SetSocketOption::ReceiveBuffer(&0))
            .unwrap();
        sock_a
            .get_option(GetSocketOption::ReceiveBuffer(&mut got_a))
            .unwrap();
        assert_eq!(got_a, UDP_RX_BUF_MIN);

        sock_a
            .set_option(SetSocketOption::ReceiveBuffer(&1024))
            .unwrap();
        sock_a
            .get_option(GetSocketOption::ReceiveBuffer(&mut got_a))
            .unwrap();
        assert_eq!(got_a, UDP_RX_BUF_MIN);

        sock_a
            .set_option(SetSocketOption::ReceiveBuffer(&usize::MAX))
            .unwrap();
        sock_a
            .get_option(GetSocketOption::ReceiveBuffer(&mut got_a))
            .unwrap();
        assert_eq!(got_a, UDP_RX_BUF_MAX * 2);
    }

    #[test]
    fn zero_byte_datagrams_cannot_exhaust_receive_queue() {
        let sock = UdpSocket::new();
        sock.set_option(SetSocketOption::ReceiveBuffer(&(8 * 1024)))
            .unwrap();

        let meta = UdpMetadata::from(IpEndpoint::new(IpAddress::Ipv4(Ipv4Addr::LOCALHOST), 9999));
        let expected_limit = (16 * 1024) / UDP_RX_PACKET_OVERHEAD;
        let mut accepted = 0;
        {
            let mut queue = sock.rx_queue.lock();
            for _ in 0..(expected_limit + 16) {
                if queue.try_push(&[], meta) {
                    accepted += 1;
                }
            }
        }
        assert_eq!(accepted, expected_limit);
    }

    #[test]
    fn peek_truncate_and_peer_filter_work_with_per_socket_rx_queue() {
        let sock = UdpSocket::new();
        let peer_a = IpEndpoint::new(IpAddress::Ipv4(Ipv4Addr::new(10, 0, 0, 2)), 40001);
        let peer_b = IpEndpoint::new(IpAddress::Ipv4(Ipv4Addr::new(10, 0, 0, 3)), 40002);

        {
            let mut queue = sock.rx_queue.lock();
            assert!(queue.try_push(b"hello-world", UdpMetadata::from(peer_a)));
            assert!(queue.try_push(b"second", UdpMetadata::from(peer_b)));
        }

        // Peek leaves the datagram queued and reports full length with MSG_TRUNC.
        let mut from = SocketAddrEx::Ip(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0));
        let mut truncated = false;
        let mut small = [0u8; 5];
        let peeked_len = sock
            .try_recv(
                &mut small[..],
                &mut RecvOptions {
                    from: Some(&mut from),
                    flags: RecvFlags::PEEK | RecvFlags::TRUNCATE,
                    truncated: Some(&mut truncated),
                    ..RecvOptions::default()
                },
            )
            .unwrap();
        assert_eq!(peeked_len, 11);
        assert!(truncated);
        assert_eq!(&small, b"hello");
        assert_eq!(
            from.into_ip().unwrap(),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 40001)
        );
        assert!(sock.poll().contains(IoEvents::IN));

        // Drain the first datagram completely.
        let mut full = [0u8; 16];
        let n = sock
            .try_recv(&mut full[..], &mut RecvOptions::default())
            .unwrap();
        assert_eq!(&full[..n], b"hello-world");

        // Connected peer filter rejects datagrams from peer_b.
        *sock.peer_addr.lock() = Some((peer_a, IpAddress::Ipv4(Ipv4Addr::new(10, 0, 0, 1))));
        assert_eq!(
            sock.try_recv(&mut full[..], &mut RecvOptions::default())
                .unwrap_err(),
            NetError::WouldBlock
        );
        assert!(!sock.poll().contains(IoEvents::IN));
    }
}

#[cfg(all(test, feature = "host-test"))]
mod host_tests {
    use alloc::collections::VecDeque;

    use ax_sync::RawSpinRwLock;
    use smoltcp::{
        iface::{Config, Interface, PollIngressSingleResult, PollResult, SocketSet},
        time::Instant,
        wire::{HardwareAddress, Ipv4Address, Ipv4Cidr},
    };

    use super::*;
    use crate::{
        device::{
            EthernetDevice, EthernetFramePort, NetDeviceError, NetDeviceResult,
            ProtocolEthernetFrame,
        },
        router::{RouteTable, Router},
        service::{NetControl, Service},
    };

    #[derive(Default)]
    struct Wire {
        frames: VecDeque<ProtocolEthernetFrame>,
    }

    struct MemoryPort {
        name: &'static str,
        mac: [u8; 6],
        rx: Arc<RawSpinLock<Wire>>,
        tx: Arc<RawSpinLock<Wire>>,
    }

    impl EthernetFramePort for MemoryPort {
        fn device_name(&self) -> &str {
            self.name
        }

        fn mac_address(&self) -> [u8; 6] {
            self.mac
        }

        fn transmit(&mut self, frame: &ProtocolEthernetFrame) -> NetDeviceResult {
            self.tx.lock_irqsave().frames.push_back(frame.clone());
            Ok(())
        }

        fn receive(&mut self) -> NetDeviceResult<ProtocolEthernetFrame> {
            self.rx
                .lock_irqsave()
                .frames
                .pop_front()
                .ok_or(NetDeviceError::Again)
        }
    }

    struct UdpTestHarness {
        sender_router: Router,
        sender_iface: Interface,
        sender_sockets: SocketSet<'static>,
        sender_handle: SocketHandle,
        receiver_service: Service,
        receiver_ip: Ipv4Address,
        to_receiver: Arc<RawSpinLock<Wire>>,
        to_sender: Arc<RawSpinLock<Wire>>,
    }

    impl UdpTestHarness {
        fn new() -> Self {
            let to_receiver = Arc::new(RawSpinLock::new(Wire::default()));
            let to_sender = Arc::new(RawSpinLock::new(Wire::default()));

            let sender_ip = Ipv4Cidr::new(Ipv4Address::new(10, 0, 0, 2), 24);
            let receiver_ip = Ipv4Cidr::new(Ipv4Address::new(10, 0, 0, 3), 24);
            let iface_id = InterfaceId::new(2);

            let sender_port = MemoryPort {
                name: "mem-tx",
                mac: [0x02, 0, 0, 0, 0, 2],
                rx: Arc::clone(&to_sender),
                tx: Arc::clone(&to_receiver),
            };
            let mut sender_router = Router::new(Arc::new(RawSpinRwLock::new(RouteTable::new())));
            let sender_dev = sender_router.add_device(
                iface_id,
                Box::new(EthernetDevice::new(
                    iface_id,
                    "mem-tx".into(),
                    Box::new(sender_port),
                    Some(sender_ip),
                )),
            );
            sender_router.set_ipv4_config(sender_dev, iface_id, 0, Some(sender_ip), None);
            let mut sender_iface = Interface::new(
                Config::new(HardwareAddress::Ip),
                &mut sender_router,
                Instant::ZERO,
            );
            sender_iface.update_ip_addrs(|addrs| addrs.push(sender_ip.into()).unwrap());

            let mut sender_sockets = SocketSet::new(vec![]);
            let mut sender_udp = smol::Socket::new(
                smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 32], vec![0; 4096]),
                smol::PacketBuffer::new(vec![PacketMetadata::EMPTY; 256], vec![0; 256 * 1024]),
            );
            sender_udp.bind((sender_ip.address(), 41000)).unwrap();
            let sender_handle = sender_sockets.add(sender_udp);

            let receiver_port = MemoryPort {
                name: "mem-rx",
                mac: [0x02, 0, 0, 0, 0, 3],
                rx: Arc::clone(&to_receiver),
                tx: Arc::clone(&to_sender),
            };
            let rx_routes = Arc::new(RawSpinRwLock::new(RouteTable::new()));
            let mut receiver_router = Router::new(Arc::clone(&rx_routes));
            let receiver_dev = receiver_router.add_device(
                iface_id,
                Box::new(EthernetDevice::new(
                    iface_id,
                    "mem-rx".into(),
                    Box::new(receiver_port),
                    Some(receiver_ip),
                )),
            );
            receiver_router.set_ipv4_config(receiver_dev, iface_id, 0, Some(receiver_ip), None);
            let control = Arc::new(NetControl::new(Vec::new(), rx_routes, Vec::new()));
            let mut receiver_service = Service::new(receiver_router, control);
            receiver_service
                .iface
                .update_ip_addrs(|addrs| addrs.push(receiver_ip.into()).unwrap());

            Self {
                sender_router,
                sender_iface,
                sender_sockets,
                sender_handle,
                receiver_service,
                receiver_ip: receiver_ip.address(),
                to_receiver,
                to_sender,
            }
        }

        fn bind_receiver(&self, port: u16) -> UdpSocket {
            let sock = UdpSocket::new();
            sock.with_smol_socket(|socket| socket.bind((self.receiver_ip, port)).unwrap());
            sock
        }

        fn pump(&mut self) {
            for tick in 1..=64i64 {
                let ts = Instant::from_millis(tick);
                let mut progress = false;

                progress |= self
                    .sender_router
                    .poll(ts, &mut self.sender_sockets, |_, _| {});
                self.sender_iface.poll_maintenance(ts);
                while self.sender_iface.poll_ingress_single(
                    ts,
                    &mut self.sender_router,
                    &mut self.sender_sockets,
                ) != PollIngressSingleResult::None
                {
                    progress = true;
                }
                while self.sender_iface.poll_egress(
                    ts,
                    &mut self.sender_router,
                    &mut self.sender_sockets,
                ) != PollResult::None
                {
                    progress = true;
                }
                progress |= self.sender_router.dispatch(ts, &mut self.sender_sockets);

                {
                    let mut sockets = SOCKET_SET.inner.lock();
                    progress |= self.receiver_service.poll(&mut sockets);
                }

                let wire_empty = self.to_receiver.lock_irqsave().frames.is_empty()
                    && self.to_sender.lock_irqsave().frames.is_empty();
                let sender_tx_empty = self
                    .sender_sockets
                    .get::<smol::Socket>(self.sender_handle)
                    .send_queue()
                    == 0;
                if !progress && wire_empty && sender_tx_empty {
                    return;
                }
            }
            panic!("in-memory UDP test harness did not become idle");
        }

        fn send_sequenced_batch(&mut self, dst_port: u16, start_seq: u32, count: u32, size: usize) {
            assert!(size >= 4);
            let meta =
                UdpMetadata::from(IpEndpoint::new(IpAddress::Ipv4(self.receiver_ip), dst_port));
            let mut payload = vec![0u8; size];
            for offset in 0..count {
                let seq = start_seq + offset;
                payload[..4].copy_from_slice(&seq.to_be_bytes());
                payload[4..].fill((seq & 0xff) as u8);
                self.sender_sockets
                    .get_mut::<smol::Socket>(self.sender_handle)
                    .send_slice(&payload, meta)
                    .unwrap();
                // Pump periodically so the 64-slot router RX ring never drops
                // frames ahead of the per-socket UDP queue.
                if (offset + 1) % 16 == 0 {
                    self.pump();
                }
            }
            self.pump();
        }
    }

    fn drain_sequenced(sock: &UdpSocket, expected_size: usize) -> (Vec<u32>, usize) {
        let mut seqs = Vec::new();
        let mut total_bytes = 0usize;
        let mut buf = vec![0u8; expected_size + 64];
        loop {
            match sock.try_recv(&mut buf[..], &mut RecvOptions::default()) {
                Ok(n) => {
                    assert_eq!(n, expected_size);
                    let seq = u32::from_be_bytes(buf[..4].try_into().unwrap());
                    let fill = (seq & 0xff) as u8;
                    assert!(
                        buf[4..n].iter().all(|&b| b == fill),
                        "payload corruption at seq {seq}"
                    );
                    seqs.push(seq);
                    total_bytes += n;
                }
                Err(NetError::WouldBlock) => break,
                Err(err) => panic!("unexpected recv error: {err:?}"),
            }
        }
        (seqs, total_bytes)
    }

    #[test]
    fn so_rcvbuf_controls_queued_capacity_across_two_sockets() {
        let _guard = crate::HOST_POLL_TEST_MUTEX.lock().unwrap();
        let mut harness = UdpTestHarness::new();

        let small_sock = harness.bind_receiver(49101);
        let large_sock = harness.bind_receiver(49102);

        small_sock
            .set_option(SetSocketOption::ReceiveBuffer(&(8 * 1024)))
            .unwrap();
        large_sock
            .set_option(SetSocketOption::ReceiveBuffer(&(128 * 1024)))
            .unwrap();

        let mut small_cap = 0;
        let mut large_cap = 0;
        small_sock
            .get_option(GetSocketOption::ReceiveBuffer(&mut small_cap))
            .unwrap();
        large_sock
            .get_option(GetSocketOption::ReceiveBuffer(&mut large_cap))
            .unwrap();
        assert_eq!(small_cap, 16 * 1024);
        assert_eq!(large_cap, 256 * 1024);

        // Send 100 x 1024-byte datagrams (100 KiB > 64 KiB) to both sockets
        // before either receiver drains.
        harness.send_sequenced_batch(49101, 0, 100, 1024);
        harness.send_sequenced_batch(49102, 0, 100, 1024);

        let (small_seqs, small_bytes) = drain_sequenced(&small_sock, 1024);
        let (large_seqs, large_bytes) = drain_sequenced(&large_sock, 1024);

        assert_eq!(small_seqs.len(), 14);
        assert_eq!(small_bytes, 14 * 1024);
        assert_eq!(small_seqs, (0..14).collect::<Vec<_>>());

        assert_eq!(large_seqs.len(), 100);
        assert_eq!(large_bytes, 100 * 1024);
        assert!(large_bytes > UDP_RX_BUF_LEN);
        assert_eq!(large_seqs, (0..100).collect::<Vec<_>>());
    }

    #[test]
    fn shrinking_so_rcvbuf_preserves_queued_datagrams_and_enforces_new_limit_after_drain() {
        let _guard = crate::HOST_POLL_TEST_MUTEX.lock().unwrap();
        let mut harness = UdpTestHarness::new();

        let sock = harness.bind_receiver(49201);
        sock.set_option(SetSocketOption::ReceiveBuffer(&(128 * 1024)))
            .unwrap();

        // Queue 100 KiB (> 16 KiB small cap) before shrinking.
        harness.send_sequenced_batch(49201, 0, 100, 1024);
        assert!(sock.poll().contains(IoEvents::IN));

        sock.set_option(SetSocketOption::ReceiveBuffer(&(8 * 1024)))
            .unwrap();
        let mut effective = 0;
        sock.get_option(GetSocketOption::ReceiveBuffer(&mut effective))
            .unwrap();
        assert_eq!(effective, 16 * 1024);

        // New datagrams arriving while still over the new budget must be dropped.
        harness.send_sequenced_batch(49201, 1000, 5, 1024);

        // Previously queued datagrams must still drain in exact original order.
        let (drained_seqs, drained_bytes) = drain_sequenced(&sock, 1024);
        assert_eq!(drained_seqs.len(), 100);
        assert_eq!(drained_bytes, 100 * 1024);
        assert_eq!(drained_seqs, (0..100).collect::<Vec<_>>());
        assert!(!sock.poll().contains(IoEvents::IN));

        // After draining, sending the same batch again enforces the smaller limit.
        harness.send_sequenced_batch(49201, 0, 100, 1024);
        let (post_shrink_seqs, post_shrink_bytes) = drain_sequenced(&sock, 1024);
        assert_eq!(post_shrink_seqs.len(), 14);
        assert_eq!(post_shrink_bytes, 14 * 1024);
        assert_eq!(post_shrink_seqs, (0..14).collect::<Vec<_>>());
    }
}
