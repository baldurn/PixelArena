//! Which canvas pixel each LED shows: (controller, strip, LED) <-> (x, y).

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, UdpSocket};
use std::time::{Duration, Instant};

use serde::Deserialize;

// Firmware limits, see udp-demo/src/led.rs
pub const LEDS_PER_STRIP: usize = 144;
/// LEDs one controller output drives: two strips chained (firmware 0.5.0)
pub const LEDS_PER_OUTPUT: usize = 288;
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
                if i >= LEDS_PER_OUTPUT {
                    return Err(format!(
                        "segment {}/{}: runs past LED {}",
                        seg.controller,
                        seg.strip,
                        LEDS_PER_OUTPUT - 1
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

/// One pipe per controller output for a display of `columns` pipes of `leds`
/// LEDs: the controllers' outputs in order (controller by address, then
/// output 0-3) fill columns 0, 1, 2, ... Each output's chain runs down its
/// pipe from LED 0 at the top; a second strip chained after it runs back up
/// and shows the same column, mirrored, so both show the same picture.
/// Outputs beyond the last column are left out.
pub fn strip_per_column(controllers: &[Ipv4Addr], columns: usize, leds: usize) -> Vec<Segment> {
    let mut sorted = controllers.to_vec();
    sorted.sort();
    let length = leds.min(LEDS_PER_STRIP);
    sorted
        .iter()
        .flat_map(|&controller| (0..STRIPS_PER_CONTROLLER).map(move |strip| (controller, strip)))
        .take(columns)
        .enumerate()
        .flat_map(|(x, (controller, strip))| {
            let down = Segment { controller, strip, x: x as i64, y: 0, direction: Direction::Down, length, start: 0 };
            let up = Segment {
                controller,
                strip,
                x: x as i64,
                y: length as i64 - 1,
                direction: Direction::Up,
                length,
                start: length,
            };
            [down, up]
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
    fn one_pipe_per_output_with_mirrored_strip() {
        let a = Ipv4Addr::new(192, 168, 50, 250);
        let b = Ipv4Addr::new(192, 168, 50, 12);
        // Sorted by address: b's four outputs first, then a's; only 6 columns
        let segs = strip_per_column(&[a, b], 6, 144);
        let got: Vec<_> = segs.iter().map(|s| (s.controller, s.strip, s.x, s.y, s.direction, s.start)).collect();
        assert_eq!(got.len(), 12, "two segments per output");
        assert_eq!(got[0], (b, 0, 0, 0, Direction::Down, 0));
        assert_eq!(got[1], (b, 0, 0, 143, Direction::Up, 144));
        assert_eq!(got[6], (b, 3, 3, 0, Direction::Down, 0));
        assert_eq!(got[8], (a, 0, 4, 0, Direction::Down, 0));

        let layout = Layout::new(60, 144, &segs).unwrap();
        // Pixel (x, y) is coloured (x, y, 0)
        let frame: Vec<u8> = (0..60 * 144).flat_map(|p| [(p % 60) as u8, (p / 60) as u8, 0]).collect();
        let packets = layout.packets(&frame, 1);
        let (_, p) = packets.iter().find(|(c, p)| *c == b && p[6] == 1).unwrap();
        assert_eq!(u16::from_be_bytes([p[8], p[9]]), 288, "the whole chain");
        let led = |i: usize| &p[10 + i * 3..10 + i * 3 + 3];
        assert_eq!(led(0), [1, 0, 0], "LED 0: column 1, top row");
        assert_eq!(led(143), [1, 143, 0], "LED 143: bottom row");
        assert_eq!(led(144), [1, 143, 0], "LED 144 mirrors LED 143: bottom row");
        assert_eq!(led(287), [1, 0, 0], "LED 287 mirrors LED 0: top row");
        for k in 0..144 {
            assert_eq!(led(144 + k), led(143 - k));
        }
    }
}
