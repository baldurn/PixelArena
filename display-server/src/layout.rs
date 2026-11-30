//! Which canvas pixel each LED shows: (controller, strip, LED) <-> (x, y).

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};

use serde::Deserialize;

// Firmware limits, see udp-demo/src/led.rs
pub const LEDS_PER_STRIP: usize = 144;
pub const STRIPS_PER_CONTROLLER: u8 = 4;
pub const LED_PORT: u16 = 5002;
const HEARTBEAT_PORT: u16 = 5001;

#[derive(Deserialize, Clone, Copy, Default, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    #[default]
    Right,
    Left,
    Down,
    Up,
}

/// A run of consecutive LEDs on one strip, lying in a straight line on the canvas.
#[derive(Deserialize)]
pub struct Segment {
    pub controller: Ipv4Addr,
    pub strip: u8,
    pub x: i64,
    pub y: i64,
    #[serde(default)]
    pub direction: Direction,
    pub length: usize,
    /// First LED on the strip
    #[serde(default)]
    pub start: usize,
}

pub struct Layout {
    pub width: usize,
    pub height: usize,
    /// (controller, strip) -> canvas pixel number for each LED, None if unused
    strips: BTreeMap<(Ipv4Addr, u8), Vec<Option<usize>>>,
    pub controllers: Vec<Ipv4Addr>,
}

impl Layout {
    pub fn new(width: usize, height: usize, segments: &[Segment]) -> Result<Self, String> {
        let mut strips: BTreeMap<_, Vec<Option<usize>>> = BTreeMap::new();
        for seg in segments {
            if seg.strip >= STRIPS_PER_CONTROLLER {
                return Err(format!(
                    "segment {}/{}: strip must be 0..{}",
                    seg.controller,
                    seg.strip,
                    STRIPS_PER_CONTROLLER - 1
                ));
            }
            let (dx, dy) = match seg.direction {
                Direction::Right => (1, 0),
                Direction::Left => (-1, 0),
                Direction::Down => (0, 1),
                Direction::Up => (0, -1),
            };
            let leds = strips.entry((seg.controller, seg.strip)).or_default();
            for k in 0..seg.length {
                let (x, y, i) = (seg.x + k as i64 * dx, seg.y + k as i64 * dy, seg.start + k);
                if !(0..width as i64).contains(&x) || !(0..height as i64).contains(&y) {
                    return Err(format!(
                        "segment {}/{}: LED {k} at ({x}, {y}) is off the canvas",
                        seg.controller, seg.strip
                    ));
                }
                if i >= LEDS_PER_STRIP {
                    return Err(format!(
                        "segment {}/{}: runs past LED {}",
                        seg.controller,
                        seg.strip,
                        LEDS_PER_STRIP - 1
                    ));
                }
                if leds.len() <= i {
                    leds.resize(i + 1, None);
                }
                leds[i] = Some(y as usize * width + x as usize);
            }
        }
        let mut controllers: Vec<_> = strips.keys().map(|&(c, _)| c).collect();
        controllers.dedup();
        Ok(Self { width, height, strips, controllers })
    }

    /// Each strip is a row, left to right; controllers stack top to bottom.
    pub fn default_for(controllers: &[Ipv4Addr]) -> Result<Self, String> {
        let segments: Vec<_> = controllers
            .iter()
            .enumerate()
            .flat_map(|(n, &controller)| {
                (0..STRIPS_PER_CONTROLLER).map(move |strip| Segment {
                    controller,
                    strip,
                    x: 0,
                    y: (n * STRIPS_PER_CONTROLLER as usize + strip as usize) as i64,
                    direction: Direction::Right,
                    length: LEDS_PER_STRIP,
                    start: 0,
                })
            })
            .collect();
        Self::new(
            LEDS_PER_STRIP,
            STRIPS_PER_CONTROLLER as usize * controllers.len(),
            &segments,
        )
    }

    /// frame: width*height*3 RGB bytes -> LEDF packet for each strip
    pub fn packets(&self, frame: &[u8], frame_id: u16) -> Vec<(Ipv4Addr, Vec<u8>)> {
        self.strips
            .iter()
            .map(|(&(controller, strip), leds)| {
                let mut packet = Vec::with_capacity(10 + leds.len() * 3);
                packet.extend_from_slice(b"LEDF");
                packet.extend_from_slice(&frame_id.to_be_bytes());
                packet.extend_from_slice(&[strip, 0]);
                packet.extend_from_slice(&(leds.len() as u16).to_be_bytes());
                for led in leds {
                    match led {
                        Some(p) => packet.extend_from_slice(&frame[p * 3..p * 3 + 3]),
                        None => packet.extend_from_slice(&[0, 0, 0]),
                    }
                }
                (controller, packet)
            })
            .collect()
    }
}

/// One pipe per strip for a display of `columns` pipes of `leds` LEDs: the
/// controllers' strips in order (controller by address, then strip 0-3) fill
/// columns 0, 1, 2, ..., each strip running up its pipe from LED 0 at the
/// bottom. Strips beyond the last column are left out.
pub fn strip_per_column(controllers: &[Ipv4Addr], columns: usize, leds: usize) -> Vec<Segment> {
    let mut sorted = controllers.to_vec();
    sorted.sort();
    sorted
        .iter()
        .flat_map(|&controller| (0..STRIPS_PER_CONTROLLER).map(move |strip| (controller, strip)))
        .take(columns)
        .enumerate()
        .map(|(x, (controller, strip))| Segment {
            controller,
            strip,
            x: x as i64,
            y: leds as i64 - 1,
            direction: Direction::Up,
            length: leds.min(LEDS_PER_STRIP),
            start: 0,
        })
        .collect()
}

/// Controllers that send heartbeats within `wait`.
pub fn discover(wait: Duration) -> std::io::Result<Vec<Ipv4Addr>> {
    let socket = UdpSocket::bind(("0.0.0.0", HEARTBEAT_PORT))?;
    socket.set_read_timeout(Some(Duration::from_millis(200)))?;
    let mut found = Vec::new();
    let mut buf = [0u8; 1500];
    let end = Instant::now() + wait;
    while Instant::now() < end {
        if let Ok((_, std::net::SocketAddr::V4(addr))) = socket.recv_from(&mut buf) {
            found.push(*addr.ip());
        }
    }
    found.sort();
    found.dedup();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_pipe_per_strip() {
        let a = Ipv4Addr::new(192, 168, 50, 250);
        let b = Ipv4Addr::new(192, 168, 50, 12);
        // Sorted by address: b's strips first, then a's; only 6 columns
        let segs = strip_per_column(&[a, b], 6, 144);
        let got: Vec<_> = segs.iter().map(|s| (s.controller, s.strip, s.x, s.y, s.direction)).collect();
        assert_eq!(got.len(), 6);
        assert_eq!(got[0], (b, 0, 0, 143, Direction::Up));
        assert_eq!(got[3], (b, 3, 3, 143, Direction::Up));
        assert_eq!(got[4], (a, 0, 4, 143, Direction::Up));
        // Fits the canvas: LED 0 bottom row, LED 143 top row
        let layout = Layout::new(60, 144, &segs).unwrap();
        let frame: Vec<u8> = (0..60 * 144).flat_map(|p| [(p % 60) as u8, (p / 60) as u8, 0]).collect();
        let packets = layout.packets(&frame, 1);
        let (_, first) = packets.iter().find(|(c, p)| *c == b && p[6] == 0).unwrap();
        assert_eq!(&first[10..13], &[0, 143, 0], "LED 0 shows column 0, bottom row");
        assert_eq!(&first[10 + 143 * 3..10 + 144 * 3], &[0, 0, 0], "LED 143 shows the top row");
    }
}
