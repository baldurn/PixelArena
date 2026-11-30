//! Sound from the display server, played on a MAX98357A I2S amplifier.
//!
//! Protocol (UDP port 5003): "AUDS" | seq: u32 BE | samples: i16 LE, mono,
//! SAMPLE_RATE. The display server sends a packet every 20 ms.
//!
//! Each packet is written to the I2S DMA queue (at most DMA_DESC x DMA_FRAMES
//! frames, about 65 ms). The amplifier's clock and the server's are not the
//! same, so the queue drifts: when it is full, the rest of a packet is dropped
//! rather than waiting, which keeps the sound in step with the picture; when
//! it runs dry, the driver plays silence.

use std::net::UdpSocket;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

use esp_idf_svc::sys::{self, esp, EspError};
use log::info;

pub const AUDIO_PORT: u16 = 5003;
pub const SAMPLE_RATE: u32 = 22050;
/// MAX98357A wiring
const BCLK_GPIO: i32 = 33;
const LRCLK_GPIO: i32 = 17;
const DOUT_GPIO: i32 = 5;
/// DMA queue: 6 x 240 frames, about 65 ms of sound
const DMA_DESC: u32 = 6;
const DMA_FRAMES: u32 = 240;
const MAGIC: &[u8; 4] = b"AUDS";
const HEADER: usize = 8;

static PACKETS: AtomicU32 = AtomicU32::new(0);
/// Packets that never arrived, from gaps in the sequence numbers
static LOST: AtomicU32 = AtomicU32::new(0);
/// Samples left out because the queue was full
static DROPPED: AtomicU32 = AtomicU32::new(0);
/// Why the sound stopped, if it did; reported in the heartbeat
pub static STOPPED: Mutex<Option<String>> = Mutex::new(None);

struct I2s(sys::i2s_chan_handle_t);

impl I2s {
    fn new() -> Result<Self, EspError> {
        let mut tx: sys::i2s_chan_handle_t = core::ptr::null_mut();
        let chan = sys::i2s_chan_config_t {
            id: sys::i2s_port_t_I2S_NUM_0,
            role: sys::i2s_role_t_I2S_ROLE_MASTER,
            dma_desc_num: DMA_DESC,
            dma_frame_num: DMA_FRAMES,
            // Silence when the queue runs dry, not the last bit of sound again
            auto_clear_before_cb: true,
            ..Default::default()
        };
        // SAFETY: plain C config structs; zero is "unused/false" for the rest
        let mut std: sys::i2s_std_config_t = unsafe { core::mem::zeroed() };
        std.clk_cfg.sample_rate_hz = SAMPLE_RATE;
        std.clk_cfg.clk_src = sys::soc_periph_i2s_clk_src_t_I2S_CLK_SRC_DEFAULT;
        std.clk_cfg.mclk_multiple = sys::i2s_mclk_multiple_t_I2S_MCLK_MULTIPLE_256;
        // Philips I2S, 16-bit stereo; each mono sample goes to both sides
        std.slot_cfg.data_bit_width = sys::i2s_data_bit_width_t_I2S_DATA_BIT_WIDTH_16BIT;
        std.slot_cfg.slot_bit_width = sys::i2s_slot_bit_width_t_I2S_SLOT_BIT_WIDTH_AUTO;
        std.slot_cfg.slot_mode = sys::i2s_slot_mode_t_I2S_SLOT_MODE_STEREO;
        std.slot_cfg.slot_mask = sys::i2s_std_slot_mask_t_I2S_STD_SLOT_BOTH;
        std.slot_cfg.ws_width = 16;
        std.slot_cfg.ws_pol = false;
        std.slot_cfg.bit_shift = true;
        std.slot_cfg.msb_right = true;
        std.gpio_cfg.mclk = -1;
        std.gpio_cfg.bclk = BCLK_GPIO;
        std.gpio_cfg.ws = LRCLK_GPIO;
        std.gpio_cfg.dout = DOUT_GPIO;
        std.gpio_cfg.din = -1;
        unsafe {
            esp!(sys::i2s_new_channel(&chan, &mut tx, core::ptr::null_mut()))?;
            esp!(sys::i2s_channel_init_std_mode(tx, &std))?;
            esp!(sys::i2s_channel_enable(tx))?;
        }
        Ok(Self(tx))
    }

    /// Queues as much of `frames` (interleaved left/right) as fits within
    /// `timeout_ms`; returns how many bytes went in
    fn write(&mut self, frames: &[i16], timeout_ms: u32) -> usize {
        let mut written = 0usize;
        // SAFETY: the driver copies from `frames` before returning
        let _ = unsafe {
            sys::i2s_channel_write(
                self.0,
                frames.as_ptr().cast(),
                core::mem::size_of_val(frames),
                &mut written,
                timeout_ms,
            )
        };
        written
    }
}

pub fn run(socket: UdpSocket) -> anyhow::Result<()> {
    let mut i2s = I2s::new()?;
    info!(
        "audio: I2S BCLK {BCLK_GPIO} LRCLK {LRCLK_GPIO} DOUT {DOUT_GPIO}, {SAMPLE_RATE} Hz, UDP port {AUDIO_PORT}"
    );
    let mut buf = [0u8; 1500];
    let mut stereo: Vec<i16> = Vec::with_capacity(1500);
    let mut last_seq: Option<u32> = None;
    loop {
        let (len, _) = socket.recv_from(&mut buf)?;
        if len < HEADER || &buf[..4] != MAGIC {
            continue;
        }
        let seq = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        if let Some(last) = last_seq {
            let gap = seq.wrapping_sub(last);
            // A big jump is the server restarting, not packets lost
            if (2..1000).contains(&gap) {
                LOST.fetch_add(gap - 1, Ordering::Relaxed);
            }
        }
        last_seq = Some(seq);
        PACKETS.fetch_add(1, Ordering::Relaxed);

        stereo.clear();
        for s in buf[HEADER..len].chunks_exact(2) {
            let v = i16::from_le_bytes([s[0], s[1]]);
            stereo.extend_from_slice(&[v, v]);
        }
        // Wait at most one packet's worth (20 ms) for room, then drop the rest
        let bytes = core::mem::size_of_val(stereo.as_slice());
        let written = i2s.write(&stereo, 20);
        if written < bytes {
            DROPPED.fetch_add(((bytes - written) / 4) as u32, Ordering::Relaxed);
        }
    }
}

pub fn summary() -> String {
    let stopped = STOPPED.lock().map(|s| s.clone()).unwrap_or_default();
    let stopped = stopped.map_or(String::new(), |e| format!(" AUDIO STOPPED: {e}"));
    format!(
        "audio packets {} lost {} dropped {}",
        PACKETS.load(Ordering::Relaxed),
        LOST.load(Ordering::Relaxed),
        DROPPED.load(Ordering::Relaxed),
    ) + &stopped
}
