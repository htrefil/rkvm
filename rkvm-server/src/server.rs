use rand::rngs::SysError;
use rkvm_input::abs::{AbsAxis, AbsEvent, AbsInfo};
use rkvm_input::bus::BusType;
use rkvm_input::event::Event;
use rkvm_input::key::{Key, KeyEvent};
use rkvm_input::monitor::Monitor;
use rkvm_input::property::Property;
use rkvm_input::rel::RelAxis;
use rkvm_input::sync::SyncEvent;
use rkvm_net::auth::{AuthChallenge, AuthResponse, AuthStatus};
use rkvm_net::message::Message;
use rkvm_net::version::Version;
use rkvm_net::{Pong, Update};
use slab::Slab;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::CString;
use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::time::Instant;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufStream};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::time;
use tokio_rustls::TlsAcceptor;
use tracing::Instrument;

#[derive(Error, Debug)]
pub enum Error {
    #[error("Network error: {0}")]
    Network(io::Error),
    #[error("Input error: {0}")]
    Input(io::Error),
    #[error("Event queue overflow")]
    Overflow,
}

pub async fn run(
    listen: SocketAddr,
    acceptor: Option<TlsAcceptor>,
    password: &str,
    switch_keys: &HashSet<Key>,
    propagate_switch_keys: bool,
) -> Result<!, Error> {
    let listener = TcpListener::bind(&listen).await.map_err(Error::Network)?;
    tracing::info!("Listening on {}", listen);

    let mut monitor = Monitor::new();
    let mut devices = Slab::<Device>::new();
    let mut clients = Slab::<(Sender<_>, SocketAddr)>::new();
    let mut current = 0;
    let mut previous = 0;
    let mut changed = false;
    let mut pressed_keys = HashSet::new();
    // What each target has been sent and not ended yet, per (device, target).
    let mut held = HashMap::<(usize, usize), Held>::new();
    // Each device's multitouch slot, once it has reported one, whichever target got the report.
    let mut slots = HashMap::<usize, i32>::new();

    let (events_sender, mut events_receiver) = mpsc::channel(1);

    loop {
        let event = async { events_receiver.recv().await.unwrap() };

        tokio::select! {
            result = listener.accept() => {
                let (stream, addr) = result.map_err(Error::Network)?;
                let acceptor = acceptor.clone();
                let password = password.to_owned();

                // Remove dead clients.
                clients.retain(|_, (client, _)| !client.is_closed());
                held.retain(|&(_, target), _| target == 0 || clients.contains(target - 1));
                if !clients.contains(current) {
                    current = 0;
                }

                let init_updates = devices
                    .iter()
                    .map(|(id, device)| Update::CreateDevice {
                        id,
                        name: device.name.clone(),
                        bus_type: device.bus_type,
                        version: device.version,
                        vendor: device.vendor,
                        product: device.product,
                        rel: device.rel.clone(),
                        abs: device.abs.clone(),
                        keys: device.keys.clone(),
                        properties: device.properties.clone(),
                        delay: device.delay,
                        period: device.period,
                    })
                    .collect();

                let (sender, receiver) = mpsc::channel(1);
                clients.insert((sender, addr));

                let span = tracing::info_span!("connection", %addr);
                tokio::spawn(
                    async move {
                        tracing::info!("Connected");

                        match client(init_updates, receiver, stream, acceptor, &password).await {
                            Ok(()) => tracing::info!("Disconnected"),
                            Err(err) => tracing::error!("Disconnected: {}", err),
                        }
                    }
                    .instrument(span),
                );
            }
            result = monitor.read() => {
                let mut interceptor = result.map_err(Error::Input)?;

                let name = interceptor.name().to_owned();
                let id = devices.vacant_key();
                let version = interceptor.version();
                let bus_type = interceptor.bus_type();
                let vendor = interceptor.vendor();
                let product = interceptor.product();
                let rel = interceptor.rel().collect::<HashSet<_>>();
                let abs = interceptor.abs().collect::<HashMap<_,_>>();
                let keys = interceptor.key().collect::<HashSet<_>>();
                let properties = interceptor.property().collect::<HashSet<_>>();
                let repeat = interceptor.repeat();

                for (_, (sender, _)) in &clients {
                    let update = Update::CreateDevice {
                        id,
                        name: name.clone(),
                        bus_type: bus_type.clone(),
                        version: version.clone(),
                        vendor: vendor.clone(),
                        product: product.clone(),
                        rel: rel.clone(),
                        abs: abs.clone(),
                        keys: keys.clone(),
                        properties: properties.clone(),
                        delay: repeat.delay,
                        period: repeat.period,
                    };

                    let _ = sender.send(update).await;
                }

                let (interceptor_sender, mut interceptor_receiver) = mpsc::channel(32);
                devices.insert(Device {
                    name,
                    bus_type,
                    version,
                    vendor,
                    product,
                    rel,
                    abs,
                    keys,
                    properties,
                    delay: repeat.delay,
                    period: repeat.period,
                    sender: interceptor_sender,
                });

                let events_sender = events_sender.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            event = interceptor.read() => {
                                if event.is_err() | events_sender.send((id, event)).await.is_err() {
                                    break;
                                }
                            }
                            event = interceptor_receiver.recv() => {
                                let event = match event {
                                    Some(event) => event,
                                    None => break,
                                };

                                match interceptor.write(&event).await {
                                    Ok(()) => {},
                                    Err(err) => {
                                        let _ = events_sender.send((id, Err(err))).await;
                                        break;
                                    }
                                }

                                tracing::trace!(%id, "Wrote an event to device");
                            }
                        }
                    }
                });

                let device = &devices[id];

                tracing::info!(
                    %id,
                    name = ?device.name,
                    vendor = %device.vendor,
                    product = %device.product,
                    version = %device.version,
                    "Registered new device"
                );
            }
            (id, result) = event => match result {
                Ok(event) => {
                    let mut press = false;

                    if let Event::Key(KeyEvent { key, down }) = event {
                        if switch_keys.contains(&key) {
                            press = true;

                            match down {
                                true => pressed_keys.insert(key),
                                false => pressed_keys.remove(&key),
                            };
                        }
                    }

                    if let Event::Abs(AbsEvent::Axis {
                        axis: AbsAxis::MtSlot,
                        value,
                    }) = event
                    {
                        slots.insert(id, value);
                    }

                    // Who to send this event to.
                    let mut idx = current;
                    // The target the input leaves, if this event switches.
                    let mut left = None;

                    if press {
                        if pressed_keys.len() == switch_keys.len() {
                            let exists = |idx| idx == 0 || clients.contains(idx - 1);
                            loop {
                                current = (current + 1) % (clients.len() + 1);
                                if exists(current) {
                                    break;
                                }
                            }

                            previous = idx;
                            changed = true;

                            if current != idx {
                                left = Some(idx);
                            }

                            if current != 0 {
                                tracing::info!(idx = %current, addr = %clients[current - 1].1, "Switched client");
                            } else {
                                tracing::info!(idx = %current, "Switched client");
                            }
                        } else if changed {
                            idx = previous;

                            if pressed_keys.is_empty() {
                                changed = false;
                            }
                        }
                    }

                    if !press || propagate_switch_keys {
                        let slot = catch_up(&event, slots.get(&id).copied(), held.get(&(id, idx)));
                        let events = slot
                            .into_iter()
                            .chain([event])
                            .chain(press.then_some(Event::Sync(SyncEvent::All)));

                        send(idx, id, events, &devices, &mut clients, &mut held, &mut current).await?;
                    }

                    // Releases now go to the new target, so whatever the old one still holds
                    // (keys, buttons, touch contacts) would stay pressed there. End it all there.
                    if let Some(left) = left {
                        release(left, &devices, &mut clients, &mut held, &mut current).await?;
                    }
                }
                Err(err) if err.kind() == ErrorKind::BrokenPipe => {
                    for (_, (sender, _)) in &clients {
                        let _ = sender.send(Update::DestroyDevice { id }).await;
                    }
                    devices.remove(id);
                    held.retain(|&(device, _), _| device != id);
                    slots.remove(&id);

                    tracing::info!(%id, "Destroyed device");
                }
                Err(err) => return Err(Error::Input(err)),
            }
        }
    }
}

/// Sends `events` from device `id` to target `idx` (0 is this machine) and records what the
/// target now holds.
async fn send(
    idx: usize,
    id: usize,
    events: impl IntoIterator<Item = Event>,
    devices: &Slab<Device>,
    clients: &mut Slab<(Sender<Update>, SocketAddr)>,
    held: &mut HashMap<(usize, usize), Held>,
    current: &mut usize,
) -> Result<(), Error> {
    if idx == 0 {
        for event in events {
            held.entry((id, 0)).or_default().track(&event);

            // We do a try_send() here rather than a "blocking" send in order to prevent deadlocks.
            // In this scenario, the interceptor task is sending events to the main task,
            // while the main task is simultaneously sending events back to the interceptor.
            // This creates a classic deadlock situation where both tasks are waiting for each other.
            match devices[id].sender.try_send(event) {
                Ok(()) | Err(TrySendError::Closed(_)) => {}
                Err(TrySendError::Full(_)) => return Err(Error::Overflow),
            }
        }

        return Ok(());
    }

    for event in events {
        let Some((sender, _)) = clients.get(idx - 1) else {
            break;
        };

        held.entry((id, idx)).or_default().track(&event);

        if sender.send(Update::Event { id, event }).await.is_err() {
            clients.remove(idx - 1);
            held.retain(|&(_, target), _| target != idx);

            if *current == idx {
                *current = 0;
            }

            break;
        }
    }

    Ok(())
}

/// Ends everything target `idx` still holds from any device.
async fn release(
    idx: usize,
    devices: &Slab<Device>,
    clients: &mut Slab<(Sender<Update>, SocketAddr)>,
    held: &mut HashMap<(usize, usize), Held>,
    current: &mut usize,
) -> Result<(), Error> {
    let mut releases = held
        .iter()
        .filter(|(&(_, target), held)| target == idx && held.holds())
        .map(|(&(id, _), held)| (id, held.release()))
        .collect::<Vec<_>>();
    releases.sort_by_key(|(id, _)| *id);

    for (id, events) in releases {
        send(idx, id, events, devices, clients, held, current).await?;
    }

    Ok(())
}

/// What one target has been sent from one device and not ended yet.
/// The slot event that a target's copy needs before `event`, if `event` belongs to a slot and the
/// copy points at another slot than the device. A device reports its slot only when it changes,
/// and that goes on while its events go to other targets, so a copy can fall behind; a slot event
/// is then applied to the wrong contact. `device` is `None` until the device has reported a slot.
fn catch_up(event: &Event, device: Option<i32>, target: Option<&Held>) -> Option<Event> {
    let slotted = matches!(
        event,
        Event::Abs(AbsEvent::MtToolType { .. })
            | Event::Abs(AbsEvent::Axis {
                axis: AbsAxis::MtTouchMajor
                    | AbsAxis::MtTouchMinor
                    | AbsAxis::MtWidthMajor
                    | AbsAxis::MtWidthMinor
                    | AbsAxis::MtOrientation
                    | AbsAxis::MtPositionX
                    | AbsAxis::MtPositionY
                    | AbsAxis::MtBlobId
                    | AbsAxis::MtTrackingId
                    | AbsAxis::MtPressure
                    | AbsAxis::MtDistance
                    | AbsAxis::MtToolX
                    | AbsAxis::MtToolY,
                ..
            })
    );

    let device = device?;
    let target = target.map_or(0, |held| held.slot);

    (slotted && target != device).then_some(Event::Abs(AbsEvent::Axis {
        axis: AbsAxis::MtSlot,
        value: device,
    }))
}

#[derive(Default)]
struct Held {
    keys: HashSet<Key>,
    // Multitouch slots with a contact (a tracking ID other than -1).
    contacts: HashSet<i32>,
    // The slot that the target's copy of the device points at. A record lives exactly as long as
    // the copy, and a new copy starts at slot 0.
    slot: i32,
}

impl Held {
    fn track(&mut self, event: &Event) {
        match *event {
            Event::Key(KeyEvent { key, down: true }) => {
                self.keys.insert(key);
            }
            Event::Key(KeyEvent { key, down: false }) => {
                self.keys.remove(&key);
            }
            Event::Abs(AbsEvent::Axis {
                axis: AbsAxis::MtSlot,
                value,
            }) => self.slot = value,
            Event::Abs(AbsEvent::Axis {
                axis: AbsAxis::MtTrackingId,
                value,
            }) => {
                if value == -1 {
                    self.contacts.remove(&self.slot);
                } else {
                    self.contacts.insert(self.slot);
                }
            }
            _ => {}
        }
    }

    fn holds(&self) -> bool {
        !self.keys.is_empty() || !self.contacts.is_empty()
    }

    /// Lifts every contact, releases every key and button, and closes the frame.
    fn release(&self) -> Vec<Event> {
        let slot = |value| {
            Event::Abs(AbsEvent::Axis {
                axis: AbsAxis::MtSlot,
                value,
            })
        };
        let lift = || {
            Event::Abs(AbsEvent::Axis {
                axis: AbsAxis::MtTrackingId,
                value: -1,
            })
        };

        let mut events = Vec::new();

        let mut slots = self.contacts.iter().copied().collect::<Vec<_>>();
        slots.sort_unstable();
        for &value in &slots {
            events.push(slot(value));
            events.push(lift());
        }

        for &key in &self.keys {
            events.push(Event::Key(KeyEvent { key, down: false }));
        }

        events.push(Event::Sync(SyncEvent::All));
        events
    }
}

struct Device {
    name: CString,
    bus_type: BusType,
    vendor: u16,
    product: u16,
    version: u16,
    rel: HashSet<RelAxis>,
    abs: HashMap<AbsAxis, AbsInfo>,
    keys: HashSet<Key>,
    properties: HashSet<Property>,
    delay: Option<i32>,
    period: Option<i32>,
    sender: Sender<Event>,
}

#[derive(Error, Debug)]
enum ClientError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("Incompatible client version (got {client}, expected {server})")]
    Version { server: Version, client: Version },
    #[error("Invalid password")]
    Auth,
    #[error(transparent)]
    Rand(#[from] SysError),
}

async fn client(
    init_updates: VecDeque<Update>,
    receiver: Receiver<Update>,
    stream: TcpStream,
    acceptor: Option<TlsAcceptor>,
    password: &str,
) -> Result<(), ClientError> {
    match acceptor {
        Some(acceptor) => {
            let stream = rkvm_net::timeout(rkvm_net::TLS_TIMEOUT, acceptor.accept(stream)).await?;
            tracing::info!("TLS connected");

            session(init_updates, receiver, stream, password).await
        }
        None => session(init_updates, receiver, stream, password).await,
    }
}

async fn session<S: AsyncRead + AsyncWrite + Send + Unpin>(
    mut init_updates: VecDeque<Update>,
    mut receiver: Receiver<Update>,
    stream: S,
    password: &str,
) -> Result<(), ClientError> {
    let mut stream = BufStream::with_capacity(1024, 1024, stream);

    rkvm_net::timeout(rkvm_net::WRITE_TIMEOUT, async {
        Version::CURRENT.encode(&mut stream).await?;
        stream.flush().await?;

        Ok(())
    })
    .await?;

    let version = rkvm_net::timeout(rkvm_net::READ_TIMEOUT, Version::decode(&mut stream)).await?;
    if version != Version::CURRENT {
        return Err(ClientError::Version {
            server: Version::CURRENT,
            client: version,
        });
    }

    let challenge = AuthChallenge::generate().await?;

    rkvm_net::timeout(rkvm_net::WRITE_TIMEOUT, async {
        challenge.encode(&mut stream).await?;
        stream.flush().await?;

        Ok(())
    })
    .await?;

    let response =
        rkvm_net::timeout(rkvm_net::READ_TIMEOUT, AuthResponse::decode(&mut stream)).await?;
    let status = match response.verify(&challenge, password) {
        true => AuthStatus::Passed,
        false => AuthStatus::Failed,
    };

    rkvm_net::timeout(rkvm_net::WRITE_TIMEOUT, async {
        status.encode(&mut stream).await?;
        stream.flush().await?;

        Ok(())
    })
    .await?;

    if status == AuthStatus::Failed {
        return Err(ClientError::Auth);
    }

    tracing::info!("Authenticated successfully");

    let mut interval = time::interval(rkvm_net::PING_INTERVAL);

    loop {
        let recv = async {
            match init_updates.pop_front() {
                Some(update) => Some(update),
                None => receiver.recv().await,
            }
        };

        let update = tokio::select! {
            // Make sure pings have priority.
            // The client could time out otherwise.
            biased;

            _ = interval.tick() => Some(Update::Ping),
            recv = recv => recv,
        };

        let update = match update {
            Some(update) => update,
            None => break,
        };

        let start = Instant::now();
        rkvm_net::timeout(rkvm_net::WRITE_TIMEOUT, async {
            update.encode(&mut stream).await?;
            stream.flush().await?;

            Ok(())
        })
        .await?;
        let duration = start.elapsed();

        if let Update::Ping = update {
            // Keeping these as debug because it's not as frequent as other updates.
            tracing::debug!(?duration, "Sent ping");

            let start = Instant::now();
            rkvm_net::timeout(rkvm_net::READ_TIMEOUT, Pong::decode(&mut stream)).await?;
            let duration = start.elapsed();

            tracing::debug!(?duration, "Received pong");
        }

        tracing::trace!("Wrote an update");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // What the kernel keeps for a copy: the slot pointer and each slot's tracking ID. A new
    // tracking ID in a slot that already has one is what libevdev reports as a "double tracking
    // ID" and discards, losing that contact.
    #[derive(Default)]
    struct Copy {
        slot: i32,
        ids: HashMap<i32, i32>,
        doubles: Vec<(i32, i32)>,
    }

    impl Copy {
        fn apply(&mut self, event: &Event) {
            match *event {
                Event::Abs(AbsEvent::Axis {
                    axis: AbsAxis::MtSlot,
                    value,
                }) => self.slot = value,
                Event::Abs(AbsEvent::Axis {
                    axis: AbsAxis::MtTrackingId,
                    value,
                }) => {
                    let old = self.ids.insert(self.slot, value).unwrap_or(-1);
                    if value != -1 && old != -1 && old != value {
                        self.doubles.push((self.slot, value));
                    }
                }
                _ => {}
            }
        }

        fn contacts(&self) -> usize {
            self.ids.values().filter(|&&id| id != -1).count()
        }
    }

    // One device and two targets (0: this machine, 1: a client), routed as in `run`.
    #[derive(Default)]
    struct Sim {
        current: usize,
        held: HashMap<(usize, usize), Held>,
        slots: HashMap<usize, i32>,
        copies: [Copy; 2],
    }

    impl Sim {
        fn deliver(&mut self, idx: usize, events: Vec<Event>) {
            for event in events {
                self.held.entry((0, idx)).or_default().track(&event);
                self.copies[idx].apply(&event);
            }
        }

        fn device(&mut self, event: Event) {
            if let Event::Abs(AbsEvent::Axis {
                axis: AbsAxis::MtSlot,
                value,
            }) = event
            {
                self.slots.insert(0, value);
            }

            let idx = self.current;
            let slot = catch_up(
                &event,
                self.slots.get(&0).copied(),
                self.held.get(&(0, idx)),
            );
            self.deliver(idx, slot.into_iter().chain([event]).collect());
        }

        fn switch(&mut self, to: usize) {
            let left = self.current;
            self.current = to;
            let events = match self.held.get(&(0, left)) {
                Some(held) if held.holds() => held.release(),
                _ => return,
            };
            self.deliver(left, events);
        }
    }

    fn slot(value: i32) -> Event {
        Event::Abs(AbsEvent::Axis {
            axis: AbsAxis::MtSlot,
            value,
        })
    }

    fn id(value: i32) -> Event {
        Event::Abs(AbsEvent::Axis {
            axis: AbsAxis::MtTrackingId,
            value,
        })
    }

    fn x(value: i32) -> Event {
        Event::Abs(AbsEvent::Axis {
            axis: AbsAxis::MtPositionX,
            value,
        })
    }

    fn syn() -> Event {
        Event::Sync(SyncEvent::All)
    }

    // 2026-12-19, round 4: two fingers rest on the laptop, the input goes to the client, the
    // fingers lift there (the device ends on slot 0), the input comes back, and a one-finger
    // touch followed by a second finger lands on the laptop.
    #[test]
    fn copy_follows_the_device_slot_after_a_round_trip() {
        let mut sim = Sim::default();

        for event in [id(100), slot(1), id(101), syn()] {
            sim.device(event);
        }

        sim.switch(1);
        assert_eq!(sim.copies[0].contacts(), 0, "release lifted both contacts");

        for event in [id(-1), slot(0), id(-1), syn()] {
            sim.device(event);
        }

        sim.switch(0);

        for event in [id(102), x(5), syn(), id(-1), syn(), id(103), syn()] {
            sim.device(event);
        }
        for event in [slot(1), id(104), syn(), slot(0), x(6), syn()] {
            sim.device(event);
        }

        assert_eq!(sim.copies[0].doubles, [], "laptop copy");
        assert_eq!(sim.copies[1].doubles, [], "client copy");
        assert_eq!(sim.copies[0].ids.get(&0), Some(&103));
        assert_eq!(sim.copies[0].ids.get(&1), Some(&104));
    }

    // Until the device reports a slot, nothing is known about it, so nothing is added.
    #[test]
    fn no_catch_up_before_the_device_reports_a_slot() {
        let mut sim = Sim::default();

        sim.switch(1);
        for event in [id(7), x(1), syn()] {
            sim.device(event);
        }

        assert_eq!(sim.copies[1].slot, 0);
        assert_eq!(sim.copies[1].ids.get(&0), Some(&7));
    }
}
