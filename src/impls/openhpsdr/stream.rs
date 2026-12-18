use std::collections::VecDeque;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use num_complex::Complex32;

use super::protocol::{decode, start_stop, Config, Encoder, MTU};
use crate::{streamer::expect_buffer_count, Capability, Direction, Error};

const RX_CAPACITY: usize = MTU * 256;
const TX_CAPACITY: usize = MTU * 16;

pub(super) struct State {
    pub config: Config,
    rx_active: bool,
    pub tx_active: bool,
    failed: bool,
    rx: VecDeque<Complex32>,
    tx: VecDeque<Complex32>,
    overrun: bool,
    keyed: bool,
    ending: bool,
}

impl State {
    pub fn running(&self) -> bool {
        self.rx_active || self.tx_active
    }

    fn finish_burst(&mut self) {
        // A final incomplete packet needs silence, never repeat old samples.
        self.tx
            .resize(self.tx.len().div_ceil(MTU) * MTU, Complex32::default());
        self.ending = !self.tx.is_empty() || self.keyed;
    }

    fn output(&mut self, encoder: &mut Encoder) -> [u8; 1032] {
        // If a transmitter joined an existing session, tune it before MOX.
        let iq = if self.tx.len() >= MTU && encoder.sent_tx_hz == Some(self.config.tx_hz) {
            Some(std::array::from_fn(|_| self.tx.pop_front().unwrap()))
        } else {
            None
        };
        let packet = encoder.packet(self.config, iq.as_ref());
        self.keyed = encoder.keyed;
        if !self.keyed && self.tx.is_empty() {
            self.ending = false;
        }
        packet
    }
}

struct Shared {
    state: Mutex<State>,
    ready: Condvar,
}

/// One UDP socket and radio clock serve both directions, including TX-only
/// operation. The lifecycle lock serializes first start and last stop across
/// cloned devices. The worker only takes the state lock.
pub(super) struct Session {
    peer: SocketAddrV4,
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<io::Result<()>>>>,
}

impl Session {
    pub fn new(peer: SocketAddrV4, config: Config) -> Self {
        Self {
            peer,
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    config,
                    rx_active: false,
                    tx_active: false,
                    failed: false,
                    rx: VecDeque::new(),
                    tx: VecDeque::new(),
                    overrun: false,
                    keyed: false,
                    ending: false,
                }),
                ready: Condvar::new(),
            }),
            worker: Mutex::new(None),
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.shared.state.lock().unwrap()
    }

    fn wait(
        &self,
        start: Instant,
        timeout_us: i64,
        ready: impl Fn(&State) -> bool,
    ) -> Result<MutexGuard<'_, State>, Error> {
        let mut state = self.state();
        while !state.failed {
            if ready(&state) {
                return Ok(state);
            }
            state = if timeout_us < 0 {
                self.shared.ready.wait(state).unwrap()
            } else {
                let left = Duration::from_micros(timeout_us as u64)
                    .checked_sub(start.elapsed())
                    .filter(|d| !d.is_zero())
                    .ok_or(Error::Timeout)?;
                self.shared.ready.wait_timeout(state, left).unwrap().0
            };
        }
        Err(Error::DeviceDisconnected)
    }

    fn activate(&self, tx: Option<TxOptions>) -> Result<(), Error> {
        let mut worker = self.worker.lock().unwrap();
        let mut state = self.state();
        if worker.is_none() {
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
            socket.connect(self.peer)?;
            socket.set_read_timeout(Some(Duration::from_millis(20)))?;
            socket.set_write_timeout(Some(Duration::from_millis(20)))?;
            let shared = self.shared.clone();
            let config = state.config;
            // Publish the active flag below before the worker takes the lock.
            *worker = Some(
                thread::Builder::new()
                    .name("seify-openhpsdr".into())
                    .spawn(move || {
                        let result = run(&socket, config, &shared);
                        if result.is_err() {
                            shared.state.lock().unwrap().failed = true;
                            shared.ready.notify_all();
                        }
                        result
                    })?,
            );
            state.failed = false;
        }
        if state.failed {
            return Err(Error::DeviceDisconnected);
        }
        if let Some(options) = tx {
            if state.tx_active {
                return Err(Error::Busy);
            }
            state.config.drive = options.drive;
            state.config.pa = options.pa;
            state.tx_active = true;
        } else {
            if state.rx_active {
                return Err(Error::Busy);
            }
            state.rx_active = true;
        }
        Ok(())
    }

    fn stop(&self, direction: Direction, drain: bool) -> Result<(), Error> {
        let mut worker = self.worker.lock().unwrap();
        let mut state = self.state();
        let mut result = Ok(());
        if direction == Direction::Tx {
            if drain {
                state.finish_burst();
                drop(state);
                // At most 16 packets (42 ms) plus the unkey packet. Bound
                // shutdown even if the radio stops providing the EP6 clock.
                result = self.wait(Instant::now(), 250_000, |s| !s.ending).map(drop);
                state = self.state();
            }
            state.tx_active = false;
            state.tx.clear();
            // If RX is still running and a keyed TX handle is dropped,
            // require an unkeyed packet before accepting another burst.
            state.ending = state.keyed;
            state.config.drive = 0;
            state.config.pa = false;
        } else {
            state.rx_active = false;
            state.rx.clear();
            state.overrun = false;
        }
        if !state.running() {
            drop(state);
            if let Some(handle) = worker.take() {
                let stopped = handle.join().map_err(|_| Error::DeviceDisconnected)?;
                let mut state = self.state();
                state.keyed = false;
                state.ending = false;
                stopped?;
            }
        }
        result
    }
}

fn run(socket: &UdpSocket, config: Config, shared: &Shared) -> io::Result<()> {
    let mut encoder = Encoder::default();
    // Prime the radio with a full control cycle before starting its clock.
    for _ in 0..8 {
        socket.send(&encoder.packet(config, None))?;
    }
    socket.send(&start_stop(true))?;
    let result = pump(socket, shared, &mut encoder);
    // Always try to release MOX and disable the PA before STOP, even if a
    // previous UDP operation failed. Keep the hardware watchdog enabled.
    let config = shared.state.lock().unwrap().config;
    for _ in 0..3 {
        let _ = socket.send(&encoder.packet(config, None));
    }
    let stopped = socket.send(&start_stop(false));
    result.and(stopped.map(|_| ()))
}

fn pump(socket: &UdpSocket, shared: &Shared, encoder: &mut Encoder) -> io::Result<()> {
    let mut input = [0; 2048];
    let mut expected = None;
    let mut credit = 0;
    let mut last_packet = Instant::now();
    loop {
        if !shared.state.lock().unwrap().running() {
            return Ok(());
        }
        if last_packet.elapsed() >= Duration::from_secs(1)
            || (encoder.keyed && last_packet.elapsed() >= Duration::from_millis(100))
        {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "OpenHPSDR RX clock lost",
            ));
        }
        let len = match socket.recv(&mut input) {
            Ok(len) => len,
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                ) =>
            {
                continue
            }
            Err(e) => return Err(e),
        };
        let Some((seq, samples)) = decode(&input[..len]) else {
            continue;
        };
        let gap = seq.wrapping_sub(expected.unwrap_or(seq));
        if gap > i32::MAX as u32 {
            continue; // duplicate or late packet
        }
        expected = Some(seq.wrapping_add(1));
        last_packet = Instant::now();
        let mut state = shared.state.lock().unwrap();
        if !state.running() {
            return Ok(());
        }
        if state.rx_active {
            if gap != 0 || state.rx.len() + MTU > RX_CAPACITY {
                state.rx.clear();
                state.overrun = true;
            }
            state.rx.extend(samples);
        }

        // EP2 always runs at 48 kS/s. With one receiver, EP6 has the same
        // samples per packet and runs at 1, 2, 4 or 8 times that speed.
        credit += 1;
        if credit == 1 << state.config.speed {
            credit = 0;
            socket.send(&state.output(encoder))?;
        }
        shared.ready.notify_all();
    }
}

/// Single-channel Protocol 1 receive stream.
pub struct RxStreamer {
    session: Arc<Session>,
    active: bool,
}

impl RxStreamer {
    pub(super) fn new(session: Arc<Session>) -> Self {
        Self {
            session,
            active: false,
        }
    }
}

impl crate::RxStreamer for RxStreamer {
    fn mtu(&self) -> Result<usize, Error> {
        Ok(MTU)
    }

    fn activate_at(&mut self, time_ns: Option<i64>) -> Result<(), Error> {
        if time_ns.is_some() {
            return Err(Error::unsupported(Capability::TimedActivation));
        }
        if !self.active {
            self.session.activate(None)?;
            self.active = true;
        }
        Ok(())
    }

    fn deactivate_at(&mut self, time_ns: Option<i64>) -> Result<(), Error> {
        if time_ns.is_some() {
            return Err(Error::unsupported(Capability::TimedDeactivation));
        }
        if std::mem::take(&mut self.active) {
            self.session.stop(Direction::Rx, false)?;
        }
        Ok(())
    }

    fn read(&mut self, buffers: &mut [&mut [Complex32]], timeout_us: i64) -> Result<usize, Error> {
        expect_buffer_count(buffers.len(), 1)?;
        if !self.active {
            return Err(Error::StreamInactive);
        }
        let dst = &mut buffers[0];
        if dst.is_empty() {
            return Ok(0);
        }
        let mut state = self.session.wait(Instant::now(), timeout_us, |s| {
            s.overrun || !s.rx.is_empty()
        })?;
        if std::mem::take(&mut state.overrun) {
            return Err(Error::Overrun);
        }
        let n = dst.len().min(state.rx.len());
        for (out, sample) in dst.iter_mut().zip(state.rx.drain(..n)) {
            *out = sample;
        }
        Ok(n)
    }
}

impl Drop for RxStreamer {
    fn drop(&mut self) {
        if self.active {
            let _ = self.session.stop(Direction::Rx, false);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct TxOptions {
    pub drive: u8,
    pub pa: bool,
}

/// Single-channel Protocol 1 transmitter. Explicit deactivation drains the
/// final packet. Dropping the stream cancels unsent samples.
pub struct TxStreamer {
    session: Arc<Session>,
    options: TxOptions,
    active: bool,
}

impl TxStreamer {
    pub(super) fn new(session: Arc<Session>, options: TxOptions) -> Self {
        Self {
            session,
            options,
            active: false,
        }
    }

    fn enqueue(
        &self,
        buffers: &[&[Complex32]],
        at_ns: Option<i64>,
        end_burst: bool,
        timeout_us: i64,
        all: bool,
    ) -> Result<usize, Error> {
        expect_buffer_count(buffers.len(), 1)?;
        if at_ns.is_some() {
            return Err(Error::unsupported_reason(
                Capability::TxStreaming,
                "timed writes are unavailable",
            ));
        }
        if !self.active {
            return Err(Error::StreamInactive);
        }
        let start = Instant::now();
        let data = buffers[0];
        let mut written = 0;
        loop {
            let mut state = self.session.wait(start, timeout_us, |s| {
                data.is_empty() || (!s.ending && s.tx.len() < TX_CAPACITY)
            })?;
            let n = (TX_CAPACITY - state.tx.len()).min(data.len() - written);
            state.tx.extend(&data[written..written + n]);
            written += n;
            if written == data.len() {
                if end_burst {
                    state.finish_burst();
                }
                return Ok(written);
            }
            if !all {
                return Ok(written);
            }
        }
    }
}

impl crate::TxStreamer for TxStreamer {
    fn mtu(&self) -> Result<usize, Error> {
        Ok(MTU)
    }

    fn activate_at(&mut self, time_ns: Option<i64>) -> Result<(), Error> {
        if time_ns.is_some() {
            return Err(Error::unsupported(Capability::TimedActivation));
        }
        if !self.active {
            self.session.activate(Some(self.options))?;
            self.active = true;
        }
        Ok(())
    }

    fn deactivate_at(&mut self, time_ns: Option<i64>) -> Result<(), Error> {
        if time_ns.is_some() {
            return Err(Error::unsupported(Capability::TimedDeactivation));
        }
        if std::mem::take(&mut self.active) {
            self.session.stop(Direction::Tx, true)?;
        }
        Ok(())
    }

    fn write(
        &mut self,
        buffers: &[&[Complex32]],
        at_ns: Option<i64>,
        end_burst: bool,
        timeout_us: i64,
    ) -> Result<usize, Error> {
        self.enqueue(buffers, at_ns, end_burst, timeout_us, false)
    }

    fn write_all(
        &mut self,
        buffers: &[&[Complex32]],
        at_ns: Option<i64>,
        end_burst: bool,
        timeout_us: i64,
    ) -> Result<(), Error> {
        self.enqueue(buffers, at_ns, end_burst, timeout_us, true)
            .map(drop)
    }
}

impl Drop for TxStreamer {
    fn drop(&mut self) {
        if self.active {
            let _ = self.session.stop(Direction::Tx, false);
        }
    }
}
