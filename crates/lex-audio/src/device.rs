use crate::{speech::SAMPLE_RATE, AudioResult};
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, Sample, SampleFormat, SizedSample,
};
use rtrb::{Consumer, Producer, RingBuffer};
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

pub struct Capture {
    _stream: cpal::Stream,
    reader: Consumer<i16>,
    overflow: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    pub name: String,
}

impl Capture {
    pub fn open() -> AudioResult<Self> {
        Self::open_named(None)
    }

    pub fn open_named(selected: Option<&str>) -> AudioResult<Self> {
        let host = cpal::default_host();
        let device = if let Some(name) = selected {
            let mut matches = host
                .input_devices()?
                .filter(|device| device.name().is_ok_and(|candidate| candidate == name));
            let device = matches
                .next()
                .ok_or_else(|| io::Error::other("Выбранный микрофон недоступен"))?;
            if matches.next().is_some() {
                return Err(io::Error::other("У нескольких микрофонов одинаковое имя").into());
            }
            device
        } else {
            host.default_input_device()
                .ok_or_else(|| io::Error::other("Нет микрофона по умолчанию"))?
        };
        let name = device.name()?;
        let format = device.default_input_config()?;
        if format.sample_rate().0 < SAMPLE_RATE {
            return Err(io::Error::other("microphone rate must be at least 16000 Hz").into());
        }
        let (writer, reader) = RingBuffer::new(SAMPLE_RATE as usize);
        let overflow = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let config = format.config();
        let stream = match format.sample_format() {
            SampleFormat::F32 => {
                build_input::<f32>(&device, &config, writer, overflow.clone(), failed.clone())?
            }
            SampleFormat::I16 => {
                build_input::<i16>(&device, &config, writer, overflow.clone(), failed.clone())?
            }
            SampleFormat::U16 => {
                build_input::<u16>(&device, &config, writer, overflow.clone(), failed.clone())?
            }
            _ => return Err(io::Error::other("unsupported microphone sample format").into()),
        };
        stream.play()?;
        Ok(Self {
            _stream: stream,
            reader,
            overflow,
            failed,
            name,
        })
    }

    pub fn next(
        &mut self,
        frame: &mut [i16],
        position: &mut usize,
        wait: Duration,
    ) -> io::Result<bool> {
        if self.failed.load(Ordering::Acquire) {
            return Err(io::Error::other("microphone stream failed"));
        }
        if self.overflow.load(Ordering::Acquire) {
            return Err(io::Error::other("microphone processing fell behind"));
        }
        while *position < frame.len() {
            match self.reader.pop() {
                Ok(sample) => {
                    frame[*position] = sample;
                    *position += 1;
                }
                Err(_) => {
                    thread::park_timeout(wait);
                    return Ok(false);
                }
            }
        }
        *position = 0;
        Ok(true)
    }
}

pub fn microphones() -> AudioResult<Vec<String>> {
    let mut devices: Vec<_> = cpal::default_host()
        .input_devices()?
        .filter_map(|device| device.name().ok())
        .collect();
    devices.sort();
    devices.dedup();
    Ok(devices)
}

fn build_input<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    mut writer: Producer<i16>,
    overflow: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
) -> Result<cpal::Stream, cpal::BuildStreamError>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let rate = config.sample_rate.0;
    let channels = usize::from(config.channels);
    let receiver = thread::current();
    let mut phase = 0;
    let mut sum = 0.;
    let mut count = 0;
    device.build_input_stream(
        config,
        move |input: &[T], _| {
            for samples in input.chunks_exact(channels) {
                let mono = samples
                    .iter()
                    .map(|sample| f32::from_sample(*sample))
                    .sum::<f32>()
                    / channels as f32;
                sum += mono;
                count += 1;
                phase += SAMPLE_RATE;
                if phase >= rate {
                    phase -= rate;
                    let sample = (sum / count as f32 * 32768.).clamp(-32768., 32767.) as i16;
                    if writer.push(sample).is_err() {
                        overflow.store(true, Ordering::Release);
                    }
                    sum = 0.;
                    count = 0;
                }
            }
            receiver.unpark();
        },
        move |_| failed.store(true, Ordering::Release),
        None,
    )
}
