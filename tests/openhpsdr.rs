#![cfg(all(feature = "openhpsdr", not(target_arch = "wasm32")))]

//! Exercise the real network worker through the public API. The simulated radio
//! only listens on loopback and advances the stream by sending one EP6 at a time.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::thread;
use std::time::Duration;

use num_complex::Complex32;
use seify::{impls::OpenHpsdr, Device, Driver, DynDevice, Error, Registry, RxStreamer, TxStreamer};

struct Radio(UdpSocket);

impl Radio {
    fn new() -> Self {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        Self(socket)
    }

    fn args(&self) -> String {
        format!(
            "driver=openhpsdr,addr=127.0.0.1,port={},protocol=1",
            self.0.local_addr().unwrap().port()
        )
    }

    fn receive<const N: usize>(&self) -> ([u8; N], SocketAddr) {
        let mut data = [0; 2048];
        let (n, from) = self.0.recv_from(&mut data).unwrap();
        assert_eq!(n, N);
        (data[..n].try_into().unwrap(), from)
    }

    fn discover<T>(&self, id: u8, status: u8, action: impl FnOnce() -> T) -> T {
        thread::scope(|scope| {
            scope.spawn(|| {
                let (request, from) = self.receive::<63>();
                assert_eq!(&request[..3], &[0xef, 0xfe, 2]);
                assert!(request[3..].iter().all(|&b| b == 0));
                let mut reply = [0; 60];
                reply[..11]
                    .copy_from_slice(&[0xef, 0xfe, status, 0, 1, 2, 0xab, 0xcd, 0xef, 73, id]);
                self.0.send_to(&reply[..10], from).unwrap();
                self.0.send_to(&reply, from).unwrap();
            });
            action()
        })
    }

    fn open(&self) -> DynDevice {
        self.discover(6, 2, || DynDevice::from_args(self.args()).unwrap())
    }

    fn start(&self, speed: u8) -> (SocketAddr, Vec<[u8; 5]>) {
        let mut commands = Vec::new();
        for seq in 0..8u32 {
            let (packet, _) = self.receive::<1032>();
            assert_eq!(packet[..4], [0xef, 0xfe, 1, 2]);
            assert_eq!(packet[4..8], seq.to_be_bytes());
            assert_eq!(packet[8..13], [0x7f, 0x7f, 0x7f, 0, speed]);
            assert_eq!(packet[15], 4);
            assert_eq!(packet[520..523], [0x7f; 3]);
            assert_eq!(packet[523] & 1, 0);
            assert!(packet[16..520]
                .iter()
                .chain(&packet[528..])
                .all(|&b| b == 0));
            commands.push(packet[523..528].try_into().unwrap());
        }
        let (start, from) = self.receive::<64>();
        assert_eq!(start[..4], [0xef, 0xfe, 4, 1]);
        (from, commands)
    }

    fn ep6(&self, peer: SocketAddr, seq: u32) {
        let mut data = [0u8; 1032];
        data[..4].copy_from_slice(&[0xef, 0xfe, 1, 6]);
        data[4..8].copy_from_slice(&seq.to_be_bytes());
        data[8..11].fill(0x7f);
        data[520..523].fill(0x7f);
        data[16..24].copy_from_slice(&[0x80, 0, 0, 0x40, 0, 0, 0xff, 0xff]);
        data[528..534].copy_from_slice(&[0x7f, 0xff, 0xff, 0x80, 0, 0]);
        self.0.send_to(&data, peer).unwrap();
    }

    fn ep2(&self, keyed: bool) -> [u8; 1032] {
        let (packet, _) = self.receive::<1032>();
        assert_eq!(packet[..4], [0xef, 0xfe, 1, 2]);
        assert_eq!(packet[11], u8::from(keyed));
        assert_eq!(packet[523] & 1, u8::from(keyed));
        if !keyed {
            assert!(packet[16..520]
                .iter()
                .chain(&packet[528..])
                .all(|&b| b == 0));
            if packet[523] == 0x12 {
                assert_eq!(packet[524..528], [0; 4]);
            }
        }
        packet
    }

    fn stop(&self) {
        for _ in 0..3 {
            self.ep2(false);
        }
        let (stop, _) = self.receive::<64>();
        assert_eq!(stop[..4], [0xef, 0xfe, 4, 0]);
    }
}

#[test]
fn discovery_and_open_check_board_status_and_identity() {
    let radio = Radio::new();
    let registry = Registry::default();
    let devices = radio.discover(6, 2, || registry.probe(radio.args()).unwrap());
    assert_eq!(devices.len(), 1);
    let descriptor = &devices[0];
    assert_eq!(descriptor.driver(), Driver::OpenHpsdr);
    assert_eq!(
        descriptor.args().get::<String>("model").unwrap(),
        "Hermes-Lite 2"
    );
    let device = radio.discover(6, 2, || registry.open(descriptor).unwrap());
    assert_eq!(device.id().unwrap(), "00:01:02:ab:cd:ef");
    assert_eq!(device.info().unwrap().get::<u8>("firmware").unwrap(), 73);
    assert!(matches!(
        radio.discover(6, 3, || registry.open(descriptor)),
        Err(Error::Busy)
    ));
    assert!(matches!(
        DynDevice::from_args("driver=openhpsdr,protocol=2"),
        Err(Error::InvalidArgument { .. })
    ));
    assert!(matches!(
        DynDevice::from_args("driver=openhpsdr,addr=bad"),
        Err(Error::InvalidArgument { .. })
    ));
}

#[test]
fn typed_hermes_uses_attenuator_and_shared_controls() {
    let radio = Radio::new();
    let device = radio.discover(1, 2, || {
        Device::<OpenHpsdr>::from_args(radio.args()).unwrap()
    });
    let other = device.to_dyn();
    let rx = device.rx(0).unwrap();
    rx.gain().element("ATT").set(-17.0).unwrap();
    assert_eq!(other.rx(0).unwrap().gain().value().unwrap(), Some(-17.0));
    assert!(rx.gain().set(1.0).is_err());
    assert!(rx.gain().element("LNA").value().is_err());
    assert!(other.tx_streamer_with_args(&[0], "pa=true").is_err());
    let mut stream = rx.streamer().unwrap();
    stream.activate().unwrap();
    let (_, commands) = radio.start(0);
    assert!(commands.contains(&[0x14, 0, 0, 0, 0x31]));
    drop(stream);
    radio.stop();
}

#[test]
fn lite2_config_partial_reads_sequence_wrap_and_overrun() {
    let radio = Radio::new();
    let device = radio.open();
    let caps = device.capabilities().unwrap();
    assert!(caps.full_duplex);
    assert_eq!(caps.rx_channels.len(), 1);
    assert_eq!(caps.tx_channels.len(), 1);
    assert!(caps.tx_channels[0].controls.gain_range.is_none());
    assert!(device.rx(1).is_err());
    assert!(device.rx_streamer(&[]).is_err());
    assert!(device.tx_streamer(&[0, 0]).is_err());
    let ch = device.rx(0).unwrap();
    ch.frequency().component("RF").set(14_074_000.4).unwrap();
    assert_eq!(ch.frequency().value().unwrap(), 14_074_000.0);
    ch.sample_rate().set(96_000.0).unwrap();
    ch.gain().element("LNA").set(24.0).unwrap();
    assert!(ch.frequency().set(f64::NAN).is_err());
    assert!(ch.gain().set(48.5).is_err());
    assert!(ch.sample_rate().set(44_100.0).is_err());
    let mut rx = ch.streamer().unwrap();
    let mut samples = [Complex32::default(); 126];
    assert_eq!(rx.mtu().unwrap(), 126);
    assert!(matches!(
        rx.read(&mut [&mut samples], 0),
        Err(Error::StreamInactive)
    ));
    assert!(rx.activate_at(Some(1)).unwrap_err().is_unsupported());
    rx.activate().unwrap();
    let (peer, commands) = radio.start(1);
    assert!(commands.contains(&[0x14, 0, 0, 0, 0x64]));
    assert!(commands
        .iter()
        .any(|c| c[0] == 4 && c[1..] == 14_074_000u32.to_be_bytes()));
    assert!(matches!(
        ch.streamer().unwrap().activate(),
        Err(Error::Busy)
    ));
    assert!(matches!(ch.sample_rate().set(192_000.0), Err(Error::Busy)));
    assert!(rx.read(&mut [], 0).is_err());
    let mut broken = [0; 1032];
    broken[..4].copy_from_slice(&[0xef, 0xfe, 1, 6]);
    broken[8..11].fill(0x7f);
    radio.0.send_to(&broken, peer).unwrap();
    assert!(matches!(
        rx.read(&mut [&mut samples], 5_000),
        Err(Error::Timeout)
    ));

    radio.ep6(peer, u32::MAX);
    assert_eq!(rx.read(&mut [&mut samples[..63]], 500_000).unwrap(), 63);
    assert_eq!(samples[0], Complex32::new(-1.0, -0.5));
    assert_eq!(rx.read(&mut [&mut samples], 0).unwrap(), 63);
    assert_eq!(samples[0], Complex32::new(8_388_607.0 / 8_388_608.0, 1.0));
    radio.ep6(peer, u32::MAX); // duplicate
    radio.ep6(peer, 0);
    radio.ep2(false);
    assert_eq!(rx.read(&mut [&mut samples], 500_000).unwrap(), 126);
    assert!(matches!(
        rx.read(&mut [&mut samples], 0),
        Err(Error::Timeout)
    ));
    radio.ep6(peer, 2);
    assert!(matches!(
        rx.read(&mut [&mut samples], 500_000),
        Err(Error::Overrun)
    ));
    assert_eq!(rx.read(&mut [&mut samples], 0).unwrap(), 126);
    rx.deactivate().unwrap();
    radio.stop();
}

#[test]
fn duplex_tx_conjugates_clips_and_unkeys_while_rx_continues() {
    let radio = Radio::new();
    let device = radio.discover(6, 2, || {
        DynDevice::from_args(format!("{},n2adr=true", radio.args())).unwrap()
    });
    let ch = device.tx(0).unwrap();
    ch.frequency().set(14_200_000.0).unwrap();
    assert!(ch.sample_rate().set(96_000.0).is_err());
    assert_eq!(ch.sample_rate().value().unwrap(), 48_000.0);
    let mut tx = device
        .tx_streamer_with_args(&[0], "drive=32,pa=true")
        .unwrap();
    let mut rx = device.rx_streamer(&[0]).unwrap();
    let tone = [Complex32::new(2.0, 0.5); 127];
    assert!(matches!(
        tx.write(&[&tone], None, true, 0),
        Err(Error::StreamInactive)
    ));
    rx.activate().unwrap();
    tx.activate().unwrap();
    let (peer, commands) = radio.start(0);
    assert!(commands
        .iter()
        .any(|c| c[0] == 2 && c[1..] == 14_200_000u32.to_be_bytes()));
    assert!(matches!(ch.frequency().set(14_100_000.0), Err(Error::Busy)));
    assert!(tx
        .write(&[&tone], Some(0), true, 0)
        .unwrap_err()
        .is_unsupported());
    assert!(tx.write(&[], None, true, 0).is_err());
    // Activation alone and an incomplete packet both leave the radio unkeyed.
    assert_eq!(tx.write(&[&tone[..63]], None, false, 0).unwrap(), 63);
    radio.ep6(peer, 0);
    assert_eq!(radio.ep2(false)[13], 68 << 1);
    tx.write_all(&[&tone[63..]], None, true, 0).unwrap();
    radio.ep6(peer, 1);
    let packet = radio.ep2(true);
    assert_eq!(packet[13], 72 << 1);
    assert_eq!(packet[523..528], [0x13, 32, 8, 0, 0]);
    let slot = [0, 0, 0, 0, 0x7f, 0xfe, 0xc0, 0];
    assert_eq!(packet[16..24], slot);
    assert_eq!(packet[528..536], slot);
    assert_eq!(packet[1024..], slot);
    radio.ep6(peer, 2);
    let tail = radio.ep2(true);
    assert_eq!(tail[16..24], slot);
    assert!(tail[24..520].iter().chain(&tail[528..]).all(|&b| b == 0));
    radio.ep6(peer, 3);
    assert_eq!(radio.ep2(false)[523..528], [0x12, 0, 0, 0, 0]);
    tx.deactivate().unwrap();
    radio.ep6(peer, 4);
    radio.ep2(false);
    let mut samples = [Complex32::default(); 630];
    assert_eq!(rx.read(&mut [&mut samples], 500_000).unwrap(), 630);
    drop(rx);
    radio.stop();
}

#[test]
fn tx_only_paces_on_ep6_and_drains_on_deactivate() {
    let radio = Radio::new();
    let device = radio.open();
    device.rx(0).unwrap().sample_rate().set(384_000.0).unwrap();
    let mut tx = device.tx_streamer(&[0]).unwrap();
    tx.activate().unwrap();
    let (peer, commands) = radio.start(3);
    assert!(commands.contains(&[0x1e, 0, 0, 30, 0]));
    assert!(commands.contains(&[0x2e, 0, 0, 20, 40]));
    let data = [Complex32::new(0.5, 0.125); 127];
    tx.write_all(&[&data], None, true, 0).unwrap();
    let check = thread::spawn(move || {
        for seq in 0..24 {
            radio.ep6(peer, seq);
            if seq % 8 == 7 {
                let packet = radio.ep2(seq < 16);
                assert_eq!(&packet[4..8], &(8 + seq / 8).to_be_bytes());
                if seq == 7 {
                    assert_eq!(packet[523..528], [0x13, 16, 0, 0, 0]);
                }
            }
        }
        radio.stop();
    });
    tx.deactivate().unwrap();
    check.join().unwrap();
}

#[test]
fn queue_limits_timeouts_and_cancellation_on_drop() {
    let radio = Radio::new();
    let device = radio.open();
    let mut tx = device.tx_streamer(&[0]).unwrap();
    tx.activate().unwrap();
    radio.start(0);
    let data = [Complex32::new(1.0, 0.0); 4096];
    let count = tx.write(&[&data], None, false, 0).unwrap();
    assert!(count > 0 && count < data.len());
    assert!(matches!(
        tx.write(&[&data], None, false, 0),
        Err(Error::Timeout)
    ));
    assert!(matches!(
        tx.write_all(&[&data], None, true, 5_000),
        Err(Error::Timeout)
    ));
    drop(tx);
    radio.stop();
    let mut rx = device.rx_streamer(&[0]).unwrap();
    rx.activate().unwrap();
    let (peer, _) = radio.start(0);
    radio.ep6(peer, 1);
    radio.ep2(false);
    rx.deactivate().unwrap();
    radio.stop();
}

#[test]
fn lost_clock_clears_mox_and_wakes_waiters() {
    let radio = Radio::new();
    let device = radio.open();
    let mut tx = device.tx_streamer(&[0]).unwrap();
    let mut rx = device.rx_streamer(&[0]).unwrap();
    tx.activate().unwrap();
    rx.activate().unwrap();
    let (peer, _) = radio.start(0);
    let mut samples = [Complex32::new(0.1, 0.0); 126];
    tx.write_all(&[&samples], None, false, 0).unwrap();
    radio.ep6(peer, 0);
    radio.ep2(true);
    assert_eq!(rx.read(&mut [&mut samples], 500_000).unwrap(), 126);
    // No further EP6, including the packet that normally clocks MOX off.
    assert!(matches!(
        rx.read(&mut [&mut samples], 1_000_000),
        Err(Error::DeviceDisconnected)
    ));
    radio.stop();
    assert!(matches!(
        tx.write(&[&samples], None, false, 0),
        Err(Error::DeviceDisconnected)
    ));
}

#[test]
fn tx_joining_rx_sends_new_frequency_before_mox() {
    let radio = Radio::new();
    let device = radio.open();
    let mut rx = device.rx_streamer(&[0]).unwrap();
    rx.activate().unwrap();
    let (peer, _) = radio.start(0);
    let ch = device.tx(0).unwrap();
    ch.frequency().set(3_550_000.0).unwrap();
    let mut tx = ch.streamer().unwrap();
    tx.activate().unwrap();
    tx.write_all(&[&[Complex32::new(1.0, 0.0)]], None, true, 0)
        .unwrap();
    radio.ep6(peer, 0);
    let tune = radio.ep2(false);
    assert_eq!(tune[523], 2);
    assert_eq!(tune[524..528], 3_550_000u32.to_be_bytes());
    radio.ep6(peer, 1);
    radio.ep2(true);
    drop(tx);
    radio.ep6(peer, 2);
    assert_eq!(radio.ep2(false)[523..528], [0x12, 0, 0, 0, 0]);
    drop(rx);
    radio.stop();
}
