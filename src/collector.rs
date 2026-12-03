use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::telemetry::{self, Metrics, Sample, Store};

const TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    source: String,
    endpoint: SocketAddr,
    unit: u8,
    interval_seconds: u64,
    transport: Transport,
    blocks: Vec<Block>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Transport {
    ModbusTcp,
    SolarmanV5 { logger_serial: u32 },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Block {
    table: Table,
    address: u16,
    length: u16,
    readings: Vec<Reading>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Table {
    Holding,
    Input,
}

impl Table {
    fn function(self) -> u8 {
        match self {
            Self::Holding => 3,
            Self::Input => 4,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reading {
    metric: Metric,
    offset: usize,
    format: Encoding,
    scale: f64,
    #[serde(default)]
    low_word_first: bool,
    invalid_raw: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Metric {
    PvW,
    LoadW,
    GridW,
    BatteryW,
    SocPct,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Encoding {
    U16,
    I16,
    U32,
    I32,
}

impl Encoding {
    fn words(self) -> usize {
        match self {
            Self::U16 | Self::I16 => 1,
            Self::U32 | Self::I32 => 2,
        }
    }
}

impl Config {
    fn validate(&self) -> Result<()> {
        ensure!(
            (5..=30).contains(&self.interval_seconds),
            "interval_seconds must be 5–30"
        );
        ensure!((1..=247).contains(&self.unit), "unit must be 1–247");
        ensure!(
            !self.endpoint.ip().is_unspecified() && self.endpoint.port() != 0,
            "invalid device endpoint"
        );
        if let Transport::SolarmanV5 { logger_serial } = self.transport {
            ensure!(logger_serial != 0, "Solarman requires the logger serial");
        }
        ensure!(
            (1..=8).contains(&self.blocks.len()),
            "use 1–8 register blocks"
        );
        let mut metrics = HashSet::new();
        for block in &self.blocks {
            ensure!(
                (1..=32).contains(&block.length),
                "register block length must be 1–32"
            );
            ensure!(
                block.address.checked_add(block.length - 1).is_some(),
                "register block exceeds address range"
            );
            ensure!(
                (1..=8).contains(&block.readings.len()),
                "use 1–8 readings per block"
            );
            for reading in &block.readings {
                let words = reading.format.words();
                ensure!(
                    reading.offset <= usize::from(block.length)
                        && words <= usize::from(block.length) - reading.offset,
                    "reading falls outside its register block"
                );
                ensure!(
                    reading.scale.is_finite() && reading.scale != 0.0,
                    "invalid register scale"
                );
                ensure!(
                    words == 2 || !reading.low_word_first,
                    "word order applies to 32-bit fields"
                );
                ensure!(
                    metrics.insert(reading.metric) || reading.metric == Metric::PvW,
                    "duplicate metric {:?}",
                    reading.metric
                );
            }
        }
        let mut check = telemetry::demo(telemetry::now());
        check.source = self.source.clone();
        check.validate(telemetry::now())?;
        Ok(())
    }

    fn sample(&self) -> Result<Sample> {
        let mut stream = TcpStream::connect_timeout(&self.endpoint, TIMEOUT)?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        let mut metrics = Metrics::default();
        let mut pv_complete = true;
        for (index, block) in self.blocks.iter().enumerate() {
            let registers = read_registers(
                &mut stream,
                self.transport,
                self.unit,
                index as u8 + 1,
                block,
            )
            .with_context(|| format!("read register block at {}", block.address))?;
            for field in &block.readings {
                let value = field.decode(&registers);
                match field.metric {
                    Metric::PvW => {
                        pv_complete &= value.is_some();
                        if let Some(watts) = value {
                            *metrics.pv_w.get_or_insert(0.0) += watts;
                        }
                    }
                    Metric::LoadW => metrics.load_w = value,
                    Metric::GridW => metrics.grid_w = value,
                    Metric::BatteryW => metrics.battery_w = value,
                    Metric::SocPct => metrics.soc_pct = value,
                }
            }
        }
        if !pv_complete {
            metrics.pv_w = None;
        }
        let sample = Sample {
            version: telemetry::VERSION,
            source: self.source.clone(),
            timestamp: telemetry::now(),
            metrics,
        };
        sample.validate(telemetry::now())?;
        Ok(sample)
    }
}

impl Reading {
    fn decode(&self, registers: &[u16]) -> Option<f64> {
        let first = registers[self.offset];
        let raw = if self.format.words() == 1 {
            u32::from(first)
        } else {
            let second = registers[self.offset + 1];
            let (high, low) = if self.low_word_first {
                (second, first)
            } else {
                (first, second)
            };
            (u32::from(high) << 16) | u32::from(low)
        };
        if self.invalid_raw == Some(raw) {
            return None;
        }
        let number = match self.format {
            Encoding::U16 | Encoding::U32 => f64::from(raw),
            Encoding::I16 => f64::from(first as i16),
            Encoding::I32 => f64::from(raw as i32),
        };
        Some(number * self.scale)
    }
}

pub fn run(config: &Path, db: Option<&Path>, once: bool) -> Result<()> {
    let config: Config =
        serde_json::from_reader(fs::File::open(config)?).context("decode collector profile")?;
    config.validate()?;
    if once {
        println!("{}", serde_json::to_string(&config.sample()?)?);
        return Ok(());
    }
    let mut store = Store::open(db.context("collector database is required")?)?;
    let mut delay = config.interval_seconds;
    let mut failing = false;
    loop {
        match config.sample() {
            Ok(sample) => {
                store.put(&sample)?;
                if failing {
                    eprintln!("collector connection recovered");
                }
                failing = false;
                delay = config.interval_seconds;
            }
            Err(error) => {
                if !failing {
                    eprintln!("collector: {error:#}");
                }
                failing = true;
                delay = (delay * 2).min(120);
            }
        }
        thread::sleep(Duration::from_secs(delay));
    }
}

fn read_registers(
    stream: &mut TcpStream,
    transport: Transport,
    unit: u8,
    sequence: u8,
    block: &Block,
) -> Result<Vec<u16>> {
    let address = block.address.to_be_bytes();
    let count = block.length.to_be_bytes();
    let function = block.table.function();
    let request = [unit, function, address[0], address[1], count[0], count[1]];
    let pdu = match transport {
        Transport::ModbusTcp => {
            let mut packet = vec![0, sequence, 0, 0, 0, 6];
            packet.extend(request);
            stream.write_all(&packet)?;
            let mut header = [0; 6];
            stream.read_exact(&mut header)?;
            ensure!(
                header[..4] == [0, sequence, 0, 0],
                "unexpected Modbus TCP header"
            );
            let length = usize::from(u16::from_be_bytes([header[4], header[5]]));
            ensure!(
                (3..=67).contains(&length),
                "invalid Modbus TCP payload length"
            );
            let mut pdu = vec![0; length];
            stream.read_exact(&mut pdu)?;
            pdu
        }
        Transport::SolarmanV5 { logger_serial } => {
            let mut payload = vec![0; 15];
            payload[0] = 2;
            payload.extend(request);
            payload.extend(crc(&request).to_le_bytes());
            stream.write_all(&v5_packet(0x45, [sequence, 0], logger_serial, &payload))?;
            solarman_response(stream, logger_serial, sequence, block.length)?
        }
    };
    ensure!(pdu[0] == unit, "unexpected Modbus unit");
    if pdu[1] == function | 0x80 {
        bail!("Modbus exception {}", pdu[2]);
    }
    let bytes = usize::from(block.length) * 2;
    ensure!(
        pdu[1] == function && usize::from(pdu[2]) == bytes && pdu.len() == bytes + 3,
        "unexpected Modbus response function or length"
    );
    Ok(pdu[3..]
        .chunks_exact(2)
        .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
        .collect())
}

fn v5_packet(control: u8, sequence: [u8; 2], serial: u32, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0xa5];
    frame.extend((payload.len() as u16).to_le_bytes());
    frame.extend([0x10, control]);
    frame.extend(sequence);
    frame.extend(serial.to_le_bytes());
    frame.extend(payload);
    frame.extend([checksum(&frame[1..]), 0x15]);
    frame
}

fn solarman_response(
    stream: &mut TcpStream,
    serial: u32,
    sequence: u8,
    registers: u16,
) -> Result<Vec<u8>> {
    for _ in 0..5 {
        let mut header = [0; 11];
        stream.read_exact(&mut header)?;
        let length = usize::from(u16::from_le_bytes([header[1], header[2]]));
        ensure!(
            header[0] == 0xa5
                && header[3] == 0x10
                && header[7..] == serial.to_le_bytes()
                && length <= 512,
            "invalid Solarman header"
        );
        let mut body = vec![0; length + 2];
        stream.read_exact(&mut body)?;
        ensure!(
            body[length + 1] == 0x15
                && body[length] == checksum(&header[1..]).wrapping_add(checksum(&body[..length])),
            "invalid Solarman checksum or trailer"
        );
        if matches!(header[4], 0x41 | 0x42 | 0x43 | 0x47 | 0x48) {
            let mut reply = [0; 10];
            reply[1] = 1;
            reply[2..6].copy_from_slice(&(telemetry::now() as u32).to_le_bytes());
            stream.write_all(&v5_packet(
                header[4] - 0x30,
                [header[5].wrapping_add(1), header[6]],
                serial,
                &reply,
            ))?;
            continue;
        }
        ensure!(
            header[4] == 0x15 && header[5] == sequence && length >= 19 && body[..2] == [2, 1],
            "unexpected Solarman response"
        );
        let mut rtu = &body[14..length];
        let expected = if rtu[1] & 0x80 != 0 {
            5
        } else {
            5 + usize::from(registers) * 2
        };
        if rtu.len() == expected + 2 && rtu.ends_with(&[0, 0]) {
            rtu = &rtu[..expected];
        }
        ensure!(rtu.len() == expected, "unexpected RTU response length");
        let (pdu, trailer) = rtu.split_at(rtu.len() - 2);
        ensure!(crc(pdu).to_le_bytes() == trailer, "invalid Modbus RTU CRC");
        return Ok(pdu.to_vec());
    }
    bail!("Solarman logger did not return the requested register data")
}

fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte))
}

fn crc(bytes: &[u8]) -> u16 {
    let mut crc = 0xffff;
    for &byte in bytes {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xa001
            } else {
                crc >> 1
            };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn solarman_reads_fragmented_data_with_heartbeat_and_signed_register() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let config = Config {
            source: "test".into(),
            endpoint: listener.local_addr()?,
            unit: 1,
            interval_seconds: 10,
            transport: Transport::SolarmanV5 {
                logger_serial: 123456789,
            },
            blocks: vec![Block {
                table: Table::Holding,
                address: 0,
                length: 2,
                readings: vec![
                    Reading {
                        metric: Metric::GridW,
                        offset: 0,
                        format: Encoding::I16,
                        scale: 1.0,
                        low_word_first: false,
                        invalid_raw: None,
                    },
                    Reading {
                        metric: Metric::SocPct,
                        offset: 1,
                        format: Encoding::U16,
                        scale: 0.1,
                        low_word_first: false,
                        invalid_raw: None,
                    },
                ],
            }],
        };
        let device = thread::spawn(move || -> Result<()> {
            let (mut socket, _) = listener.accept()?;
            socket.set_read_timeout(Some(TIMEOUT))?;
            let mut request = [0; 36];
            socket.read_exact(&mut request)?;
            assert_eq!(&request[26..34], &[1, 3, 0, 0, 0, 2, 0xc4, 0x0b]);
            let mut reply = vec![0; 14];
            reply[0..2].copy_from_slice(&[2, 1]);
            let data = [1, 3, 4, 0xff, 0x9c, 0x02, 0xee];
            reply.extend(data);
            reply.extend(crc(&data).to_le_bytes());
            reply.extend([0, 0]);
            let response = v5_packet(0x15, [1, 0], 123456789, &reply);
            socket.write_all(&v5_packet(0x47, [20, 0], 123456789, &[]))?;
            let mut heartbeat = [0; 23];
            socket.read_exact(&mut heartbeat)?;
            assert_eq!(heartbeat[4], 0x17);
            for part in response.chunks(3) {
                socket.write_all(part)?;
            }
            Ok(())
        });
        config.validate()?;
        let sample = config.sample()?;
        device.join().unwrap()?;
        assert_eq!(sample.metrics.grid_w, Some(-100.0));
        assert_eq!(sample.metrics.soc_pct, Some(75.0));
        assert_eq!(sample.metrics.pv_w, None);
        Ok(())
    }
}
