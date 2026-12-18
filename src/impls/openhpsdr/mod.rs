//! Native OpenHPSDR Protocol 1 (Metis/UDP) for Hermes and Hermes-Lite 2.
//!
//! The synchronous backend exposes a single receiver and transmitter. Both
//! streams can run concurrently and share the same UDP session. Discovery and
//! opening leave the radio idle. Only queued TX samples request transmission.

mod discovery;
mod protocol;
mod stream;

use std::sync::Arc;

use discovery::{discover, Board, Radio};
use protocol::{Config, RATES};
pub use stream::{RxStreamer, TxStreamer};
use stream::{Session, TxOptions};

use crate::{
    Args, Capability, DeviceInfo, Direction, Driver, Error, FrequencyControl, GainControl, Range,
    RangeItem, RxDevice, SampleRateControl, TxDevice,
};

/// An opened Protocol 1 radio. Clones share settings and stream ownership.
#[derive(Clone)]
pub struct OpenHpsdr {
    radio: Arc<Radio>,
    session: Arc<Session>,
}

impl OpenHpsdr {
    /// Probe over IPv4, optionally targeting a single `addr` or filtering by MAC `serial`.
    pub fn probe(args: &Args) -> Result<Vec<Args>, Error> {
        let n2adr = args.map().contains_key("n2adr") && args.get::<bool>("n2adr")?;
        Ok(discover(args)?
            .iter()
            .map(|radio| {
                let mut descriptor = radio.args();
                if n2adr {
                    descriptor.set("n2adr", "true");
                }
                descriptor
            })
            .collect())
    }

    /// Discover and open the first matching idle radio without starting it.
    pub fn open<A: TryInto<Args>>(args: A) -> Result<Self, Error> {
        let args = args
            .try_into()
            .map_err(|_| Error::invalid_argument("args", "failed to convert args"))?;
        let n2adr = args.map().contains_key("n2adr") && args.get::<bool>("n2adr")?;
        let radio = discover(&args)?
            .into_iter()
            .next()
            .ok_or(Error::DeviceNotFound)?;
        if radio.busy {
            return Err(Error::Busy);
        }
        if n2adr && radio.board != Board::Lite2 {
            return Err(Error::invalid_argument("n2adr", "requires Hermes-Lite 2"));
        }
        let config = Config {
            board: radio.board,
            rx_hz: 7_100_000,
            tx_hz: 7_100_000,
            speed: 0,
            gain: 0,
            n2adr,
            drive: 0,
            pa: false,
        };
        Ok(Self {
            session: Arc::new(Session::new(radio.peer, config)),
            radio: Arc::new(radio),
        })
    }

    fn gain_name(&self) -> &'static str {
        match self.radio.board {
            Board::Hermes => "ATT",
            Board::Lite2 => "LNA",
        }
    }
}

impl DeviceInfo for OpenHpsdr {
    fn driver(&self) -> Driver {
        Driver::OpenHpsdr
    }

    fn id(&self) -> Result<String, Error> {
        Ok(self.radio.serial.clone())
    }

    fn info(&self) -> Result<Args, Error> {
        let mut args = self.radio.args();
        args.set("n2adr", self.session.state().config.n2adr.to_string());
        Ok(args)
    }

    fn num_channels(&self, _direction: Direction) -> Result<usize, Error> {
        Ok(1)
    }

    fn full_duplex(&self) -> Result<bool, Error> {
        Ok(true)
    }
}

crate::impl_dyn_device_backend!(OpenHpsdr => [rx, tx, frequency, sample_rate, gain]);
crate::registry::impl_typed_device_backend!(OpenHpsdr, Driver::OpenHpsdr);

fn check_channel(direction: Direction, channel: usize) -> Result<(), Error> {
    if channel != 0 {
        return Err(Error::invalid_channel(direction, channel, 1));
    }
    Ok(())
}

fn check_name(name: &str, expected: &str) -> Result<(), Error> {
    if name != expected {
        return Err(Error::invalid_argument(
            "name",
            format!("expected {expected}"),
        ));
    }
    Ok(())
}

impl RxDevice for OpenHpsdr {
    type RxStreamer = RxStreamer;

    fn rx_streamer(&self, channels: &[usize], _args: Args) -> Result<RxStreamer, Error> {
        if channels != [0] {
            return Err(Error::invalid_argument("channels", "expected RX channel 0"));
        }
        Ok(RxStreamer::new(self.session.clone()))
    }
}

impl TxDevice for OpenHpsdr {
    type TxStreamer = TxStreamer;

    fn tx_streamer(&self, channels: &[usize], args: Args) -> Result<TxStreamer, Error> {
        if channels != [0] {
            return Err(Error::invalid_argument("channels", "expected TX channel 0"));
        }
        let drive = if args.map().contains_key("drive") {
            args.get::<u8>("drive")?
        } else {
            16
        };
        let pa = args.map().contains_key("pa") && args.get::<bool>("pa")?;
        if pa && self.radio.board != Board::Lite2 {
            return Err(Error::invalid_argument("pa", "requires Hermes-Lite 2"));
        }
        Ok(TxStreamer::new(
            self.session.clone(),
            TxOptions { drive, pa },
        ))
    }
}

impl FrequencyControl for OpenHpsdr {
    fn frequency_range(&self, direction: Direction, channel: usize) -> Result<Range, Error> {
        check_channel(direction, channel)?;
        let max = match self.radio.board {
            Board::Hermes => 55_000_000.0,
            Board::Lite2 => 38_000_000.0,
        };
        Range::new(vec![RangeItem::Interval(10_000.0, max)])
    }

    fn frequency(&self, direction: Direction, channel: usize) -> Result<f64, Error> {
        check_channel(direction, channel)?;
        let config = self.session.state().config;
        Ok(f64::from(match direction {
            Direction::Rx => config.rx_hz,
            Direction::Tx => config.tx_hz,
        }))
    }

    fn set_frequency(
        &self,
        direction: Direction,
        channel: usize,
        frequency: f64,
        _args: Args,
    ) -> Result<(), Error> {
        let range = self.frequency_range(direction, channel)?;
        if !range.contains(frequency) {
            return Err(Error::out_of_range("frequency", range, frequency));
        }
        let hz = frequency.round() as u32;
        let mut state = self.session.state();
        match direction {
            Direction::Rx => state.config.rx_hz = hz,
            Direction::Tx if state.tx_active && state.config.tx_hz != hz => {
                return Err(Error::Busy)
            }
            Direction::Tx => state.config.tx_hz = hz,
        }
        Ok(())
    }

    fn frequency_components(
        &self,
        direction: Direction,
        channel: usize,
    ) -> Result<Vec<String>, Error> {
        check_channel(direction, channel)?;
        Ok(vec!["RF".into()])
    }

    fn component_frequency_range(
        &self,
        direction: Direction,
        channel: usize,
        name: &str,
    ) -> Result<Range, Error> {
        check_name(name, "RF")?;
        self.frequency_range(direction, channel)
    }

    fn component_frequency(
        &self,
        direction: Direction,
        channel: usize,
        name: &str,
    ) -> Result<f64, Error> {
        check_name(name, "RF")?;
        self.frequency(direction, channel)
    }

    fn set_component_frequency(
        &self,
        direction: Direction,
        channel: usize,
        name: &str,
        frequency: f64,
    ) -> Result<(), Error> {
        check_name(name, "RF")?;
        self.set_frequency(direction, channel, frequency, Args::new())
    }
}

impl SampleRateControl for OpenHpsdr {
    fn sample_rate(&self, direction: Direction, channel: usize) -> Result<f64, Error> {
        check_channel(direction, channel)?;
        let speed = match direction {
            Direction::Rx => self.session.state().config.speed,
            Direction::Tx => 0,
        };
        Ok(f64::from(RATES[speed as usize]))
    }

    fn set_sample_rate(
        &self,
        direction: Direction,
        channel: usize,
        rate: f64,
    ) -> Result<(), Error> {
        let range = self.get_sample_rate_range(direction, channel)?;
        if !range.contains(rate) {
            return Err(Error::out_of_range("sample_rate", range, rate));
        }
        if direction == Direction::Rx {
            let speed = RATES.iter().position(|&r| f64::from(r) == rate).unwrap() as u8;
            let mut state = self.session.state();
            if state.running() && state.config.speed != speed {
                return Err(Error::Busy);
            }
            state.config.speed = speed;
        }
        Ok(())
    }

    fn get_sample_rate_range(&self, direction: Direction, channel: usize) -> Result<Range, Error> {
        check_channel(direction, channel)?;
        let rates = match direction {
            Direction::Rx => &RATES[..],
            Direction::Tx => &RATES[..1],
        };
        Range::new(
            rates
                .iter()
                .map(|&r| RangeItem::Value(f64::from(r)))
                .collect(),
        )
    }
}

fn check_rx_gain(direction: Direction, channel: usize) -> Result<(), Error> {
    check_channel(direction, channel)?;
    if direction == Direction::Tx {
        return Err(Error::unsupported(Capability::Gain));
    }
    Ok(())
}

impl GainControl for OpenHpsdr {
    fn gain_elements(&self, direction: Direction, channel: usize) -> Result<Vec<String>, Error> {
        check_rx_gain(direction, channel)?;
        Ok(vec![self.gain_name().into()])
    }

    fn set_gain(&self, direction: Direction, channel: usize, gain: f64) -> Result<(), Error> {
        let range = self.gain_range(direction, channel)?;
        if !range.contains(gain) {
            return Err(Error::out_of_range("gain", range, gain));
        }
        self.session.state().config.gain = gain as i8;
        Ok(())
    }

    fn gain(&self, direction: Direction, channel: usize) -> Result<Option<f64>, Error> {
        check_rx_gain(direction, channel)?;
        Ok(Some(f64::from(self.session.state().config.gain)))
    }

    fn gain_range(&self, direction: Direction, channel: usize) -> Result<Range, Error> {
        check_rx_gain(direction, channel)?;
        Range::new(vec![match self.radio.board {
            Board::Hermes => RangeItem::Step(-31.0, 0.0, 1.0),
            Board::Lite2 => RangeItem::Step(-12.0, 48.0, 1.0),
        }])
    }

    fn set_gain_element(
        &self,
        direction: Direction,
        channel: usize,
        name: &str,
        gain: f64,
    ) -> Result<(), Error> {
        check_name(name, self.gain_name())?;
        self.set_gain(direction, channel, gain)
    }

    fn gain_element(
        &self,
        direction: Direction,
        channel: usize,
        name: &str,
    ) -> Result<Option<f64>, Error> {
        check_name(name, self.gain_name())?;
        self.gain(direction, channel)
    }

    fn gain_element_range(
        &self,
        direction: Direction,
        channel: usize,
        name: &str,
    ) -> Result<Range, Error> {
        check_name(name, self.gain_name())?;
        self.gain_range(direction, channel)
    }
}
