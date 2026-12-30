use std::sync::atomic::{AtomicBool, Ordering};

static SILENT_REPLAY: AtomicBool = AtomicBool::new(false);

pub(crate) fn silent_replay(enabled: bool) {
    SILENT_REPLAY.store(enabled, Ordering::Relaxed);
}

#[derive(Clone, Copy)]
pub(crate) enum Cue {
    Wake,
    Accepted,
    Complete,
}

pub(crate) fn listening() -> Option<lex_audio::tts::ListeningCue> {
    if SILENT_REPLAY.load(Ordering::Relaxed) {
        return None;
    }
    let wav = include_bytes!("../assets/sounds/wake.wav");
    match lex_audio::tts::ListeningCue::start(&wav[44..]) {
        Ok(cue) => Some(cue),
        Err(_) => {
            Cue::Wake.play();
            None
        }
    }
}

impl Cue {
    pub(crate) fn play(self) {
        if SILENT_REPLAY.load(Ordering::Relaxed) {
            return;
        }
        const SND_ASYNC: u32 = 0x0001;
        const SND_NODEFAULT: u32 = 0x0002;
        const SND_MEMORY: u32 = 0x0004;
        #[link(name = "winmm")]
        extern "system" {
            fn PlaySoundW(sound: *const u16, module: isize, flags: u32) -> i32;
        }

        let samples: &'static [u8] = match self {
            Self::Wake => include_bytes!("../assets/sounds/wake.wav"),
            Self::Accepted => include_bytes!("../assets/sounds/accepted.wav"),
            Self::Complete => include_bytes!("../assets/sounds/complete.wav"),
        };
        // SND_MEMORY plays the WAV in place, so the buffer must outlive the sound.
        unsafe {
            PlaySoundW(
                samples.as_ptr().cast(),
                0,
                SND_ASYNC | SND_NODEFAULT | SND_MEMORY,
            );
        }
    }
}

#[test]
fn embedded_cues_preserve_original_lengths_and_levels() {
    for (wav, duration_ms) in [
        (include_bytes!("../assets/sounds/wake.wav").as_slice(), 130),
        (
            include_bytes!("../assets/sounds/accepted.wav").as_slice(),
            65,
        ),
        (
            include_bytes!("../assets/sounds/complete.wav").as_slice(),
            180,
        ),
    ] {
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(&wav[20..24], &[1, 0, 1, 0]); // PCM, mono
        assert_eq!(&wav[24..28], &24_000u32.to_le_bytes());
        assert_eq!(&wav[34..40], b"\x10\0data");
        assert_eq!(&wav[40..44], &((wav.len() - 44) as u32).to_le_bytes());
        let pcm = &wav[44..];
        assert_eq!(pcm.len(), duration_ms * 24 * 2);
        assert!(pcm.starts_with(&[0, 0]));
        let end = i16::from_le_bytes(pcm[pcm.len() - 2..].try_into().unwrap());
        assert!(end.unsigned_abs() <= 10);
        let peak = pcm
            .chunks_exact(2)
            .map(|v| i16::from_le_bytes([v[0], v[1]]).unsigned_abs())
            .max()
            .unwrap();
        assert_eq!(peak, 9597);
    }
}
