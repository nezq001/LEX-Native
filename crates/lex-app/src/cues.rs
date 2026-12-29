use std::sync::{
    atomic::{AtomicBool, Ordering},
    OnceLock,
};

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

        static WAVES: [OnceLock<Vec<u8>>; 3] = [const { OnceLock::new() }; 3];
        let (index, wave): (_, &[u8]) = match self {
            Self::Wake => (0, include_bytes!("../assets/sounds/wake.wav")),
            Self::Accepted => (1, include_bytes!("../assets/sounds/accepted.wav")),
            Self::Complete => (2, include_bytes!("../assets/sounds/complete.wav")),
        };
        let quiet = WAVES[index].get_or_init(|| lower_gain(wave));
        // SND_MEMORY plays the WAV in place, so the buffer must outlive the sound.
        unsafe {
            PlaySoundW(
                quiet.as_ptr().cast(),
                0,
                SND_ASYNC | SND_NODEFAULT | SND_MEMORY,
            );
        }
    }
}

fn lower_gain(wave: &[u8]) -> Vec<u8> {
    let mut quiet = wave.to_vec();
    let mut offset = 12;
    while let Some(chunk) = quiet.get(offset..offset + 8) {
        let len = u32::from_le_bytes(chunk[4..8].try_into().expect("WAV chunk size")) as usize;
        if &chunk[..4] == b"data" {
            if let Some(pcm) = quiet.get_mut(offset + 8..offset + 8 + len) {
                for sample in pcm.chunks_exact_mut(2) {
                    let volume =
                        (i32::from(i16::from_le_bytes([sample[0], sample[1]])) * 3 / 4) as i16;
                    sample.copy_from_slice(&volume.to_le_bytes());
                }
            }
            break;
        }
        offset += 8 + len + (len % 2);
    }
    quiet
}
