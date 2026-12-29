use crate::system_intents::Level;
use std::io;
use windows::{
    core::{w, BSTR, VARIANT},
    Win32::{
        Graphics::Gdi::{
            EnumDisplayDevicesW, GetMonitorInfoW, DISPLAY_DEVICEW, HMONITOR, MONITORINFOEXW,
        },
        System::{
            Com::{
                CoCreateInstance, CoSetProxyBlanket, CLSCTX_ALL, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL,
                RPC_C_IMP_LEVEL_IMPERSONATE,
            },
            Wmi::*,
        },
    },
};

const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 1;

pub(super) fn apply(monitor: HMONITOR, level: &Level) -> io::Result<String> {
    let interface = display_interface(monitor).ok_or_else(|| {
        io::Error::other("Windows не определила устройство для выбранного экрана.")
    })?;
    let _com = crate::system_control::Com::start()?;
    let (service, instance, current) = unsafe {
        let locator: IWbemLocator =
            CoCreateInstance(&WbemLocator, None, CLSCTX_ALL).map_err(io::Error::other)?;
        let empty = BSTR::new();
        let service = locator
            .ConnectServer(
                &BSTR::from("ROOT\\WMI"),
                &empty,
                &empty,
                &empty,
                WBEM_FLAG_CONNECT_USE_MAX_WAIT.0,
                &empty,
                None,
            )
            .map_err(io::Error::other)?;
        CoSetProxyBlanket(
            &service,
            10,
            0,
            None,
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        )
        .map_err(io::Error::other)?;
        let (instance, current) = read(&service, &interface)?;
        (service, instance, current)
    };
    let desired = level.apply(current);
    if desired == current {
        return Ok(format!("Яркость {current}%."));
    }
    let method = BSTR::from("WmiSetBrightness");
    unsafe {
        let mut class = None;
        service
            .GetObject(
                &BSTR::from("WmiMonitorBrightnessMethods"),
                WBEM_GENERIC_FLAG_TYPE(0),
                None,
                Some(&mut class),
                None,
            )
            .map_err(io::Error::other)?;
        let class = class
            .ok_or_else(|| io::Error::other("Windows не предоставила управление яркостью."))?;
        let mut params = None;
        class
            .GetMethod(w!("WmiSetBrightness"), 0, &mut params, std::ptr::null_mut())
            .map_err(io::Error::other)?;
        let input = params
            .ok_or_else(|| io::Error::other("Windows не предоставила параметры яркости."))?
            .SpawnInstance(0)
            .map_err(io::Error::other)?;
        input
            .Put(w!("Timeout"), 0, &VARIANT::from(0u32), 0)
            .map_err(io::Error::other)?;
        input
            .Put(w!("Brightness"), 0, &VARIANT::from(desired), 0)
            .map_err(io::Error::other)?;
        let escaped = instance.replace('\\', "\\\\").replace('"', "\\\"");
        let path = BSTR::from(format!(
            "WmiMonitorBrightnessMethods.InstanceName=\"{escaped}\""
        ));
        let mut output = None;
        service
            .ExecMethod(
                &path,
                &method,
                WBEM_GENERIC_FLAG_TYPE(0),
                None,
                &input,
                Some(&mut output),
                None,
            )
            .map_err(io::Error::other)?;
        let mut code = VARIANT::default();
        let output = output.ok_or_else(|| io::Error::other("Windows не вернула результат WMI."))?;
        output
            .Get(w!("ReturnValue"), 0, &mut code, None, None)
            .map_err(io::Error::other)?;
        if u32::try_from(&code).map_err(io::Error::other)? != 0 {
            return Err(io::Error::other(
                "Windows отклонила изменение яркости встроенного экрана.",
            ));
        }
    }
    let (_, actual) = unsafe { read(&service, &interface) }?;
    if actual == current {
        return Err(io::Error::other(
            "Windows не подтвердила новый уровень яркости.",
        ));
    }
    Ok(format!("Яркость {actual}%."))
}

fn display_interface(monitor: HMONITOR) -> Option<String> {
    use windows::core::PCWSTR;
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if !unsafe { GetMonitorInfoW(monitor, &mut info.monitorInfo) }.as_bool() {
        return None;
    }
    let mut device = DISPLAY_DEVICEW {
        cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    let display = PCWSTR(info.szDevice.as_ptr());
    if !unsafe { EnumDisplayDevicesW(display, 0, &mut device, EDD_GET_DEVICE_INTERFACE_NAME) }
        .as_bool()
        || unsafe {
            EnumDisplayDevicesW(
                display,
                1,
                &mut device.clone(),
                EDD_GET_DEVICE_INTERFACE_NAME,
            )
        }
        .as_bool()
    {
        return None;
    }
    let length = device.DeviceID.iter().position(|unit| *unit == 0)?;
    let path = String::from_utf16_lossy(&device.DeviceID[..length]);
    let id = path
        .strip_prefix("\\\\?\\")?
        .split('#')
        .take(3)
        .collect::<Vec<_>>();
    (id.len() == 3).then(|| id.join("\\").to_ascii_lowercase())
}

unsafe fn read(service: &IWbemServices, interface: &str) -> io::Result<(String, u8)> {
    let flags = WBEM_GENERIC_FLAG_TYPE(WBEM_FLAG_FORWARD_ONLY.0 | WBEM_FLAG_RETURN_IMMEDIATELY.0);
    let rows = unsafe { service.ExecQuery(&BSTR::from("WQL"),
        &BSTR::from("SELECT InstanceName, CurrentBrightness FROM WmiMonitorBrightness WHERE Active = TRUE"), flags, None) }
        .map_err(io::Error::other)?;
    let mut result = None;
    for _ in 0..32 {
        let mut objects = [None];
        let mut count = 0;
        let status = unsafe { rows.Next(1500, &mut objects, &mut count) };
        status.ok().map_err(io::Error::other)?;
        if count == 0 {
            return result
                .ok_or_else(|| io::Error::other("WMI не управляет яркостью выбранного экрана."));
        }
        let object = objects[0]
            .take()
            .ok_or_else(|| io::Error::other("Пустой ответ WMI."))?;
        let mut name = VARIANT::default();
        unsafe { object.Get(w!("InstanceName"), 0, &mut name, None, None) }
            .map_err(io::Error::other)?;
        let name = BSTR::try_from(&name).map_err(io::Error::other)?.to_string();
        let folded = name.to_ascii_lowercase();
        let id = folded
            .rsplit_once('_')
            .filter(|(_, suffix)| suffix.bytes().all(|b| b.is_ascii_digit()))
            .map_or(folded.as_str(), |(id, _)| id);
        if id != interface {
            continue;
        }
        if result.is_some() {
            return Err(io::Error::other(
                "WMI вернула несколько устройств для выбранного экрана.",
            ));
        }
        let mut current = VARIANT::default();
        unsafe { object.Get(w!("CurrentBrightness"), 0, &mut current, None, None) }
            .map_err(io::Error::other)?;
        let percent = u32::try_from(&current)
            .ok()
            .filter(|value| *value <= 100)
            .ok_or_else(|| io::Error::other("Windows вернула неверный уровень яркости."))?;
        result = Some((name, percent as u8));
    }
    Err(io::Error::other("Список экранов Windows слишком длинный."))
}
