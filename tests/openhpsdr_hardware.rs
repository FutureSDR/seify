#![cfg(all(feature = "openhpsdr", not(target_arch = "wasm32")))]

use std::net::Ipv4Addr;

use num_complex::Complex32;
use seify::{impls::OpenHpsdr, Device, RxStreamer};

#[test]
#[ignore = "requires an idle Hermes or Hermes-Lite 2 at OPENHPSDR_ADDR"]
fn receive_from_radio() -> Result<(), Box<dyn std::error::Error>> {
    let addr: Ipv4Addr = std::env::var("OPENHPSDR_ADDR")?.parse()?;
    let device = Device::<OpenHpsdr>::from_args(format!("driver=openhpsdr,addr={addr}"))?;
    println!("{:?}", device.info()?);
    let channel = device.rx(0)?;
    channel.frequency().set(7_100_000.0)?;
    channel.sample_rate().set(96_000.0)?;
    let mut rx = channel.streamer()?;
    let mut samples = [Complex32::default(); 4096];
    rx.activate()?;
    let mut received = 0;
    while received < samples.len() {
        let n = rx.read(&mut [&mut samples[received..]], 1_000_000)?;
        assert!(n > 0);
        received += n;
    }
    rx.deactivate()?;
    assert!(samples
        .iter()
        .all(|s| s.re.abs() <= 1.0 && s.im.abs() <= 1.0));
    println!("Received {received} complex samples");
    Ok(())
}
