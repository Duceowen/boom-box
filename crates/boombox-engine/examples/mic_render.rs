//! Runs a recording through the microphone chain, offline, for measuring
//! what the chain does to a voice.
//!
//!     mic_render <in.f32> <out.f32> [key=value ...]
//!
//! Files are raw mono 32-bit float at 48 kHz. Keys: mode=microphone|my_voice,
//! denoise=0|1, strength=0..1, compressor=0|1, highpass=0|1. The rest is the
//! default configuration (no voice profile, so My voice only cleans).
//! config=<settings file>, first, starts from a saved configuration instead.

use std::fs;

use boombox_config::Config;
use boombox_dsp::VoiceMode;
use boombox_engine::{DspParams, Mixer};

const BLOCK: usize = 480;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [input, output, options @ ..] = args.as_slice() else {
        eprintln!("mic_render <in.f32> <out.f32> [key=value ...]");
        std::process::exit(2);
    };
    let mut config = Config::default();
    config.mic.highpass = true;
    for option in options {
        let (key, value) = option.split_once('=').expect("key=value");
        match key {
            "config" => config = Config::load(std::path::Path::new(value)).expect("a settings file"),
            "mode" => {
                config.mic.voice.mode =
                    if value == "my_voice" { VoiceMode::MyVoice } else { VoiceMode::Microphone }
            }
            "denoise" => config.mic.voice.denoise = value == "1",
            "strength" => config.mic.voice.strength = value.parse().expect("a number"),
            "compressor" => config.mic.compressor.enabled = value == "1",
            "highpass" => config.mic.highpass = value == "1",
            _ => panic!("unknown option {key}"),
        }
    }
    let params = DspParams::from_config(&config);
    let bytes = fs::read(input).expect("input file");
    let samples: Vec<f32> =
        bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();

    let mut mixer = Mixer::new();
    let quiet: [Vec<f32>; 4] = std::array::from_fn(|_| vec![0.0; BLOCK * 2]);
    let inputs = [&quiet[0][..], &quiet[1][..], &quiet[2][..], &quiet[3][..]];
    let (mut headphones, mut stream, mut mic_out) =
        (vec![0.0; BLOCK * 2], vec![0.0; BLOCK * 2], vec![0.0; BLOCK * 2]);
    let mut out = Vec::with_capacity(samples.len() * 4);
    for block in samples.chunks_exact(BLOCK) {
        let mic: Vec<f32> = block.iter().flat_map(|s| [*s, *s]).collect();
        mixer.process(&params, inputs, &mic, &mut headphones, &mut stream, &mut mic_out);
        for frame in mic_out.chunks_exact(2) {
            out.extend_from_slice(&frame[0].to_le_bytes());
        }
    }
    fs::write(output, out).expect("output file");
}
