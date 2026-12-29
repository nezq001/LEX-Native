use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
};
use std::{
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};

const N: usize = 1024;
const BANDS: [(f32, f32); 5] = [
    (45., 175.),
    (175., 400.),
    (400., 1100.),
    (1100., 3000.),
    (3000., 9500.),
];
pub(super) type Levels = [f32; 5];

pub(super) struct Meter {
    stop: mpsc::Sender<()>,
    levels: Arc<[AtomicU32; 5]>,
}

impl Meter {
    pub fn start() -> std::io::Result<Self> {
        let (stop, rx) = mpsc::channel();
        let levels = Arc::new(std::array::from_fn(|_| AtomicU32::new(0)));
        let output = levels.clone();
        thread::Builder::new()
            .name("lex-loopback".into())
            .spawn(move || {
                let host = cpal::default_host();
                let (tx, frames) = mpsc::sync_channel(2);
                let failed = Arc::new(AtomicU32::new(0));
                let mut active: Option<(String, Stream)> = None;
                let mut sample = [0.; 5];
                let mut next_device = std::time::Instant::now();
                while matches!(
                    rx.recv_timeout(Duration::from_millis(32)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    if std::time::Instant::now() >= next_device {
                        next_device = std::time::Instant::now() + Duration::from_secs(2);
                        let device = host.default_output_device();
                        let endpoint = endpoint_id();
                        if failed.swap(0, Ordering::Relaxed) != 0
                            || endpoint.as_ref() != active.as_ref().map(|(id, _)| id)
                        {
                            active = endpoint.zip(device).and_then(|(id, device)| {
                                let stream = open(&device, tx.clone(), failed.clone())?;
                                Some((id, stream))
                            });
                        }
                    }
                    let mut goal = [0.; 5];
                    while let Ok((frame, rate)) = frames.try_recv() {
                        let bands = spectrum(frame, rate);
                        for i in 0..5 {
                            goal[i] = f32::max(goal[i], bands[i]);
                        }
                    }
                    for i in 0..5 {
                        let alpha = if goal[i] > sample[i] { 0.51 } else { 0.17 };
                        sample[i] += alpha * (goal[i] - sample[i]);
                        if sample[i] < 0.003 {
                            sample[i] = 0.;
                        }
                        output[i].store(sample[i].to_bits(), Ordering::Relaxed);
                    }
                }
            })?;
        Ok(Self { stop, levels })
    }

    pub fn levels(&self) -> Levels {
        std::array::from_fn(|i| f32::from_bits(self.levels[i].load(Ordering::Relaxed)))
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        let _ = self.stop.send(());
    }
}

fn endpoint_id() -> Option<String> {
    use windows::Win32::{
        Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator},
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
            COINIT_MULTITHREADED,
        },
    };
    unsafe {
        let owned = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let id = (|| {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let id = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .ok()?
                .GetId()
                .ok()?;
            let value = id.to_string().ok();
            CoTaskMemFree(Some(id.0.cast()));
            value
        })();
        if owned {
            CoUninitialize();
        }
        id
    }
}

type Samples = ([f32; N], f32);
fn open(device: &Device, out: mpsc::SyncSender<Samples>, failed: Arc<AtomicU32>) -> Option<Stream> {
    let supported = device.default_output_config().ok()?;
    let config = supported.config();
    let stream = match supported.sample_format() {
        SampleFormat::F32 => capture::<f32>(device, &config, out, failed),
        SampleFormat::I16 => capture::<i16>(device, &config, out, failed),
        SampleFormat::U16 => capture::<u16>(device, &config, out, failed),
        SampleFormat::I32 => capture::<i32>(device, &config, out, failed),
        _ => return None,
    }?;
    stream.play().ok()?;
    Some(stream)
}

fn capture<T>(
    device: &Device,
    config: &StreamConfig,
    out: mpsc::SyncSender<Samples>,
    failed: Arc<AtomicU32>,
) -> Option<Stream>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels);
    let rate = config.sample_rate.0 as f32;
    let mut frame = [0.; N];
    let mut used = 0;
    // CPAL WASAPI sets AUDCLNT_STREAMFLAGS_LOOPBACK for input on a render endpoint.
    device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                for group in data.chunks_exact(channels) {
                    frame[used] =
                        group.iter().map(|v| f32::from_sample_(*v)).sum::<f32>() / channels as f32;
                    used += 1;
                    if used == N {
                        let _ = out.try_send((frame, rate));
                        used = 0;
                    }
                }
            },
            move |_| {
                failed.store(1, Ordering::Relaxed);
            },
            None,
        )
        .ok()
}

fn spectrum(mut real: [f32; N], rate: f32) -> Levels {
    if real.iter().all(|v| v.abs() < 0.0025) {
        return [0.; 5];
    }
    let mut imag = [0.; N];
    for (i, sample) in real.iter_mut().enumerate() {
        *sample *= 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / (N - 1) as f32).cos();
    }
    for i in 1..N {
        let j = i.reverse_bits() >> (usize::BITS - N.trailing_zeros());
        if i < j {
            real.swap(i, j);
        }
    }
    let mut size = 2;
    while size <= N {
        let (base_s, base_c) = (-std::f32::consts::TAU / size as f32).sin_cos();
        for block in (0..N).step_by(size) {
            let (mut wr, mut wi) = (1., 0.);
            for i in block..block + size / 2 {
                let j = i + size / 2;
                let (r, m) = (wr * real[j] - wi * imag[j], wr * imag[j] + wi * real[j]);
                (real[j], imag[j]) = (real[i] - r, imag[i] - m);
                (real[i], imag[i]) = (real[i] + r, imag[i] + m);
                (wr, wi) = (wr * base_c - wi * base_s, wr * base_s + wi * base_c);
            }
        }
        size *= 2;
    }
    BANDS.map(|(low, high)| {
        let start = ((low / rate * N as f32).ceil() as usize).clamp(1, N / 2);
        let end = ((high / rate * N as f32).ceil() as usize).min(N / 2);
        let peak = (start..end)
            .map(|i| real[i].hypot(imag[i]))
            .fold(0., f32::max)
            * 4.
            / N as f32;
        ((peak - 0.0025).max(0.).sqrt() * 1.6).min(1.)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    fn play_tone(frequency: f32) -> std::process::Child {
        let samples = 48000 * 2;
        let bytes = samples * 2;
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((bytes + 36u32).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(48000u32.to_le_bytes());
        wav.extend(96000u32.to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(16u16.to_le_bytes());
        wav.extend(b"data");
        wav.extend(bytes.to_le_bytes());
        for i in 0..samples {
            let wave = (std::f32::consts::TAU * frequency * i as f32 / 48000.).sin();
            wav.extend(((wave * 6500.) as i16).to_le_bytes());
        }
        let file = std::env::temp_dir().join(format!("lex-loopback-{}.wav", std::process::id()));
        std::fs::write(&file, wav).unwrap();
        Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command",
                "$f=$env:LEX_QA_TONE; try { (New-Object System.Media.SoundPlayer($f)).PlaySync() } finally { Remove-Item -LiteralPath $f }"])
            .env("LEX_QA_TONE", file)
            .stdin(Stdio::null())
            .spawn().unwrap()
    }

    #[test]
    #[ignore = "requires manually switching Windows default audio output"]
    fn windows_loopback_follows_default_output() {
        let meter = Meter::start().unwrap();
        let initial = endpoint_id().expect("initial output");
        fn check(meter: &Meter) {
            let mut player = play_tone(105.);
            let mut peak = 0.0f32;
            for _ in 0..35 {
                thread::sleep(Duration::from_millis(90));
                peak = peak.max(meter.levels()[0]);
            }
            assert!(player.wait().unwrap().success());
            println!("Low band peak: {peak:.3}");
            assert!(peak > 0.20, "No tone reached loopback");
        }
        check(&meter);
        println!("SWITCH READY");
        let until = std::time::Instant::now() + Duration::from_secs(150);
        loop {
            assert!(
                std::time::Instant::now() < until,
                "Default output did not change"
            );
            if endpoint_id().is_some_and(|id| id != initial) {
                break;
            }
            thread::sleep(Duration::from_millis(150));
        }
        thread::sleep(Duration::from_millis(2500));
        println!("DEFAULT DEVICE CHANGED");
        check(&meter);
    }

    #[test]
    #[ignore = "requires an unmuted Windows audio output and plays two short tones"]
    fn windows_loopback_separates_system_playback() {
        let meter = Meter::start().unwrap();
        thread::sleep(Duration::from_millis(300));
        for (frequency, band) in [(105., 0), (6500., 4)] {
            let mut player = play_tone(frequency);
            let mut peak = [0.; 5];
            for _ in 0..30 {
                thread::sleep(Duration::from_millis(80));
                for (peak, sample) in peak.iter_mut().zip(meter.levels()) {
                    *peak = f32::max(*peak, sample);
                }
            }
            assert!(player.wait().unwrap().success());
            println!("{frequency} Hz: {peak:?}");
            assert!(
                peak[band] > 0.2
                    && peak
                        .iter()
                        .enumerate()
                        .all(|(i, v)| i == band || *v < peak[band] * 0.75)
            );
            thread::sleep(Duration::from_millis(1100));
            let quiet = meter.levels();
            println!("after silence: {quiet:?}");
            assert!(quiet.iter().all(|level| *level < 0.03));
        }
    }

    #[test]
    fn spectrum_separates_low_and_high_tones() {
        for (frequency, index) in [(105., 0), (260., 1), (720., 2), (2000., 3), (6500., 4)] {
            let input = std::array::from_fn(|i| {
                (std::f32::consts::TAU * frequency * i as f32 / 48000.).sin() * 0.25
            });
            let levels = spectrum(input, 48000.);
            assert!(
                levels[index] > 0.5
                    && levels
                        .iter()
                        .enumerate()
                        .all(|(i, v)| i == index || *v < levels[index] * 0.35),
                "{frequency}: {levels:?}"
            );
        }
        assert_eq!(spectrum([0.0001; N], 48000.), [0.; 5]);
    }
}
