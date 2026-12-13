//! USB descriptors for Boom-Box's pretend sound cards.
//!
//! Each Boom-Box device is its own small USB card with one stream, so
//! Windows names each one after its product string ("Speakers (Boom-Box
//! Game)", "Line (Boom-Box Mic)") and each sits on its own virtual port.
//!
//! USB Audio Class 1, full speed, 48 kHz, 16-bit, which Windows' in-box USB
//! audio driver handles with no driver of ours. Stereo, except Boom-Box
//! Game, which is 7.1 so games can send surround sound:
//!
//! - Interface 0: audio control, one path of two terminals.
//! - Interface 1: the stream; isochronous endpoint 1 (OUT for a speaker,
//!   IN for a line input).
//!
//! One millisecond of audio is one packet per USB frame: 48 frames × 2
//! channels × 2 bytes = 192 bytes in stereo, 768 bytes in 7.1 (full speed
//! allows up to 1023).

pub const VENDOR_ID: u16 = 0x1209; // pid.codes, for open-source hardware
/// pid.codes test PIDs 0x0001..=0x000F; a release needs its own PIDs.
pub const FIRST_PRODUCT_ID: u16 = 0x0001;
pub const BCD_DEVICE: u16 = 0x0100;

pub const SAMPLE_RATE: u32 = 48_000;
pub const BYTES_PER_SAMPLE: usize = 2;
/// One millisecond of stereo.
pub const PACKET_BYTES: usize = 48 * 2 * BYTES_PER_SAMPLE;
/// 7.1 in the order the samples arrive: front left, front right, centre,
/// LFE, back left, back right, side left, side right. USB Audio 1.0's
/// channel bits (L, R, C, LFE, Ls, Rs, then side left and right at bits 9
/// and 10) are the same bits as Windows' 7.1 surround channel mask.
pub const SURROUND_7_1: u16 = 0x063F;
pub const STEREO: u16 = 0x0003;
pub const NUM_INTERFACES: u8 = 2;

/// Which way audio flows, seen from Windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    /// Programs play into it: a playback device, OUT endpoint 0x01.
    Speaker,
    /// Programs record from it: a recording device, IN endpoint 0x81.
    /// A line input, not a microphone: Windows runs voice processing on
    /// microphones, which mangles audio Boom-Box has already cleaned.
    Line,
}

impl Flow {
    pub fn endpoint(self) -> u8 {
        match self {
            Flow::Speaker => 0x01,
            Flow::Line => 0x81,
        }
    }
}

/// One pretend card.
#[derive(Clone, Debug)]
pub struct CardSpec {
    pub product: String,
    pub serial: String,
    pub product_id: u16,
    pub flow: Flow,
    /// Which channels, as a USB Audio 1.0 channel mask (STEREO, SURROUND_7_1).
    pub channel_mask: u16,
}

impl CardSpec {
    pub fn channels(&self) -> usize {
        self.channel_mask.count_ones() as usize
    }

    /// One millisecond of this card's audio, in bytes.
    pub fn packet_bytes(&self) -> usize {
        48 * self.channels() * BYTES_PER_SAMPLE
    }

    pub fn device(&self) -> Vec<u8> {
        let [vid_lo, vid_hi] = VENDOR_ID.to_le_bytes();
        let [pid_lo, pid_hi] = self.product_id.to_le_bytes();
        let [bcd_lo, bcd_hi] = BCD_DEVICE.to_le_bytes();
        vec![
            18, 0x01, // device
            0x00, 0x02, // USB 2.0
            0x00, 0x00, 0x00, // class is per interface
            64,   // control packet size
            vid_lo, vid_hi, pid_lo, pid_hi, bcd_lo, bcd_hi, //
            1, 2, 3, // manufacturer, product, serial strings
            1, // one configuration
        ]
    }

    pub fn configuration(&self) -> Vec<u8> {
        // Terminal 1 feeds terminal 2. For a speaker the USB stream comes
        // in and goes to a speaker; for a line input a line connector goes
        // out over the USB stream.
        let (input_type, output_type, stream_terminal) = match self.flow {
            Flow::Speaker => (0x0101u16, 0x0301u16, 1u8),
            Flow::Line => (0x0603, 0x0101, 2),
        };
        let [it_lo, it_hi] = input_type.to_le_bytes();
        let [ot_lo, ot_hi] = output_type.to_le_bytes();
        let [mask_lo, mask_hi] = self.channel_mask.to_le_bytes();
        let control_body: Vec<u8> = [
            &[
                12u8,
                0x24,
                0x02,
                1,
                it_lo,
                it_hi,
                0,
                self.channels() as u8,
                mask_lo,
                mask_hi,
                0,
                0,
            ][..],
            &[9, 0x24, 0x03, 2, ot_lo, ot_hi, 0, 1, 0],
        ]
        .concat();
        let control_total = (9 + control_body.len()) as u16;
        let [ct_lo, ct_hi] = control_total.to_le_bytes();

        let mut body = vec![
            // interface 0: audio control
            9, 0x04, 0, 0, 0, 0x01, 0x01, 0, 0, //
            // class-specific AC header: UAC 1.0, one streaming interface
            9, 0x24, 0x01, 0x00, 0x01, ct_lo, ct_hi, 1, 1,
        ];
        body.extend_from_slice(&control_body);
        // Playback: isochronous, adaptive (follows the host's clock).
        // Recording: isochronous, asynchronous.
        let attributes = match self.flow {
            Flow::Speaker => 0x09,
            Flow::Line => 0x05,
        };
        body.extend(streaming_interface(
            self,
            1,
            stream_terminal,
            self.flow.endpoint(),
            attributes,
        ));

        let total = (9 + body.len()) as u16;
        let [t_lo, t_hi] = total.to_le_bytes();
        let mut out = vec![9, 0x02, t_lo, t_hi, NUM_INTERFACES, 1, 0, 0x80, 50];
        out.extend(body);
        out
    }

    /// String descriptor `index`; 0 is the language list (US English).
    pub fn string(&self, index: u8) -> Option<Vec<u8>> {
        let text = match index {
            0 => return Some(vec![4, 0x03, 0x09, 0x04]),
            1 => "Boom-Box",
            2 => self.product.as_str(),
            3 => self.serial.as_str(),
            _ => return None,
        };
        let mut out = vec![0, 0x03];
        for unit in text.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out[0] = out.len() as u8;
        Some(out)
    }
}

fn streaming_interface(card: &CardSpec, number: u8, terminal: u8, endpoint: u8, ep_attributes: u8) -> Vec<u8> {
    let [size_lo, size_hi] = (card.packet_bytes() as u16).to_le_bytes();
    let rate = SAMPLE_RATE.to_le_bytes();
    vec![
        // alternate 0: no bandwidth, used while the device is idle
        9,
        0x04,
        number,
        0,
        0,
        0x01,
        0x02,
        0,
        0, //
        // alternate 1: streaming
        9,
        0x04,
        number,
        1,
        1,
        0x01,
        0x02,
        0,
        0, //
        // class-specific AS general: which terminal, one frame delay, PCM
        7,
        0x24,
        0x01,
        terminal,
        1,
        0x01,
        0x00, //
        // format type I: channels, 2 bytes, 16 bits, one fixed rate
        11,
        0x24,
        0x02,
        0x01,
        card.channels() as u8,
        BYTES_PER_SAMPLE as u8,
        16,
        1,
        rate[0],
        rate[1],
        rate[2],
        // standard isochronous endpoint (audio class: 9 bytes)
        9,
        0x05,
        endpoint,
        ep_attributes,
        size_lo,
        size_hi,
        1,
        0,
        0, //
        // class-specific endpoint: no controls
        7,
        0x25,
        0x01,
        0x00,
        0,
        0,
        0,
    ]
}

/// Boom-Box's devices: where programs play (Game, Chat, Media, Aux, and a
/// silent place to move programs to) and what they record (the cleaned
/// microphone and the stream mix).
pub fn boombox_cards() -> Vec<CardSpec> {
    let list = [
        ("Boom-Box Game", Flow::Speaker),
        ("Boom-Box Chat", Flow::Speaker),
        ("Boom-Box Media", Flow::Speaker),
        ("Boom-Box Aux", Flow::Speaker),
        ("Boom-Box Silent", Flow::Speaker),
        ("Boom-Box Mic", Flow::Line),
        ("Boom-Box Stream", Flow::Line),
    ];
    list.iter()
        .enumerate()
        .map(|(i, (name, flow))| {
            let surround = *name == "Boom-Box Game";
            CardSpec {
                product: name.to_string(),
                // A new serial for the 7.1 Game card, so Windows sets it up
                // afresh instead of reusing what it knew of the stereo one.
                serial: format!("BB{:04}{}", i + 1, if surround { "S8" } else { "" }),
                product_id: FIRST_PRODUCT_ID + i as u16,
                flow: *flow,
                channel_mask: if surround { SURROUND_7_1 } else { STEREO },
            }
        })
        .collect()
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
    fn every_card_adds_up() {
        for card in boombox_cards() {
            let config = card.configuration();
            let total = u16::from_le_bytes([config[2], config[3]]) as usize;
            assert_eq!(total, config.len(), "{}", card.product);
            let list = entries(&config);
            assert_eq!(
                list.iter().filter(|(kind, _)| *kind == 0x04).count(),
                3,
                "control + two alternates"
            );
            let endpoints: Vec<u8> = list
                .iter()
                .filter(|(kind, _)| *kind == 0x05)
                .map(|(_, d)| d[2])
                .collect();
            assert_eq!(endpoints, vec![card.flow.endpoint()]);
        }
    }

    #[test]
    fn the_audio_control_header_counts_its_own_bytes() {
        for card in boombox_cards() {
            let config = card.configuration();
            let list = entries(&config);
            let start = list
                .iter()
                .position(|(kind, d)| *kind == 0x24 && d[2] == 0x01)
                .unwrap();
            let header = list[start].1;
            let declared = u16::from_le_bytes([header[5], header[6]]) as usize;
            let counted: usize = list[start..]
                .iter()
                .take_while(|(kind, _)| *kind != 0x04)
                .map(|(_, d)| d.len())
                .sum();
            assert_eq!(declared, counted, "{}", card.product);
        }
    }

    #[test]
    fn inputs_are_line_inputs_not_microphones() {
        for card in boombox_cards().into_iter().filter(|c| c.flow == Flow::Line) {
            let config = card.configuration();
            let list = entries(&config);
            let input_terminal = list
                .iter()
                .find(|(kind, d)| *kind == 0x24 && d[2] == 0x02)
                .unwrap()
                .1;
            assert_eq!(
                u16::from_le_bytes([input_terminal[4], input_terminal[5]]),
                0x0603
            );
        }
    }

    #[test]
    fn cards_are_distinct() {
        let cards = boombox_cards();
        assert_eq!(cards.len(), 7);
        for (i, a) in cards.iter().enumerate() {
            for b in &cards[i + 1..] {
                assert_ne!(a.product_id, b.product_id);
                assert_ne!(a.serial, b.serial);
                assert_ne!(a.product, b.product);
            }
        }
        assert!(
            cards.iter().all(|c| c.product_id <= 0x000F),
            "stay inside the pid.codes test range"
        );
    }

    #[test]
    fn a_packet_is_one_millisecond() {
        for card in boombox_cards() {
            assert_eq!(card.packet_bytes(), (SAMPLE_RATE / 1000) as usize * card.channels() * BYTES_PER_SAMPLE);
            assert!(card.packet_bytes() <= 1023, "full speed allows 1023 bytes");
        }
        assert_eq!(PACKET_BYTES, 192);
    }

    #[test]
    fn game_is_7_1_and_the_rest_stereo() {
        for card in boombox_cards() {
            let config = card.configuration();
            let list = entries(&config);
            let terminal = list.iter().find(|(kind, d)| *kind == 0x24 && d[2] == 0x02).unwrap().1;
            let format = list.iter().find(|(kind, d)| *kind == 0x24 && d[2] == 0x02 && d.len() == 11).unwrap().1;
            let expect = if card.product == "Boom-Box Game" { (8, SURROUND_7_1) } else { (2, STEREO) };
            assert_eq!((terminal[7], u16::from_le_bytes([terminal[8], terminal[9]])), (expect.0, expect.1), "{}", card.product);
            assert_eq!(format[4], expect.0, "{}", card.product);
        }
    }

    #[test]
    fn strings_are_utf16() {
        let card = &boombox_cards()[0];
        let product = card.string(2).unwrap();
        assert_eq!(product[0] as usize, product.len());
        assert_eq!(product.len(), 2 + 2 * card.product.len());
        assert!(card.string(9).is_none());
    }
}
