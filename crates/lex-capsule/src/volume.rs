use std::{io, path::Path, ptr::null};
use windows::{
    core::{Interface, PWSTR},
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        Media::Audio::{Endpoints::IAudioMeterInformation, *},
        System::{
            Com::{CoCreateInstance, CLSCTX_ALL},
            Threading::{
                OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
    },
};

pub(super) fn adjust(source: &str, delta: f32) -> io::Result<u8> {
    let volume = one_session(source, false)?
        .cast::<ISimpleAudioVolume>()
        .map_err(io::Error::other)?;
    unsafe {
        let value = (volume.GetMasterVolume().map_err(io::Error::other)? + delta).clamp(0., 1.);
        volume
            .SetMasterVolume(value, null())
            .map_err(io::Error::other)?;
        Ok((value * 100.).round() as u8)
    }
}

use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Meter {
    source: String,
    interface: Option<IAudioMeterInformation>,
    next_resolve: Option<Instant>,
}

impl Meter {
    pub(super) fn interval(&self) -> Duration {
        if self.interface.is_some() {
            Duration::from_millis(50)
        } else {
            Duration::from_millis(700)
        }
    }

    pub(super) fn sample(&mut self, source: &str, now: Instant) -> Option<u8> {
        if self.source != source || self.next_resolve.is_none_or(|next| now >= next) {
            source.clone_into(&mut self.source);
            self.interface = one_session(source, true)
                .ok()
                .and_then(|session| session.cast().ok());
            self.next_resolve = Some(now + Duration::from_millis(900));
        }
        let peak = unsafe { self.interface.as_ref()?.GetPeakValue() }.ok()?;
        meter_level(peak)
    }
}

fn meter_level(peak: f32) -> Option<u8> {
    if !peak.is_finite() || peak < 0. {
        return None;
    }
    // Map the audible range onto the small display without a floor or pulse.
    // Silence and peaks below -52 dBFS remain at zero.
    let normalized = ((20. * peak.log10() + 52.) / 52.).clamp(0., 1.);
    Some((100. * normalized).round() as u8)
}

fn one_session(source: &str, exact: bool) -> io::Result<IAudioSessionControl> {
    let source = source.trim().to_ascii_lowercase();
    let mut sessions = unsafe { find(&source, exact) }.map_err(io::Error::other)?;
    if sessions.len() != 1 {
        return Err(io::Error::other(
            "Аудиосессия приложения не определена однозначно",
        ));
    }
    Ok(sessions.remove(0))
}

unsafe fn find(source: &str, exact: bool) -> windows::core::Result<Vec<IAudioSessionControl>> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let devices = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        let mut result = Vec::new();
        for index in 0..devices.GetCount()? {
            let device = devices.Item(index)?;
            let Ok(manager) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let sessions = manager.GetSessionEnumerator()?;
            for index in 0..sessions.GetCount()? {
                let raw = sessions.GetSession(index)?;
                if raw.GetState()? != AudioSessionStateActive {
                    continue;
                }
                let control = raw.cast::<IAudioSessionControl2>()?;
                if control.IsSystemSoundsSession().0 == 0 {
                    continue;
                }
                let mut pid = 0;
                // The binding treats AUDCLNT_S_NO_SINGLE_PROCESS as success. For
                // volume control we require a session with a single verified owner.
                let status = (Interface::vtable(&control).GetProcessId)(
                    Interface::as_raw(&control),
                    &mut pid,
                );
                if status.0 != 0 {
                    continue;
                }
                if pid != 0 && matches_process(source, pid, exact) {
                    result.push(raw);
                }
            }
        }
        Ok(result)
    }
}

fn matches_process(source: &str, pid: u32, exact: bool) -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetApplicationUserModelId(process: HANDLE, length: *mut u32, id: *mut u16) -> i32;
    }
    struct Process(HANDLE);
    impl Drop for Process {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return false;
    };
    let process = Process(handle);
    let mut id = vec![0u16; 4096];
    let mut count = id.len() as u32;
    let rc = unsafe { GetApplicationUserModelId(process.0, &mut count, id.as_mut_ptr()) };
    if rc == 0 && count != 0 {
        let id = String::from_utf16_lossy(&id[..count as usize - 1]);
        if id.eq_ignore_ascii_case(source) {
            return true;
        }
    }
    let mut path = vec![0u16; 32768];
    let mut count = path.len() as u32;
    if unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut count,
        )
    }
    .is_err()
    {
        return false;
    }
    let path = String::from_utf16_lossy(&path[..count as usize]);
    let Some(name) = Path::new(&path).file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    path.eq_ignore_ascii_case(source)
        || if exact {
            source == "ru.yandex.desktop.music"
                && std::env::var_os("LOCALAPPDATA").is_some_and(|directory| {
                    Path::new(&path)
                        == Path::new(&directory).join("Programs/YandexMusic/Яндекс Музыка.exe")
                })
        } else {
            name.eq_ignore_ascii_case(source)
                || (source == "spotify" && name.eq_ignore_ascii_case("spotify.exe"))
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_signal_is_visible_without_treating_silence_as_activity() {
        assert_eq!(meter_level(0.), Some(0));
        assert_eq!(meter_level(0.001), Some(0));
        assert_eq!(meter_level(0.046), Some(49));
        assert_eq!(meter_level(0.065), Some(54));
        assert_eq!(meter_level(1.), Some(100));
        assert_eq!(meter_level(f32::NAN), None);
    }
}
