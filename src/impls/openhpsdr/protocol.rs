//! Metis encapsulates two 512-byte Ozy frames per UDP datagram.
//! See the OpenHPSDR USB protocol and the Hermes-Lite 2 protocol wiki.

use num_complex::Complex32;

use super::discovery::Board;

pub(super) const RATES: [u32; 4] = [48_000, 96_000, 192_000, 384_000];
pub(super) const MTU: usize = 126;
pub(super) type Samples = [Complex32; MTU];
const SYNC: [u8; 3] = [0x7f; 3];

pub(super) fn start_stop(start: bool) -> [u8; 64] {
    let mut packet = [0; 64];
    packet[..4].copy_from_slice(&[0xef, 0xfe, 4, u8::from(start)]);
    packet
}

fn signed24(bytes: &[u8]) -> f32 {
    i32::from_be_bytes([bytes[0], bytes[1], bytes[2], 0]) as f32 / 2_147_483_648.0
}

pub(super) fn decode(packet: &[u8]) -> Option<(u32, Samples)> {
    if packet.len() != 1032 || packet[..4] != [0xef, 0xfe, 1, 6] {
        return None;
    }
    let seq = u32::from_be_bytes(packet[4..8].try_into().unwrap());
    let mut samples = [Complex32::default(); MTU];
    for (frame, block) in packet[8..]
        .as_chunks::<512>()
        .0
        .iter()
        .zip(samples.as_chunks_mut::<63>().0)
    {
        if frame[..3] != SYNC {
            return None;
        }
        // One receiver: I24, Q24 and two microphone bytes. Conjugate in
        // both directions to use the same spectrum orientation as rustsdr.
        for (slot, sample) in frame[8..].as_chunks::<8>().0.iter().zip(block) {
            *sample = Complex32::new(signed24(slot), -signed24(&slot[3..]));
        }
    }
    Some((seq, samples))
}

#[derive(Clone, Copy)]
pub(super) struct Config {
    pub board: Board,
    pub rx_hz: u32,
    pub tx_hz: u32,
    pub speed: u8,
    pub gain: i8,
    pub n2adr: bool,
    pub drive: u8,
    pub pa: bool,
}

impl Config {
    fn filter(&self, keyed: bool) -> u8 {
        if !self.n2adr {
            return 0;
        }
        // N2ADR low-pass relays and the 0x40 high-pass selector.
        match if keyed { self.tx_hz } else { self.rx_hz } {
            0..=2_500_000 => 1,
            2_500_001..=4_500_000 => 66,
            4_500_001..=7_500_000 => 68,
            7_500_001..=14_500_000 => 72,
            14_500_001..=21_500_000 => 80,
            _ => 96,
        }
    }

    fn gain_code(&self, keyed: bool) -> u8 {
        match self.board {
            Board::Hermes => 0x20 | (-self.gain) as u8,
            Board::Lite2 if keyed && self.pa => 0x40,
            Board::Lite2 => 0x40 | (self.gain + 12) as u8,
        }
    }

    fn command(&self, address: u8, keyed: bool) -> [u8; 5] {
        let data = match address {
            0x02 => self.tx_hz.to_be_bytes(),
            0x04 => self.rx_hz.to_be_bytes(),
            0x12 if keyed => [self.drive, u8::from(self.pa) << 3, 0, 0],
            0x12 => [0; 4],
            0x14 => [0, 0, 0, self.gain_code(keyed)],
            // HL2: disable the CW keyer and CWX. Set PTT hang and TX FIFO
            // latency in milliseconds as for voice/data in rustsdr.
            0x1e => [0, 0, 30, 0],
            0x2e => [0, 0, 20, 40],
            _ => unreachable!(),
        };
        [
            address | u8::from(keyed),
            data[0],
            data[1],
            data[2],
            data[3],
        ]
    }
}

#[derive(Default)]
pub(super) struct Encoder {
    seq: u32,
    slot: usize,
    pub keyed: bool,
    pub sent_tx_hz: Option<u32>,
}

fn quantize(value: f32, board: Board) -> [u8; 2] {
    let sample = (value.clamp(-1.0, 1.0) * 32767.0).round() as i16;
    match board {
        Board::Hermes => sample,
        // Keep the low bit clear even if CWX was enabled by a previous host.
        Board::Lite2 => sample & !1,
    }
    .to_be_bytes()
}

impl Encoder {
    pub fn packet(&mut self, config: Config, samples: Option<&Samples>) -> [u8; 1032] {
        let keyed = samples.is_some();
        let mut packet = [0; 1032];
        packet[..4].copy_from_slice(&[0xef, 0xfe, 1, 2]);
        packet[4..8].copy_from_slice(&self.seq.to_be_bytes());
        self.seq = self.seq.wrapping_add(1);

        // First frame always selects one receiver with independent RX/TX NCOs.
        // On transitions update drive and PA immediately in the second frame.
        let address = if keyed != self.keyed {
            0x12
        } else if self.sent_tx_hz != Some(config.tx_hz) {
            0x02
        } else {
            let cycle: &[u8] = match config.board {
                Board::Hermes => &[0x04, 0x12, 0x14, 0x02],
                Board::Lite2 => &[0x04, 0x12, 0x14, 0x1e, 0x2e, 0x02],
            };
            let next = cycle[self.slot];
            self.slot = (self.slot + 1) % cycle.len();
            next
        };
        if address == 0x02 {
            self.sent_tx_hz = Some(config.tx_hz);
        }
        self.keyed = keyed;
        let commands = [
            [
                u8::from(keyed),
                config.speed,
                config.filter(keyed) << 1,
                0,
                4,
            ],
            config.command(address, keyed),
        ];
        for (index, frame) in packet[8..].as_chunks_mut::<512>().0.iter_mut().enumerate() {
            frame[..3].copy_from_slice(&SYNC);
            frame[3..8].copy_from_slice(&commands[index]);
            if let Some(iq) = samples {
                // Leave L/R zero. Some HL2 firmware treats audio as commands.
                for (slot, sample) in frame[8..]
                    .as_chunks_mut::<8>()
                    .0
                    .iter_mut()
                    .zip(&iq[index * 63..])
                {
                    slot[4..6].copy_from_slice(&quantize(sample.re, config.board));
                    slot[6..8].copy_from_slice(&quantize(-sample.im, config.board));
                }
            }
        }
        packet
    }
}
