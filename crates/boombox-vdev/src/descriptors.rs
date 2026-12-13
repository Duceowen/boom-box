//! The USB descriptors of the pretend sound card.
//!
//! USB Audio Class 1, full speed, 48 kHz, 16-bit stereo, which the in-box
//! Windows USB audio driver handles with no driver of ours:
//!
//! - Interface 0: audio control. Two paths: USB streaming → speaker
//!   (terminals 1 → 2) and microphone → USB streaming (terminals 3 → 4).
//! - Interface 1: the playback stream, isochronous OUT endpoint 0x01.
//! - Interface 2: the recording stream, isochronous IN endpoint 0x82.
//!
//! One millisecond of audio is 48 frames × 2 channels × 2 bytes = 192 bytes,
//! exactly one packet per USB frame.

pub const VENDOR_ID: u16 = 0x1209; // pid.codes, for open-source hardware
pub const PRODUCT_ID: u16 = 0x0001; // pid.codes test PID
pub const BCD_DEVICE: u16 = 0x0100;

pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
pub const BYTES_PER_SAMPLE: usize = 2;
pub const PACKET_BYTES: usize = 48 * CHANNELS * BYTES_PER_SAMPLE;

pub const EP_PLAYBACK: u8 = 0x01;
pub const EP_RECORD: u8 = 0x82;
pub const NUM_INTERFACES: u8 = 3;

pub const STRINGS: [&str; 3] = ["Boom-Box", "Boom-Box Prototype", "0001"];

pub fn device() -> Vec<u8> {
    let [vid_lo, vid_hi] = VENDOR_ID.to_le_bytes();
    let [pid_lo, pid_hi] = PRODUCT_ID.to_le_bytes();
    let [bcd_lo, bcd_hi] = BCD_DEVICE.to_le_bytes();
    vec![
        18, 0x01, // device
        0x00, 0x02, // USB 2.0
        0x00, 0x00, 0x00, // class is per interface
        64,   // control packet size
        vid_lo, vid_hi, pid_lo, pid_hi, bcd_lo, bcd_hi, //
        1, 2, 3, // manufacturer, product, serial strings
        1,       // one configuration
    ]
}

fn streaming_interface(number: u8, terminal: u8, endpoint: u8, ep_attributes: u8) -> Vec<u8> {
    let [size_lo, size_hi] = (PACKET_BYTES as u16).to_le_bytes();
    let rate = SAMPLE_RATE.to_le_bytes();
    let mut out = vec![
        // alternate 0: no bandwidth, used while the device is idle
        9, 0x04, number, 0, 0, 0x01, 0x02, 0, 0, //
        // alternate 1: streaming
        9, 0x04, number, 1, 1, 0x01, 0x02, 0, 0, //
        // class-specific AS general: which terminal, one frame delay, PCM
        7, 0x24, 0x01, terminal, 1, 0x01, 0x00, //
        // format type I: 2 channels, 2 bytes, 16 bits, one fixed rate
        11, 0x24, 0x02, 0x01, CHANNELS as u8, BYTES_PER_SAMPLE as u8, 16, 1, rate[0], rate[1], rate[2],
    ];
    out.extend_from_slice(&[
        // standard isochronous endpoint (audio class: 9 bytes)
        9, 0x05, endpoint, ep_attributes, size_lo, size_hi, 1, 0, 0, //
        // class-specific endpoint: no controls
        7, 0x25, 0x01, 0x00, 0, 0, 0,
    ]);
    out
}

pub fn configuration() -> Vec<u8> {
    let control_body: Vec<u8> = [
        // input terminal 1: USB streaming, stereo
        &[12u8, 0x24, 0x02, 1, 0x01, 0x01, 0, 2, 0x03, 0x00, 0, 0][..],
        // output terminal 2: speaker, fed by 1
        &[9, 0x24, 0x03, 2, 0x01, 0x03, 0, 1, 0],
        // input terminal 3: a line input (0x0603), not a microphone (0x0201).
        // Windows puts voice processing (noise suppression, auto gain) on
        // microphones, which mangles a cable's audio.
        &[12, 0x24, 0x02, 3, 0x03, 0x06, 0, 2, 0x03, 0x00, 0, 0],
        // output terminal 4: USB streaming, fed by 3
        &[9, 0x24, 0x03, 4, 0x01, 0x01, 0, 3, 0],
    ]
    .concat();
    let control_total = (10 + control_body.len()) as u16;
    let [ct_lo, ct_hi] = control_total.to_le_bytes();

    let mut body = vec![
        // interface 0: audio control
        9, 0x04, 0, 0, 0, 0x01, 0x01, 0, 0, //
        // class-specific AC header: UAC 1.0, two streaming interfaces
        10, 0x24, 0x01, 0x00, 0x01, ct_lo, ct_hi, 2, 1, 2,
    ];
    body.extend_from_slice(&control_body);
    // playback: isochronous, adaptive (follows the host's clock)
    body.extend(streaming_interface(1, 1, EP_PLAYBACK, 0x09));
    // recording: isochronous, asynchronous
    body.extend(streaming_interface(2, 4, EP_RECORD, 0x05));

    let total = (9 + body.len()) as u16;
    let [t_lo, t_hi] = total.to_le_bytes();
    let mut out = vec![9, 0x02, t_lo, t_hi, NUM_INTERFACES, 1, 0, 0x80, 50];
    out.extend(body);
    out
}

/// String descriptor `index`; 0 is the language list (US English).
pub fn string(index: u8) -> Option<Vec<u8>> {
    if index == 0 {
        return Some(vec![4, 0x03, 0x09, 0x04]);
    }
    let text = STRINGS.get(index as usize - 1)?;
    let mut out = vec![0, 0x03];
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out[0] = out.len() as u8;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Walks a descriptor list and returns (type, bytes) for each entry.
    fn entries(bytes: &[u8]) -> Vec<(u8, &[u8])> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < bytes.len() {
            let len = bytes[at] as usize;
            assert!(len >= 2 && at + len <= bytes.len(), "bad length at {at}");
            out.push((bytes[at + 1], &bytes[at..at + len]));
            at += len;
        }
        out
    }

    #[test]
    fn the_configuration_adds_up() {
        let config = configuration();
        let total = u16::from_le_bytes([config[2], config[3]]) as usize;
        assert_eq!(total, config.len());
        let list = entries(&config);
        let interfaces = list.iter().filter(|(kind, _)| *kind == 0x04).count();
        assert_eq!(interfaces, 5, "control + two streams with two alternates each");
        let endpoints: Vec<u8> = list.iter().filter(|(kind, _)| *kind == 0x05).map(|(_, d)| d[2]).collect();
        assert_eq!(endpoints, vec![EP_PLAYBACK, EP_RECORD]);
    }

    #[test]
    fn the_audio_control_header_counts_its_own_bytes() {
        let config = configuration();
        let list = entries(&config);
        let start = list.iter().position(|(kind, d)| *kind == 0x24 && d[2] == 0x01).unwrap();
        let header = list[start].1;
        let declared = u16::from_le_bytes([header[5], header[6]]) as usize;
        // Everything from the header up to the first streaming interface.
        let counted: usize = list[start..]
            .iter()
            .take_while(|(kind, _)| *kind != 0x04)
            .map(|(_, d)| d.len())
            .sum();
        assert_eq!(declared, counted);
    }

    #[test]
    fn a_packet_is_one_millisecond() {
        assert_eq!(PACKET_BYTES, (SAMPLE_RATE / 1000) as usize * CHANNELS * BYTES_PER_SAMPLE);
    }

    #[test]
    fn strings_are_utf16() {
        let product = string(2).unwrap();
        assert_eq!(product[0] as usize, product.len());
        assert_eq!(product.len(), 2 + 2 * STRINGS[1].len());
        assert!(string(9).is_none());
    }
}
